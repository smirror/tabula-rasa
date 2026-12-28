//! Stable identities derived from immutable creation events. No mutable name
//! registry, snapshot re-encoding or per-record lookup is needed. Sparse peers
//! can carry just the commit, path and rewrite-intent preimages used below.
use crate::{
    Commit, Edit, File, FileCursor, Id, Origin, Repo, Tip,
    file_log::Metadata,
    history::REWRITE,
    store::{COMMIT, MAX_BYTES, NODE, digest},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct IdentityStep {
    pub version: FileCursor,
    pub file_id: Id,
    pub via: Vec<FileCursor>,
    pub relation: &'static str,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct FileIdentity {
    pub file_id: Id,
    pub birth: FileCursor,
    /// Postorder, so a step's inputs have already been explained.
    pub lineage: Vec<IdentityStep>,
}

type Intent = (String, Tip, Edit);

/// A sparse witness contains no REWRITE events. An intent is authenticated
/// by the output commit itself, not evidence to publish a successor relation.
#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Witness {
    commits: BTreeMap<Id, String>,
    nodes: BTreeMap<Id, String>,
    intents: BTreeMap<Id, String>,
}

#[derive(Default)]
struct Walk {
    meta: Metadata,
    intents: BTreeMap<Id, String>,
    local: Option<BTreeMap<Id, String>>,
}

impl Walk {
    fn intent(&mut self, r: &Repo, id: &str) -> Result<Intent> {
        if !self.intents.contains_key(id) {
            let exists:bool=r.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='identity_intents')",[],|row|row.get(0))?;
            let cached: Option<String> = if exists {
                r.db.query_row(
                    "SELECT data FROM identity_intents WHERE id=?",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
            } else {
                None
            };
            let raw = if let Some(raw) = cached {
                raw
            } else {
                if self.local.is_none() {
                    let mut intents = BTreeMap::new();
                    for (_, event) in r.relations()? {
                        let key = event.intent()?;
                        intents.insert(
                            key,
                            serde_json::to_string(&(event.task, event.expected, event.edit))?,
                        );
                    }
                    self.local = Some(intents);
                }
                self.local
                    .as_ref()
                    .and_then(|all| all.get(id))
                    .context("missing rewrite intent; fetch identity metadata")?
                    .clone()
            };
            ensure!(
                digest(REWRITE, raw.as_bytes()) == id,
                "invalid rewrite intent"
            );
            self.intents.insert(id.into(), raw);
        }
        Ok(serde_json::from_str(&self.intents[id])?)
    }

    fn entry(&mut self, r: &Repo, id: &str, path: &str) -> Result<Option<File<Id>>> {
        let c: Commit = self.meta.read(r, COMMIT, id)?;
        self.meta.entry(r, &c, path)
    }

