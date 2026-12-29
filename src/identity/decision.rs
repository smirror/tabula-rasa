//! Local positive certificates for the ID-only part of managed comparisons.
//! Nothing here certifies a blob, a rule, a presentation or an answer.
use super::{COMMIT, Commit, FileCursor, Id, Origin, Repo, Walk, digest};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;

// Keep in sync with file_log::Metadata::read.
const MAX_METADATA: usize = 64 * 1024 * 1024;

struct Proof {
    file_id: Id,
    // The entire proof stays at the requested path, including its birth.
    birth: Id,
    bytes: usize,
}

impl Proof {
    // Detect a damaged or displaced derived row, including a valid proof
    // from an earlier incarnation at the same path. Not authentication of
    // a database supplied by an untrusted party.
    fn binding(&self, version: &str, path: &str, epoch: i64) -> Result<Id> {
        let bytes =
            serde_json::to_vec(&(version, path, epoch, &self.file_id, &self.birth, self.bytes))?;
        Ok(digest("decision-file-proof-v2", &bytes))
    }
}

impl Repo {
    pub(crate) fn decision_file_id(&self, head: &str, path: &str) -> Result<Id> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase("identity");
        let tx = self.db.unchecked_transaction()?;
        crate::check_path(path)?;
        let epoch = self.epoch()?;
        if let Ok(Some((proof, fresh))) = self.ordinary_id(head, path, epoch) {
            tx.commit()?;
            if fresh {
                self.publish_file_id(head, path, epoch, &proof)?;
            }
            return Ok(proof.file_id);
        }
        // Replay from scratch in the same snapshot, including on a failed
        // probe: preserve the full walk's error order and repair locations.
        let full = Walk::default().trace(self, head, path)?;
        #[cfg(feature = "hub-trials")]
        self.prepare.count(|c| c.visited += full.lineage.len());
        tx.commit()?;
        Ok(full.file_id)
    }

    // Never promote a read transaction or publish under a later epoch, even
    // if the very same commit has been reinstalled since the proof was read.
    fn publish_file_id(&self, head: &str, path: &str, epoch: i64, proof: &Proof) -> Result<()> {
        let writer = self.write()?;
        self.check_epoch(epoch)?;
        writer.execute_batch(
            "CREATE TABLE IF NOT EXISTS decision_file_v2(
                version TEXT NOT NULL, path TEXT NOT NULL, epoch INTEGER NOT NULL,
                file_id TEXT NOT NULL, birth TEXT NOT NULL, bytes INTEGER NOT NULL,
                binding TEXT NOT NULL, PRIMARY KEY(version,path)) WITHOUT ROWID;",
        )?;
        writer
            .prepare_cached("INSERT OR REPLACE INTO decision_file_v2 VALUES(?,?,?,?,?,?,?)")?
            .execute(params![
                head,
                path,
                epoch,
                proof.file_id,
                proof.birth,
                u32::try_from(proof.bytes)?,
                proof.binding(head, path, epoch)?
            ])?;
        writer.commit()?;
        Ok(())
    }

    // Every leaf must prove the very same creation. Thus every interior
    // merge inherits, without consulting comparison graphs or rewrite data.
    fn ordinary_id(&self, head: &str, path: &str, epoch: i64) -> Result<Option<(Proof, bool)>> {
        // One cursor per commit only for a same-path proof. Never substitute
        // the (larger) closure limit for the identity graph limit.
        let bounded = self
            .db
            .prepare_cached("SELECT n BETWEEN 0 AND 65536 FROM object_bound WHERE singleton=1")?
            .query_row([], |row| row.get::<_, bool>(0))
            .optional()?;
        if bounded != Some(true) {
            return Ok(None);
        }
        let installed: bool = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema
             WHERE type='table' AND name='decision_file_v2')",
            )?
            .query_row([], |row| row.get(0))?;
        let mut lookup = if installed {
            Some(self.db.prepare_cached(
                "SELECT file_id,birth,bytes,binding FROM decision_file_v2
                 WHERE version=? AND path=? AND epoch=?",
            )?)
        } else {
            None
        };
        let mut walk = Walk::default();
        let mut active = HashSet::new();
        let mut done = HashSet::new();
        let mut stack = vec![(head.to_owned(), false)];
        let mut common = None;
        let mut bytes = 0usize;
        while let Some((id, finish)) = stack.pop() {
            if finish {
                active.remove(&id);
                done.insert(id);
                continue;
            }
            if done.contains(&id) {
                continue;
            }
            let cached = if let Some(q) = &mut lookup {
                q.query_row(params![id, path, epoch], |row| {
                    let proof = Proof {
                        file_id: row.get(0)?,
                        birth: row.get(1)?,
                        bytes: row.get::<_, u32>(2)? as usize,
                    };
                    Ok((proof, row.get::<_, String>(3)?))
                })
                .optional()?
            } else {
                None
            };
            let leaf = if let Some((proof, binding)) = cached {
                let birth = serde_json::to_vec(&(&proof.birth, path))?;
                if !(1..=MAX_METADATA).contains(&proof.bytes)
                    || digest("file-id-v1", &birth) != proof.file_id
                    || proof.binding(&id, path, epoch)? != binding
                {
                    return Ok(None);
                }
                if id == head {
                    return Ok(Some((proof, false)));
                }
                bytes = bytes.saturating_add(proof.bytes);
                if bytes > MAX_METADATA {
                    return Ok(None);
                }
                (proof.file_id, proof.birth)
            } else {
                if !active.insert(id.clone()) {
                    return Ok(None);
                }
                #[cfg(feature = "hub-trials")]
                self.prepare.count(|c| c.visited += 1);
                let c: Commit = walk.meta.read(self, COMMIT, &id)?;
                if c.origin != Origin::Ordinary {
                    return Ok(None);
                }
                let at = FileCursor {
                    id: id.clone(),
                    path: path.into(),
                };
                let (relation, via) = walk.inputs(self, &at)?;
                match (relation, via.len()) {
                    ("create", 0) => {
                        active.remove(&id);
                        let raw = serde_json::to_vec(&(&id, path))?;
                        (digest("file-id-v1", &raw), id.clone())
                    }
                    ("edit" | "unchanged", 1) | ("merge", 2) => {
                        stack.push((id, true));
                        stack.extend(via.into_iter().rev().map(|p| (p.id, false)));
                        continue;
                    }
                    _ => return Ok(None),
                }
            };
            done.insert(id);
            if common.as_ref().is_some_and(|prior| prior != &leaf) {
                return Ok(None);
            }
            common = Some(leaf);
        }
        // Metadata::read also limits unique preimages to 64 MiB. Sum whole
        // frontier proofs plus new reads; overlap can only force a full walk.
        bytes += walk
            .meta
            .objects
            .values()
            .map(|(_, b)| b.len())
            .sum::<usize>();
        if bytes > MAX_METADATA {
            return Ok(None);
        }
        Ok(common.map(|(file_id, birth)| {
            (
                Proof {
                    file_id,
                    birth,
                    bytes,
                },
                true,
            )
        }))
    }
}

#[cfg(test)]
mod tests;
