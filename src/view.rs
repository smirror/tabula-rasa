//! A view references a fixed snapshot. Only explicit edits become writable files.
use crate::{work, File, Repo, Tip};
use anyhow::{ensure, Result};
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
            work::restore(temp.path(), p, &self.read(repo, p)?)?;
        }
        // Single writer owns the destination's parent. No automatic refresh or deletion.
        std::fs::rename(temp.path(), root)?;
        Ok(())
    }
}
