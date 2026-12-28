//! Persistent byte radix tree. A directory exists iff its '/' edge exists.
//! Batch path copying writes each affected prefix at most once.
use crate::{
    store::{BLOB, NODE},
    File, Id, Repo,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Node {
    pub file: Option<File<Id>>,
    pub children: BTreeMap<u8, Id>,
}

pub type Index = BTreeMap<String, File<Id>>;
pub(crate) type Patch = BTreeMap<String, Option<File<Id>>>;
type Edit<'a> = (&'a [u8], &'a Option<File<Id>>);

impl Repo {
    pub(crate) fn node(&self, id: &str) -> Result<Node> {
        Ok(serde_json::from_slice(&self.get(NODE, id)?)?)
    }
    pub(crate) fn lookup(&self, root: &str, p: &str) -> Result<Option<File<Id>>> {
        crate::check_path(p)?;
        let mut node = self.node(root)?;
        for edge in p.bytes() {
            ensure!(
                edge != b'/' || node.file.is_none(),
                "file is an ancestor: {p}"
            );
            let Some(id) = node.children.get(&edge) else {
                return Ok(None);
            };
            node = self.node(id)?;
        }
        ensure!(!node.children.contains_key(&b'/'), "directory: {p}");
        Ok(node.file)
    }
    pub fn read(&self, commit: &str, path: &str) -> Result<File<Vec<u8>>> {
        let entry = self
            .lookup(&self.commit(commit)?.snapshot, path)?
            .context("absent file")?;
        Ok(File {
            data: self.get(BLOB, &entry.data)?,
            executable: entry.executable,
        })
    }
    pub(crate) fn patch(&self, root: &str, patch: &Patch) -> Result<Id> {
        let edits: Vec<_> = patch.iter().map(|(p, f)| (p.as_bytes(), f)).collect();
        self.update_node(Some(root), &edits, 0)?
            .map_or_else(|| self.put_json(NODE, &Node::default()), Ok)
    }
    fn update_node(
        &self,
        id: Option<&str>,
        mut edits: &[Edit<'_>],
        depth: usize,
    ) -> Result<Option<Id>> {
        let mut n = id.map(|k| self.node(k)).transpose()?.unwrap_or_default();
        if let Some((p, file)) = edits.first() {
            if p.len() == depth {
                n.file = (*file).clone();
                edits = &edits[1..];
            }
        }
        while let Some((p, _)) = edits.first() {
            let edge = p[depth];
            let len = edits.partition_point(|(p, _)| p[depth] == edge);
            let old = n.children.get(&edge).map(String::as_str);
            match self.update_node(old, &edits[..len], depth + 1)? {
                Some(child) => {
                    n.children.insert(edge, child);
                }
                None => {
                    n.children.remove(&edge);
                }
            }
            edits = &edits[len..];
        }
        ensure!(
            n.file.is_none() || !n.children.contains_key(&b'/'),
            "file/directory conflict"
        );
        if n.file.is_none() && n.children.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.put_json(NODE, &n)?))
    }
    /// Full metadata enumeration, not used in scoped recording.
    pub fn index(&self, commit: &str) -> Result<Index> {
        let mut out = Index::new();
        let mut stack = vec![(String::new(), self.commit(commit)?.snapshot)];
        while let Some((prefix, id)) = stack.pop() {
            let n = self.node(&id)?;
            if let Some(file) = n.file {
                crate::check_path(&prefix)?;
                out.insert(prefix.clone(), file);
            }
            for (edge, child) in n.children {
                ensure!(
                    edge.is_ascii() && prefix.len() < 240,
                    "invalid tree depth or edge"
                );
                let mut p = prefix.clone();
                p.push(edge.into());
                stack.push((p, child));
            }
        }
        Ok(out)
    }
}
