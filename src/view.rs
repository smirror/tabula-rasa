//! A view references a fixed snapshot. Only explicit edits become writable files.
use crate::{File, Repo, Tip, work};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    pub task: String,
    pub pinned: Tip,
}

impl Repo {
    pub fn view(&self, task: &str) -> Result<View> {
        Ok(View {
            task: task.into(),
            pinned: self.tip(task)?,
        })
    }
}
impl View {
    pub fn read(&self, repo: &Repo, p: &str) -> Result<File<Vec<u8>>> {
        repo.read(&self.pinned.head, p)
    }
    /// New directory only. A failed expansion leaves no ambiguous partial view.
    pub fn expand(&self, repo: &Repo, root: &Path, paths: &[String]) -> Result<()> {
        ensure!(!root.try_exists()?, "view already exists");
        let parent = root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let temp = tempfile::tempdir_in(parent)?;
        for p in paths {
            let file = self.read(repo, p)?;
            work::restore(temp.path(), p, &file)?;
            repo.count(|s| s.materialized_bytes += file.data.len() as u64);
        }
        // Single writer owns the destination's parent. No automatic refresh or deletion.
        std::fs::rename(temp.path(), root)?;
        Ok(())
    }
}