    fn inputs(&mut self, r: &Repo, at: &FileCursor) -> Result<(&'static str, Vec<FileCursor>)> {
        let path = &at.path;
        let c: Commit = self.meta.read(r, COMMIT, &at.id)?;
        let file = self.meta.entry(r, &c, path)?.context("absent file")?;
        let same_path = |id: &str| FileCursor {
            id: id.into(),
            path: path.clone(),
        };
        match &c.origin {
            Origin::Unknown => bail!("unknown history provenance at {}", at.id),
            Origin::Rewrite(intent) => {
                let [parent] = c.parents.as_slice() else {
                    bail!("invalid rewrite parents")
                };
                let (_, expected, edit) = self.intent(r, intent)?;
                let (source, partial) = match edit {
                    Edit::Amend { draft, .. } => (draft.unwrap_or(expected.head), false),
                    Edit::Squash { .. } => (expected.head, false),
                    Edit::Split { first } => {
                        let old: Commit = self.meta.read(r, COMMIT, &expected.head)?;
                        if old.snapshot == c.snapshot {
                            (expected.head, false)
                        } else {
                            ensure!(old.parents == c.parents, "wrong split parent");
                            if first.contains(path) {
                                (expected.head, true)
                            } else {
                                (parent.clone(), true)
                            }
                        }
                    }
                    Edit::Undo { .. } => bail!("undo cannot produce a commit"),
                };
                let input: Commit = self.meta.read(r, COMMIT, &source)?;
                ensure!(
                    partial || input.snapshot == c.snapshot,
                    "inconsistent rewrite snapshot"
                );
                ensure!(
                    self.meta.entry(r, &input, path)?.as_ref() == Some(&file),
                    "inconsistent rewrite entry"
                );
                Ok(("rewrite", vec![same_path(&source)]))
            }
            Origin::Ordinary => match c.parents.as_slice() {
                [parent] => {
                    let mut previous = None;
                    for (from, to) in c
                        .renames
                        .as_deref()
                        .context("legacy history lacks move provenance")?
                    {
                        ensure!(from != path, "move source still present");
                        if to == path {
                            ensure!(previous.replace(from).is_none(), "ambiguous move");
                        }
                    }
                    let prior = self.entry(r, parent, path)?;
                    if let Some(from) = previous {
                        ensure!(
                            prior.is_none()
                                && self.entry(r, parent, from)?.as_ref() == Some(&file)
                                && self.meta.entry(r, &c, from)?.is_none(),
                            "invalid move"
                        );
                        Ok((
                            "move",
                            vec![FileCursor {
                                id: parent.clone(),
                                path: from.clone(),
                            }],
                        ))
                    } else if let Some(prior) = prior {
                        Ok((
                            if prior == file { "unchanged" } else { "edit" },
                            vec![same_path(parent)],
                        ))
                    } else {
                        Ok(("create", vec![]))
                    }
                }
                [left, right] => {
                    ensure!(c.renames.is_none() && left != right, "ambiguous merge");
                    let mut inputs = vec![];
                    for id in [left, right] {
                        if self.entry(r, id, path)?.is_some() {
                            inputs.push(same_path(id));
                        }
                    }
                    Ok(("merge", inputs))
                }
                _ => bail!("missing file origin"),
            },
        }
    }

    fn trace(&mut self, r: &Repo, head: &str, path: &str) -> Result<FileIdentity> {
        crate::check_path(path)?;
        let start = FileCursor {
            id: head.into(),
            path: path.into(),
        };
        let mut stack = vec![(start.clone(), None)];
        let mut active = BTreeSet::new();
        let mut done = BTreeMap::<FileCursor, (Id, FileCursor)>::new();
        let mut lineage = vec![];
        while let Some((at, finish)) = stack.pop() {
            if done.contains_key(&at) {
                continue;
            }
            let Some((mut relation, via)) = finish else {
                ensure!(active.insert(at.clone()), "cyclic identity proof");
                ensure!(
                    active.len() + done.len() <= 65536,
                    "identity graph too large"
                );
                let inputs = self.inputs(r, &at)?;
                let parents = inputs.1.clone();
                stack.push((at, Some(inputs)));
                stack.extend(parents.into_iter().rev().map(|p| (p, None)));
                continue;
            };
            active.remove(&at);
            let sources = via.iter().map(|p| &done[p]).collect::<BTreeSet<_>>();
            // A collision of independent creations is a join, not evidence
            // that either input was the other. Retain both lineages.
            let (file_id, birth) = if sources.len() == 1 {
                (*sources.first().unwrap()).clone()
            } else {
                if sources.len() > 1 {
                    relation = "join";
                }
                let bytes = serde_json::to_vec(&(&at.id, &at.path))?;
                (digest("file-id-v1", &bytes), at.clone())
            };
            done.insert(at.clone(), (file_id.clone(), birth));
            lineage.push(IdentityStep {
                version: at,
                file_id,
                via,
                relation,
            });
        }
        let (file_id, birth) = done.remove(&start).context("missing identity")?;
        Ok(FileIdentity {
            file_id,
            birth,
            lineage,
        })
    }

