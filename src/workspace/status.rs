use super::{Workspace, disk, entry, load, lock};
use crate::{Repo, gap::Missing};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    pub workspace: Workspace,
    pub pending: Option<String>,
    pub files: BTreeMap<String, State>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Unchanged,
    Modified,
    Deleted,
    Added,
    Untracked,
    Unavailable,
    OutsideScope,
    Unsupported,
}

/// What an exactly named entry is on disk, without following links.
enum Kind {
    Regular,
    Directory,
    Unsupported,
}

impl Repo {
    pub fn workspace_status(&self, root: &Path) -> Result<Status> {
        let _lock = lock(root)?;
        let local = load(self, root)?;
        let workspace = local.workspace;
        let found = scan(root)?;
        let mut files = BTreeMap::new();

        for path in &workspace.paths {
            let blocked = path.match_indices('/').any(|(end, _)| {
                matches!(
                    found.get(&path[..end]),
                    Some(Kind::Regular | Kind::Unsupported)
                )
            });
            let present = match found.get(path) {
                _ if blocked => {
                    files.insert(path.clone(), State::Unsupported);
                    continue;
                }
                Some(Kind::Directory | Kind::Unsupported) => {
                    files.insert(path.clone(), State::Unsupported);
                    continue;
                }
                Some(Kind::Regular) => disk(root, path)?,
                None => None,
            };
            let state = match entry(self, &workspace.base, path) {
                Ok(base) => match (base, present) {
                    (before, after) if before == after => State::Unchanged,
                    (None, _) => State::Added,
                    (_, None) => State::Deleted,
                    _ => State::Modified,
                },
                Err(error) if error.is::<Missing>() => State::Unavailable,
                Err(error) => return Err(error),
            };
            files.insert(path.clone(), state);
        }

        let snapshot = match self.commit(&workspace.base.head) {
            Ok(commit) => Some(commit.snapshot),
            Err(error) if error.is::<Missing>() => None,
            Err(error) => return Err(error),
        };
        for (path, kind) in found {
            if matches!(kind, Kind::Directory) || files.contains_key(&path) {
                continue;
            }
            let state = if matches!(kind, Kind::Unsupported) || crate::check_path(&path).is_err() {
                State::Unsupported
            } else if let Some(snapshot) = &snapshot {
                // Exact file membership: a base directory is not a tracked file.
                match self.entry_at(snapshot, &path) {
                    Ok(Some(_)) => State::OutsideScope,
                    Ok(None) => State::Untracked,
                    Err(error) if error.is::<Missing>() => State::Unavailable,
                    Err(error) => return Err(error),
                }
            } else {
                State::Unavailable
            };
            files.insert(path, state);
        }

        Ok(Status {
            workspace,
            pending: local.pending.map(|pending| pending.request),
            files,
        })
    }
}

/// Enumerates everything below `root` except its own metadata directory.
fn scan(root: &Path) -> Result<BTreeMap<String, Kind>> {
    let mut found = BTreeMap::new();
    let mut directories = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = directories.pop() {
        for item in std::fs::read_dir(directory)? {
            let item = item?;
            let name = item.file_name();
            let name = name
                .to_str()
                .with_context(|| format!("non-UTF-8 workspace entry: {:?}", item.path()))?;
            if prefix.is_empty() && name == ".tabula" {
                continue;
            }
            let path = format!("{prefix}{name}");
            let metadata = item.metadata()?;
            let kind = if metadata.is_dir() {
                directories.push((item.path(), format!("{path}/")));
                Kind::Directory
            } else if metadata.is_file() && metadata.nlink() == 1 {
                Kind::Regular
            } else {
                Kind::Unsupported
            };
            found.insert(path, kind);
        }
    }
    Ok(found)
}
