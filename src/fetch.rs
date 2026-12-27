use crate::{
    store::{BLOB, COMMIT, NODE},
    Repo,
};
use anyhow::{Context, Result};
use std::collections::HashSet;

impl Repo {
    /// Import one commit and its complete path index, but no file bodies or ancestors.
    pub fn fetch_index(&self, source: &Repo, head: &str) -> Result<()> {
        let mut pending = vec![source.commit(head)?.snapshot];
        let mut seen = HashSet::new();
        let tx = self.write()?;
        while let Some(id) = pending.pop() {
            if seen.insert(id.clone()) {
                let data = source.get(NODE, &id)?;
                let node: crate::tree::Node = serde_json::from_slice(&data)?;
                pending.extend(node.children.into_values());
                self.put(NODE, &data)?;
            }
        }
        self.put(COMMIT, &source.get(COMMIT, head)?)?;
        tx.commit()?;
        Ok(())
    }
    /// Copy just the commit, path proofs (including absence) and requested file
    /// bodies. Omitted siblings remain ID edges, never implicit deletions.
    pub fn fetch_paths(&self, source: &Repo, head: &str, paths: &[String]) -> Result<()> {
        anyhow::ensure!(!paths.is_empty(), "explicit paths required");
        let tx = self.write()?;
        let root = source.commit(head)?.snapshot;
        self.put(COMMIT, &source.get(COMMIT, head)?)?;
        let mut seen = HashSet::new();
        for p in paths {
            crate::check_path(p)?;
            let mut id = root.clone();
            for edge in p.bytes().map(Some).chain([None]) {
                if seen.insert(id.clone()) {
                    self.put(NODE, &source.get(NODE, &id)?)?;
                }
                let Some(edge) = edge else { break };
                let Some(child) = self.node(&id)?.children.remove(&edge) else {
                    break;
                };
                id = child;
            }
            if let Some(file) = self.lookup(&root, p)? {
                if seen.insert(file.data.clone()) {
                    self.put(BLOB, &source.get(BLOB, &file.data)?)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
    /// Only the selected body is required at the source. The local index is authoritative.
    pub fn fetch_body(&self, source: &Repo, head: &str, path: &str) -> Result<()> {
        let f = self
            .lookup(&self.commit(head)?.snapshot, path)?
            .context("absent")?;
        self.put(BLOB, &source.get(BLOB, &f.data)?)?;
        Ok(())
    }
}