    fn witness(self) -> Result<Witness> {
        let mut proof = Witness {
            intents: self.intents,
            ..Default::default()
        };
        for (id, (kind, bytes)) in self.meta.objects {
            let map = match kind {
                COMMIT => &mut proof.commits,
                NODE => &mut proof.nodes,
                _ => bail!("unexpected identity object"),
            };
            map.insert(id, String::from_utf8(bytes)?);
        }
        Ok(proof)
    }
}

impl Repo {
    /// Derive the stable identity using local metadata only.
    pub fn file_identity(&self, head: &str, path: &str) -> Result<FileIdentity> {
        let tx = self.db.unchecked_transaction()?;
        let result = Walk::default().trace(self, head, path)?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn identity_witness(&self, head: &str, path: &str) -> Result<Vec<u8>> {
        let tx = self.db.unchecked_transaction()?;
        let mut walk = Walk::default();
        walk.trace(self, head, path)?;
        tx.commit()?;
        let bytes = serde_json::to_vec(&walk.witness()?)?;
        ensure!(bytes.len() <= MAX_BYTES, "identity witness too large");
        Ok(bytes)
    }

    pub(crate) fn import_identity(
        &self,
        head: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<FileIdentity> {
        ensure!(bytes.len() <= MAX_BYTES, "identity witness too large");
        let proof: Witness = serde_json::from_slice(bytes)?;
        let tx = self.write()?;
        for (kind, map) in [(NODE, &proof.nodes), (COMMIT, &proof.commits)] {
            for (id, data) in map {
                ensure!(
                    self.put(kind, data.as_bytes())? == *id,
                    "incorrect witness object"
                );
            }
        }
        if !proof.intents.is_empty() {
            self.db.execute_batch("CREATE TABLE IF NOT EXISTS identity_intents(id TEXT PRIMARY KEY,data TEXT NOT NULL) WITHOUT ROWID")?;
            for (id, raw) in &proof.intents {
                ensure!(
                    digest(REWRITE, raw.as_bytes()) == *id,
                    "wrong intent address"
                );
                self.db.execute(
                    "INSERT OR IGNORE INTO identity_intents VALUES(?,?)",
                    params![id, raw],
                )?;
            }
        }
        let mut walk = Walk::default();
        let result = walk.trace(self, head, path)?;
        ensure!(
            walk.witness()? == proof,
            "incomplete or unrelated identity metadata"
        );
        tx.commit()?;
        Ok(result)
    }

    pub fn fetch_identity(&self, source: &Repo, head: &str, path: &str) -> Result<FileIdentity> {
        ensure!(self.actor != source.actor, "expected independent stores");
        self.import_identity(head, path, &source.identity_witness(head, path)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Change;
    #[test]
    fn reject_missing_provenance_and_unrelated_witness_material() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("r"))?;
        let dest = Repo::init(tmp.path().join("d"))?;
        let head = r
            .record_fast(
                "work",
                &r.tip("work")?,
                vec![Change::Put("a".into(), File::plain(vec![1]))],
                "new",
                "new",
                |_| Ok(File::plain(vec![1])),
            )?
            .head;
        let mut c = r.commit(&head)?;
        c.renames = None;
        let old = r.put_json(COMMIT, &c)?;
        assert!(r.file_identity(&old, "a").is_err());
        c.origin = Origin::Unknown;
        let unknown = r.put_json(COMMIT, &c)?;
        assert!(r.file_identity(&unknown, "a").is_err());
        let mut proof: Witness = serde_json::from_slice(&r.identity_witness(&head, "a")?)?;
        proof
            .commits
            .insert(unknown.clone(), serde_json::to_string(&c)?);
        assert!(
            dest.import_identity(&head, "a", &serde_json::to_vec(&proof)?)
                .is_err()
        );
        assert!(dest.commit(&head).is_err() && dest.commit(&unknown).is_err());
        proof.commits.remove(&unknown);
        proof.nodes.clear();
        assert!(
            dest.import_identity(&head, "a", &serde_json::to_vec(&proof)?)
                .is_err()
        );
        assert!(dest.commit(&head).is_err());
        Ok(())
    }
}
