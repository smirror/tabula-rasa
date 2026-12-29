//! Persistent byte radix tree. A directory exists iff its '/' edge exists.
//! Batch path copying writes each affected prefix at most once.
use crate::{
    File, Id, Repo,
    store::{BLOB, NODE, Prepared},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Node {
    pub file: Option<File<Id>>,
    pub children: BTreeMap<u8, Id>,
}

impl Node {
    /// The same ID may be reachable at several depths or as part of a
    /// reserved component. Validate it in the context of each path.
    pub(crate) fn validate_at(&self, prefix: &str) -> Result<()> {
        ensure!(
            self.children
                .keys()
                .all(|edge| edge.is_ascii() && prefix.len() < 240),
            "invalid tree depth or edge"
        );
        if self.file.is_some() {
            crate::check_path(prefix)?;
            ensure!(!self.children.contains_key(&b'/'), "namespace conflict");
        } else {
            ensure!(
                prefix.is_empty() || !self.children.is_empty(),
                "empty non-root subtree"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tree_cases.rs"]
mod cases;

pub type Index = BTreeMap<String, File<Id>>;
pub(crate) type Patch = BTreeMap<String, Option<File<Id>>>;
type Edit<'a> = (&'a str, &'a Option<File<Id>>);

/// A scoped record needs both the old file proofs and the new path copies.
/// Collect them in one walk, without inserting anything before confirmation.
#[derive(Default)]
pub(crate) struct PendingPatch {
    pub before: Patch,
    pub nodes: Vec<Prepared>,
}

impl Repo {
    pub(crate) fn node(&self, id: &str) -> Result<Node> {
        Ok(serde_json::from_slice(&self.get(NODE, id)?)?)
    }
    pub(crate) fn lookup(&self, root: &str, p: &str) -> Result<Option<File<Id>>> {
        self.lookup_with(root, p, true, |id, _| self.node(id))
    }
    /// Exact file membership for comparing trees. A directory is not a file;
    /// addition safety is checked on the resulting tree, after all deletions.
    pub(crate) fn entry_at(&self, root: &str, p: &str) -> Result<Option<File<Id>>> {
        self.lookup_with(root, p, false, |id, _| self.node(id))
    }
    pub(crate) fn lookup_with(
        &self,
        root: &str,
        p: &str,
        strict: bool,
        mut load: impl FnMut(&str, &str) -> Result<Node>,
    ) -> Result<Option<File<Id>>> {
        crate::check_path(p)?;
        self.count(|s| s.path_lookups += 1);
        let mut node = load(root, "")?;
        for (offset, edge) in p.bytes().enumerate() {
            ensure!(
                !strict || edge != b'/' || node.file.is_none(),
                "file is an ancestor: {p}"
            );
            let Some(id) = node.children.get(&edge) else {
                return Ok(None);
            };
            node = load(id, &p[..=offset])?;
        }
        ensure!(
            !strict || !node.children.contains_key(&b'/'),
            "directory: {p}"
        );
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
        self.patch_inner(root, patch, None, None)
    }
    pub(crate) fn patch_version(&self, version: &str, patch: &Patch) -> Result<Id> {
        self.patch_snapshot(&self.commit(version)?.snapshot, patch, version)
    }
    pub(crate) fn patch_snapshot(&self, root: &str, patch: &Patch, version: &str) -> Result<Id> {
        self.patch_inner(root, patch, None, Some(version))
    }
    pub(crate) fn prepare_patch(&self, root: &str, patch: &Patch) -> Result<(Id, PendingPatch)> {
        self.count(|s| s.path_lookups += patch.len() as u64);
        let mut pending = PendingPatch::default();
        let snapshot = self.patch_inner(root, patch, Some(&mut pending), None)?;
        Ok((snapshot, pending))
    }
    fn patch_inner(
        &self,
        root: &str,
        patch: &Patch,
        pending: Option<&mut PendingPatch>,
        version: Option<&str>,
    ) -> Result<Id> {
        let edits: Vec<_> = patch.iter().map(|(p, f)| (p.as_str(), f)).collect();
        self.update_node(Some(root), &edits, 0, pending, version)?
            .context("missing root")
    }
    fn update_node(
        &self,
        id: Option<&str>,
        mut edits: &[Edit<'_>],
        depth: usize,
        mut pending: Option<&mut PendingPatch>,
        version: Option<&str>,
    ) -> Result<Option<Id>> {
        let mut n = id
            .map(|k| self.node(k))
            .transpose()
            .map_err(|e| {
                let prefix = edits.first().map_or("", |(path, _)| &path[..depth]);
                crate::gap::Missing::locate(e, version, prefix)
            })?
            .unwrap_or_default();
        if pending.is_some()
            && id.is_some()
            && let Some((path, _)) = edits.first()
        {
            n.validate_at(&path[..depth])?;
        }
        if let Some(&(p, file)) = edits.first()
            && p.len() == depth
        {
            if let Some(proof) = &mut pending {
                ensure!(!n.children.contains_key(&b'/'), "directory: {p}");
                proof.before.insert(p.to_owned(), n.file.take());
            }
            n.file = file.clone();
            edits = &edits[1..];
        }
        while let Some((p, _)) = edits.first() {
            let edge = p.as_bytes()[depth];
            if pending.is_some() {
                ensure!(edge != b'/' || n.file.is_none(), "file is an ancestor: {p}");
            }
            let len = edits.partition_point(|(p, _)| p.as_bytes()[depth] == edge);
            let old = n.children.get(&edge).map(String::as_str);
            match self.update_node(
                old,
                &edits[..len],
                depth + 1,
                pending.as_deref_mut(),
                version,
            )? {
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
        if depth != 0 && n.file.is_none() && n.children.is_empty() {
            return Ok(None);
        }
        if let Some(proof) = pending {
            let object = Prepared::new(NODE, serde_json::to_vec(&n)?)?;
            let next = object.id().clone();
            // Already read and verified this exact node in the pinned epoch.
            if id != Some(next.as_str()) {
                proof.nodes.push(object);
            }
            Ok(Some(next))
        } else {
            Ok(Some(self.put_json(NODE, &n)?))
        }
    }
    /// Compare just the two versions' differences. An unchanged edge is
    /// inherited, not a claim that its contents are locally available.
    pub(crate) fn changed_indexes(&self, old: &str, new: &str) -> Result<[Index; 2]> {
        self.changed_indexes_with(old, new, |_, id, _| self.node(id))
    }
    pub(crate) fn changed_indexes_with(
        &self,
        old: &str,
        new: &str,
        load: impl Fn(usize, &str, &str) -> Result<Node>,
    ) -> Result<[Index; 2]> {
        let mut out: [Index; 2] = Default::default();
        let mut pending = vec![(String::new(), [Some(old.to_owned()), Some(new.to_owned())])];
        while let Some((prefix, ids)) = pending.pop() {
            if ids[0] == ids[1] {
                continue;
            }
            let mut files = [None, None];
            let mut children = BTreeMap::<u8, [Option<Id>; 2]>::new();
            for (slot, id) in ids.into_iter().enumerate() {
                let Some(id) = id else { continue };
                let node = load(slot, &id, &prefix)
                    .with_context(|| format!("required index path {prefix:?}, node {id}"))?;
                node.validate_at(&prefix)?;
                files[slot] = node.file;
                for (edge, child) in node.children {
                    children.entry(edge).or_default()[slot] = Some(child);
                }
            }
            if files[0] != files[1] {
                for (index, entry) in out.iter_mut().zip(files) {
                    if let Some(file) = entry {
                        index.insert(prefix.clone(), file);
                        self.count(|s| s.paths_enumerated += 1);
                    }
                }
            }
            for (edge, pair) in children {
                if pair[0] != pair[1] {
                    let mut next = prefix.clone();
                    next.push(edge.into());
                    pending.push((next, pair));
                }
            }
        }
        Ok(out)
    }
    /// Walk all three roots in lockstep. A pruned path has the same value
    /// on all sides, so both rename comparisons and ordinary three-way
    /// comparisons are invariant under replacing that value by None.
    pub(crate) fn comparison_indexes(&self, heads: [&str; 3], epoch: i64) -> Result<[Index; 3]> {
        let mut out: [Index; 3] = Default::default();
        let mut roots: [Option<Id>; 3] = Default::default();
        for (slot, head) in roots.iter_mut().zip(heads) {
            *slot = Some(self.commit(head)?.snapshot);
        }
        let mut stack = vec![(String::new(), roots)];
        let mut checked = std::collections::BTreeSet::new();
        while let Some((prefix, ids)) = stack.pop() {
            let same = ids[0] == ids[1] && ids[1] == ids[2];
            if same && let Some(id) = &ids[0] {
                if self.certified(epoch, id, "index", &prefix)? {
                    #[cfg(feature = "hub-trials")]
                    self.prepare.count(|c| c.index_hits += 1);
                    continue;
                }
                #[cfg(feature = "hub-trials")]
                self.prepare.count(|c| c.index_misses += 1);
                // A matching ID alone is not proof that a sparse replica has
                // the subtree. Cache only after the entire walk succeeds.
                checked.insert((id.clone(), prefix.clone()));
            }
            let mut children = BTreeMap::<u8, [Option<Id>; 3]>::new();
            for (slot, id) in ids.into_iter().enumerate() {
                let Some(id) = id else { continue };
                let node = self
                    .node(&id)
                    .map_err(|e| crate::gap::Missing::locate(e, Some(heads[slot]), &prefix))?;
                node.validate_at(&prefix)?;
                if let Some(file) = node.file {
                    self.count(|s| s.paths_enumerated += 1);
                    if !same {
                        out[slot].insert(prefix.clone(), file);
                    }
                }
                for (edge, child) in node.children {
                    children.entry(edge).or_default()[slot] = Some(child);
                }
            }
            for (edge, child) in children {
                let mut p = prefix.clone();
                p.push(edge.into());
                stack.push((p, child));
            }
        }
        self.certify(
            epoch,
            checked
                .iter()
                .map(|(id, prefix)| (id, "index", prefix.as_str())),
        )?;
        Ok(out)
    }
    #[cfg(test)]
    pub(crate) fn full_comparison_index(&self, commit: &str) -> Result<Index> {
        self.index_with(commit, |id, prefix| {
            self.node(id)
                .map_err(|e| crate::gap::Missing::locate(e, Some(commit), prefix))
        })
    }
    /// Full metadata enumeration, not used in scoped recording.
    pub fn index(&self, commit: &str) -> Result<Index> {
        self.index_with(commit, |id, _| self.node(id))
    }
    fn index_with(&self, commit: &str, load: impl Fn(&str, &str) -> Result<Node>) -> Result<Index> {
        let mut out = Index::new();
        let mut stack = vec![(String::new(), self.commit(commit)?.snapshot)];
        while let Some((prefix, id)) = stack.pop() {
            let n = load(&id, &prefix)?;
            n.validate_at(&prefix)?;
            if let Some(file) = n.file {
                self.count(|s| s.paths_enumerated += 1);
                out.insert(prefix.clone(), file);
            }
            for (edge, child) in n.children {
                let mut p = prefix.clone();
                p.push(edge.into());
                stack.push((p, child));
            }
        }
        Ok(out)
    }
}
