//! Exact path deltas. The default compares addresses and executable bits,
//! without expanding either snapshot or requiring any file contents.
use crate::{
    File, Id, Repo,
    store::{BLOB, MAX_BYTES, digest},
    work,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    Unchanged,
    Added,
    Modified,
    MissingFromView,
    Absent,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct WorkStatus {
    pub state: WorkState,
    pub recorded: Option<File<Id>>,
    pub working: Option<File<Id>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentDelta>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct PathDelta {
    pub before: Option<File<Id>>,
    pub after: Option<File<Id>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentDelta>,
}

/// A single exact replacement, not a minimal edit script. Preserve line
/// endings, including the absence of a final newline.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentDelta {
    Binary,
    Text {
        line: usize,
        removed: String,
        added: String,
    },
}

fn replacement(old: &[u8], new: &[u8]) -> ContentDelta {
    let (Ok(old), Ok(new)) = (std::str::from_utf8(old), std::str::from_utf8(new)) else {
        return ContentDelta::Binary;
    };
    if old.contains('\0') || new.contains('\0') {
        return ContentDelta::Binary;
    }
    let mut start = 0;
    let mut line = 1;
    for (a, b) in old.split_inclusive('\n').zip(new.split_inclusive('\n')) {
        if a != b {
            break;
        }
        start += a.len();
        line += 1;
    }
    let mut suffix = 0;
    for (a, b) in old[start..]
        .split_inclusive('\n')
        .rev()
        .zip(new[start..].split_inclusive('\n').rev())
    {
        if a != b {
            break;
        }
        suffix += a.len();
    }
    ContentDelta::Text {
        line,
        removed: old[start..old.len() - suffix].into(),
        added: new[start..new.len() - suffix].into(),
    }
}

fn charge(bytes: &mut usize, len: usize) -> Result<()> {
    *bytes += len;
    ensure!(
        *bytes <= 2 * MAX_BYTES,
        "text diff too large; select fewer paths"
    );
    Ok(())
}

impl Repo {
    fn diff_body(
        &self,
        version: &str,
        path: &str,
        entry: &Option<File<Id>>,
        bytes: &mut usize,
    ) -> Result<Vec<u8>> {
        let Some(file) = entry else { return Ok(vec![]) };
        let data = self.get(BLOB, &file.data).with_context(|| {
            format!(
                "need body for {version}:{path}; if missing, fetch-body SOURCE {version} {path}"
            )
        })?;
        charge(bytes, data.len())?;
        Ok(data)
    }

    /// Inspect only the named paths of a pinned working view. Unmaterialized
    /// files never imply a deletion or a change to the repository.
    pub fn work_status(
        &self,
        head: &str,
        root: &Path,
        paths: &[String],
        text: bool,
    ) -> Result<BTreeMap<String, WorkStatus>> {
        ensure!(!paths.is_empty(), "explicit paths required");
        let epoch = self.epoch()?;
        let snapshot = self.commit(head)?.snapshot;
        let mut out = BTreeMap::new();
        let mut bytes = 0;
        for path in paths {
            ensure!(!out.contains_key(path), "duplicate path: {path}");
            let recorded = self
                .lookup(&snapshot, path)
                .with_context(|| format!("need index for {head}:{path}"))?;
            let input = match work::read(root, path) {
                Ok(f) => Some(f),
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    work::check_absent(root, path)?;
                    None
                }
                Err(e) => return Err(e.context(format!("cannot inspect {path}"))),
            };
            let working = input.as_ref().map(|f| File {
                data: digest(BLOB, &f.data),
                executable: f.executable,
            });
            let state = match (&recorded, &working) {
                (None, None) => WorkState::Absent,
                (Some(_), None) => WorkState::MissingFromView,
                (None, Some(_)) => WorkState::Added,
                (Some(a), Some(b)) if a == b => WorkState::Unchanged,
                _ => WorkState::Modified,
            };
            let content = if text
                && let Some(current) = input
                && recorded.as_ref().map(|f| &f.data) != working.as_ref().map(|f| &f.data)
            {
                charge(&mut bytes, current.data.len())?;
                Some(replacement(
                    &self.diff_body(head, path, &recorded, &mut bytes)?,
                    &current.data,
                ))
            } else {
                None
            };
            out.insert(
                path.clone(),
                WorkStatus {
                    state,
                    recorded,
                    working,
                    content,
                },
            );
        }
        self.check_epoch(epoch)?;
        Ok(out)
    }

    /// With no paths, descend just the unequal subtrees. In a sparse store
    /// an unknown changed edge is a missing proof, never a deletion.
    pub fn diff(
        &self,
        from: &str,
        to: &str,
        paths: &[String],
        text: bool,
    ) -> Result<BTreeMap<String, PathDelta>> {
        ensure!(!text || !paths.is_empty(), "--text requires explicit paths");
        let epoch = self.epoch()?;
        let old = self.commit(from)?.snapshot;
        let new = self.commit(to)?.snapshot;
        let mut changes = BTreeMap::new();
        if paths.is_empty() {
            let [before, mut after] = self.changed_indexes(&old, &new)?;
            for (path, entry) in before {
                let next = after.remove(&path);
                changes.insert(
                    path,
                    PathDelta {
                        before: Some(entry),
                        after: next,
                        content: None,
                    },
                );
            }
            for (path, entry) in after {
                changes.insert(
                    path,
                    PathDelta {
                        before: None,
                        after: Some(entry),
                        content: None,
                    },
                );
            }
        } else {
            for path in paths {
                // A file ancestor on one side still permits a child addition or deletion.
                let entry = |root: &str, version: &str| {
                    self.lookup_with(root, path, false, |id, prefix| {
                        let node = self.node(id).with_context(|| format!("need index for {version}:{path}"))?;
                        ensure!(
                            prefix != path || !node.children.contains_key(&b'/'),
                            "directory: {version}:{path}; specify individual files or omit paths and --text for a full metadata diff"
                        );
                        Ok(node)
                    })
                };
                let before = entry(&old, from)?;
                let after = entry(&new, to)?;
                ensure!(
                    before.is_some() || after.is_some(),
                    "path absent in both versions: {path}"
                );
                if before != after {
                    changes.insert(
                        path.clone(),
                        PathDelta {
                            before,
                            after,
                            content: None,
                        },
                    );
                }
            }
        }
        if text {
            let mut bytes = 0;
            for (path, change) in &mut changes {
                if change.before.as_ref().map(|f| &f.data) == change.after.as_ref().map(|f| &f.data)
                {
                    continue;
                }
                change.content = Some(replacement(
                    &self.diff_body(from, path, &change.before, &mut bytes)?,
                    &self.diff_body(to, path, &change.after, &mut bytes)?,
                ));
            }
        }
        self.check_epoch(epoch)?;
        Ok(changes)
    }
}
