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
    /// Only the selected body is required at the source. The local index is authoritative.
    pub fn fetch_body(&self, source: &Repo, head: &str, path: &str) -> Result<()> {
        let f = self
            .lookup(&self.commit(head)?.snapshot, path)?
            .context("absent")?;
        self.put(BLOB, &source.get(BLOB, &f.data)?)?;
        Ok(())
    }
}
