//! Bounded traversal of physical parent edges. No object inventory or blob
//! reads. The same traversal selects metadata for an offline replica.
use crate::{
    Commit, Edit, File, Id, Origin, Repo, Tip,
    history::REWRITE,
    store::{COMMIT, NODE, digest},
    tree::Node,
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_STEPS: usize = 4096;
const MAX_METADATA: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileCursor {
    pub id: Id,
    pub path: String,
}

/// One changed edge, not necessarily one commit: both parents of a merge
/// can contribute a different comparison with the result.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct FileEvent {
    pub version: FileCursor,
    pub parent: FileCursor,
    pub before: Option<File<Id>>,
    pub after: Option<File<Id>>,
    pub operation: String,
    pub origin: Origin,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct FileLog {
    pub events: Vec<FileEvent>,
    /// Resume each branch here. No assertion is made about earlier ancestry.
    pub next: Vec<FileCursor>,
}

#[derive(Default)]
pub(crate) struct Metadata {
    pub(crate) objects: BTreeMap<Id, (&'static str, Vec<u8>)>,
    intents: BTreeMap<Id, String>,
    bytes: usize,
}

impl Metadata {
    pub(crate) fn read<T: DeserializeOwned>(
        &mut self,
        repo: &Repo,
        kind: &'static str,
        id: &str,
    ) -> Result<T> {
        if !self.objects.contains_key(id) {
            let body = repo.get(kind, id)?;
            self.bytes += body.len();
            ensure!(
                self.bytes <= MAX_METADATA,
                "history metadata limit; request a smaller depth"
            );
            self.objects.insert(id.into(), (kind, body));
        } else {
            #[cfg(feature = "hub-trials")]
            repo.prepare.count(|c| c.metadata_hits += 1);
        }
        let (saved, raw) = &self.objects[id];
        ensure!(*saved == kind, "history type mismatch");
        if kind == COMMIT {
            return crate::store::decode_record(raw);
        }
        Ok(serde_json::from_slice(raw)?)
    }

    pub(crate) fn entry(
        &mut self,
        repo: &Repo,
        version: &str,
        c: &Commit,
        path: &str,
    ) -> Result<Option<File<Id>>> {
        repo.lookup_with(&c.snapshot, path, false, |id, prefix| {
            let node: Node = self
                .read(repo, NODE, id)
                .map_err(|e| crate::gap::Missing::locate(e, Some(version), prefix))?;
            node.validate_at(prefix)?;
            Ok(node)
        })
    }

    // A message-only amend preserves one physical edge. Unwrap only those
    // rewrites, back to an ordinary move. Even identical endpoint values
    // cannot prove continuity across a squash, split or draft amend.
    fn ordinary_move(
        &mut self,
        repo: &Repo,
        c: &Commit,
        local: &mut Option<BTreeMap<Id, String>>,
    ) -> Result<bool> {
        let mut origin = c.origin.clone();
        let mut message = c.message.clone();
        while let Origin::Rewrite(id) = origin {
            let raw = if let Some(raw) = repo.db.get::<String>("identity_intents", &[&id])? {
                raw
            } else {
                // Full stores index rewrite events separately from objects.
                // Sparse stores need just the authenticated intent, not a
                // successor relation or a complete identity walk.
                if local.is_none() {
                    let mut index = BTreeMap::new();
                    for (_, event) in repo.relations()? {
                        index.insert(
                            event.intent()?,
                            serde_json::to_string(&(event.task, event.expected, event.edit))?,
                        );
                    }
                    *local = Some(index);
                }
                local
                    .as_ref()
                    .and_then(|index| index.get(&id))
                    .ok_or_else(|| crate::gap::Missing::new("rewrite-intent", &id))?
                    .clone()
            };
            ensure!(
                digest(REWRITE, raw.as_bytes()) == id,
                "invalid rewrite intent"
            );
            self.bytes += raw.len();
            ensure!(
                self.bytes <= MAX_METADATA && self.intents.len() < MAX_STEPS,
                "history provenance limit"
            );
            let (_, expected, edit): (String, Tip, Edit) = serde_json::from_str(&raw)?;
            self.intents.insert(id, raw);
            let Edit::Amend {
                draft: None,
                message: amended,
            } = edit
            else {
                return Ok(false);
            };
            let prior: Commit = self.read(repo, COMMIT, &expected.head)?;
            ensure!(
                amended == message
                    && prior.parents == c.parents
                    && prior.snapshot == c.snapshot
                    && prior.renames == c.renames,
                "inconsistent amended move"
            );
            origin = prior.origin;
            message = prior.message;
        }
        Ok(origin == Origin::Ordinary)
    }

    fn walk(&mut self, repo: &Repo, head: &str, path: &str, depth: usize) -> Result<FileLog> {
        crate::check_path(path)?;
        ensure!(
            (1..=MAX_STEPS).contains(&depth),
            "depth must be 1..={MAX_STEPS}"
        );
        let epoch = repo.epoch()?;
        let start = FileCursor {
            id: head.into(),
            path: path.into(),
        };
        let mut local = None;
        let mut pending = VecDeque::from([(start, 0)]);
        let mut seen = BTreeSet::new();
        let mut log = FileLog {
            events: vec![],
            next: vec![],
        };
        while let Some((cursor, level)) = pending.pop_front() {
            if !seen.insert(cursor.clone()) {
                continue;
            }
            ensure!(
                seen.len() <= MAX_STEPS + 1,
                "history too wide; request a smaller depth"
            );
            let c: Commit = self.read(repo, COMMIT, &cursor.id)?;
            ensure!(c.parents.len() <= 2, "invalid history parents");
            if c.parents.is_empty() {
                continue;
            }
            if level == depth {
                log.next.push(cursor);
                continue;
            }
            // An ordinary move is a checked, single-step edge. A rewrite's
            // list can contain transient names, and is not a FileId mapping.
            let mut src = &cursor.path;
            let mut dst = &cursor.path;
            if let Some(edges) = &c.renames {
                for (from, to) in edges {
                    if *from == cursor.path || *to == cursor.path {
                        if src == dst && !self.ordinary_move(repo, &c, &mut local)? {
                            break;
                        }
                        ensure!(
                            src == dst && from != to && c.parents.len() == 1,
                            "ambiguous move"
                        );
                        (src, dst) = (from, to);
                    }
                }
            }
            let after = self.entry(repo, &cursor.id, &c, dst)?;
            for id in &c.parents {
                let parent: Commit = self.read(repo, COMMIT, id)?;
                let before = self.entry(repo, id, &parent, src)?;
                if src != dst {
                    ensure!(
                        before.is_some()
                            && before == after
                            && self.entry(repo, id, &parent, dst)?.is_none()
                            && self.entry(repo, &cursor.id, &c, src)?.is_none(),
                        "invalid move at {}",
                        cursor.id
                    );
                }
                let prior = FileCursor {
                    id: id.clone(),
                    path: src.clone(),
                };
                if src != dst || before != after {
                    log.events.push(FileEvent {
                        version: FileCursor {
                            id: cursor.id.clone(),
                            path: dst.clone(),
                        },
                        parent: prior.clone(),
                        before: before.clone(),
                        after: after.clone(),
                        operation: c.operation.clone(),
                        origin: c.origin.clone(),
                    });
                }
                // A creation starts a new incarnation, even if an older file
                // at this path had identical bytes. Start a new query to see it.
                if before.is_some() || after.is_none() {
                    pending.push_back((prior, level + 1));
                }
            }
        }
        repo.check_epoch(epoch)?;
        Ok(log)
    }
}

impl Repo {
    /// Read only the local physical history, newest edges first (breadth first).
    pub fn file_log(&self, head: &str, path: &str, depth: usize) -> Result<FileLog> {
        Metadata::default().walk(self,head,path,depth).with_context(||format!("file-log {head}:{path}; for missing metadata use fetch-history SOURCE {head} {path} --depth {depth}"))
    }

    /// Copy immutable commits, selected path proofs and move intents. Do not install
    /// successor relations, update refs, or publish completeness certificates.
    pub fn fetch_history(
        &self,
        source: &Repo,
        head: &str,
        path: &str,
        depth: usize,
    ) -> Result<FileLog> {
        source.require_source()?;
        ensure!(self.actor != source.actor, "expected independent stores");
        let mut data = Metadata::default();
        let log = data
            .walk(source, head, path, depth)
            .with_context(|| format!("source history unavailable for {head}:{path}"))?;
        let tx = self.write()?;
        for (id, (kind, raw)) in data.objects {
            ensure!(self.put(kind, &raw)? == id, "wrong history object");
        }
        for (id, raw) in data.intents {
            if !tx.contains("identity_intents", &[&id])? {
                tx.insert("identity_intents", &[&id], &raw)?;
            }
        }
        tx.commit()?;
        Ok(log)
    }
}
