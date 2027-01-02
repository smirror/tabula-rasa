//! Reclamation is deliberately independent of `gc` (cache maintenance).
//! No ordinary object, certificate or authoritative operation is deleted.
use super::{
    Root,
    backup::RESTORED,
    frame,
    ledger::{Ledger, now},
};
use crate::{
    Id, Repo,
    store::{digest, valid_id},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::BufReader,
    os::unix::fs::MetadataExt,
    path::Path,
};

const LIMIT: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CandidateObject {
    pub id: Id,
    pub kind: String,
    pub bytes: u64,
    pub protected_through: u64,
}

#[derive(Debug, Serialize)]
pub struct ReclaimPlan {
    pub token: String,
    pub actor: Id,
    pub generation: u64,
    pub backup: Id,
    pub checked_at: u64,
    pub objects_before: usize,
    pub bytes_before: u64,
    pub candidates: Vec<CandidateObject>,
    pub bytes: u64,
    pub reason: &'static str,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collection {
    pub token: String,
    pub backup: Id,
    pub generation: u64,
    pub applied_at: u64,
    pub replay: bool,
    pub removed: Vec<CandidateObject>,
    pub objects_before: usize,
    pub bytes_before: u64,
    pub objects_after: usize,
    pub bytes_after: u64,
    pub bytes: u64,
}

impl Ledger {
    pub(super) fn check_receipts(&self) -> Result<()> {
        let mut seen = BTreeSet::new();
        let mut generations = BTreeSet::new();
        for (key, r) in &self.receipts {
            ensure!(
                *key == r.token
                    && !r.replay
                    && valid_id(&r.backup)
                    && r.applied_at <= self.watermark
                    && r.generation <= self.generation
                    && generations.insert(r.generation),
                "invalid collection receipt"
            );
            ensure!(
                !r.removed.is_empty()
                    && r.removed.len() <= LIMIT
                    && r.objects_before.checked_sub(r.removed.len()) == Some(r.objects_after)
                    && r.bytes_before.checked_sub(r.bytes) == Some(r.bytes_after),
                "invalid collection totals"
            );
            let mut total = 0u64;
            for obj in &r.removed {
                ensure!(
                    valid_id(&obj.id) && obj.protected_through < r.applied_at,
                    "invalid collected dependency"
                );
                seen.insert(&obj.id);
                total = total
                    .checked_add(obj.bytes)
                    .context("collection size overflow")?;
            }
            ensure!(total == r.bytes, "invalid collection size");
        }
        let claimed: BTreeSet<_> = self.pins.values().flat_map(|p| &p.collected).collect();
        ensure!(seen == claimed, "missing collection receipt");
        Ok(())
    }
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let stat = path.symlink_metadata()?;
    ensure!(stat.is_dir(), "expected a repository directory");
    Ok((stat.dev(), stat.ino()))
}

impl Repo {
    fn check_retained_roots(&self) -> Result<()> {
        let evidence = self.retention_evidence_locked()?;
        ensure!(
            evidence.staged_edits.is_empty()
                && evidence
                    .transfers
                    .iter()
                    .all(|t| t.complete && !t.invalid_endpoints),
            "unresolved transfer; finish before reclamation"
        );
        let mut heads = BTreeSet::new();
        for transfer in evidence.transfers {
            if let Some((base, head)) = transfer.series {
                heads.extend([base, head]);
            }
        }
        for reason in evidence.roots {
            match reason {
                Root::Task { tip, .. }
                | Root::Replay { result: tip, .. }
                | Root::RemotePin { tip, .. } => {
                    heads.insert(tip.head);
                }
                Root::Submission {
                    source, adopted, ..
                } => {
                    heads.insert(source);
                    if let Some(t) = adopted {
                        heads.insert(t.head);
                    }
                }
                Root::Resolution { managed, decision } => {
                    self.get(
                        if managed {
                            "hub-decision-v1"
                        } else {
                            "decision"
                        },
                        &decision,
                    )?;
                }
            }
        }
        ensure!(heads.len() <= LIMIT, "too many live roots");
        for head in heads {
            self.audit_full(&head)?;
        }
        Ok(())
    }

    pub(super) fn plan_locked(
        &self,
        archive: &Path,
        expected: &str,
        restored: &Repo,
        at: u64,
    ) -> Result<(ReclaimPlan, File)> {
        self.terminal()?;
        restored.terminal()?;
        let source = self.db.storage_path();
        let proof = restored.db.storage_path();
        let source_id = identity(source)?;
        let proof_id = identity(proof)?;
        ensure!(
            source_id != proof_id && !source.starts_with(proof) && !proof.starts_with(source),
            "independent restoration required"
        );
        let archive_path = archive.canonicalize()?;
        ensure!(
            !archive_path.starts_with(source) && !archive_path.starts_with(proof),
            "backup inside database"
        );
        let meta = archive.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o377 == 0,
            "expected a private read-only backup"
        );
        let file = File::open(archive)?;
        file.try_lock_shared()?;
        let opened = file.metadata()?;
        ensure!(
            (meta.dev(), meta.ino()) == (opened.dev(), opened.ino()),
            "backup replaced"
        );
        frame::read(BufReader::new(&file), expected)?;
        let revision = self.db.physical_generation()?;
        let restored_revision = restored.db.physical_generation()?;
        let witness = proof.join(RESTORED);
        ensure!(
            witness.symlink_metadata()?.is_file()
                && fs::read(&witness)? == format!("{expected}:{restored_revision}").as_bytes(),
            "missing or stale restore receipt"
        );
        ensure!(
            self.compare_locked(expected)? == restored.compare_locked(expected)?,
            "different restoration"
        );
        self.check_retained_roots()?;
        let ledger = self.checked_ledger()?;
        ensure!(
            ledger.watermark <= at && at <= now()?,
            "uncertain reclamation time"
        );
        let holds = self.describe_holds(ledger)?;
        let mut plan = ReclaimPlan {
            token: String::new(),
            actor: self.actor.clone(),
            generation: holds.generation,
            backup: expected.into(),
            checked_at: at,
            objects_before: holds.deadlines.len(),
            bytes_before: 0,
            candidates: vec![],
            bytes: 0,
            reason: "offline_only_released_all_deadlines_passed_restore_verified",
        };
        for (id, end) in holds.deadlines {
            let (kind, bytes) = self
                .db
                .offline_object(&id)?
                .context("missing offline dependency")?;
            let len = bytes.len() as u64;
            plan.bytes_before += len;
            if let Some(protected_through) = end
                && at > protected_through
            {
                ensure!(
                    plan.candidates.len() < LIMIT,
                    "too many candidates for one atomic batch"
                );
                ensure!(
                    !self.db.contains("objects", &[&id])?
                        && !self.db.contains("offline_promoted", &[&id])?,
                    "ordinary dependency cannot be collected"
                );
                plan.bytes += len;
                plan.candidates.push(CandidateObject {
                    id,
                    kind,
                    bytes: len,
                    protected_through,
                });
            }
        }
        let binding = (
            source_id,
            revision,
            proof_id,
            restored_revision,
            meta.dev(),
            meta.ino(),
            &plan,
        );
        let tag = digest("offline-gc-plan-v1", &serde_json::to_vec(&binding)?);
        plan.token = format!("{at}:{tag}");
        Ok((plan, file))
    }

    /// Plan one bounded batch. A checkpoint or a mere digest comparison is
    /// not evidence that an independent archive was successfully restored.
    pub fn reclaim_plan(
        &self,
        archive: &Path,
        expected: &str,
        proof: &Path,
    ) -> Result<ReclaimPlan> {
        self.terminal()?;
        ensure!(
            identity(proof)? != identity(self.db.storage_path())?,
            "cannot verify against self"
        );
        let restored = Self::open(proof)?;
        let _source = self.db.transaction()?;
        let _proof = restored.db.transaction()?;
        Ok(self.plan_locked(archive, expected, &restored, now()?)?.0)
    }

    /// Recheck all evidence while holding both gates. A replay returns only
    /// the original receipt; it never consumes an existing plan a second time.
    pub fn reclaim_apply(
        &self,
        archive: &Path,
        expected: &str,
        proof: &Path,
        token: &str,
    ) -> Result<Collection> {
        let tx = self.write()?;
        self.terminal()?;
        let mut ledger = self.checked_ledger()?;
        if let Some(done) = ledger.receipts.get(token) {
            ensure!(done.backup == expected, "wrong replay backup");
            return Ok(Collection {
                replay: true,
                ..done.clone()
            });
        }
        let (seconds, _) = token.split_once(':').context("invalid plan token")?;
        let at = seconds.parse::<u64>()?;
        ensure!(
            identity(proof)? != identity(self.db.storage_path())?,
            "cannot verify against self"
        );
        let restored = Self::open(proof)?;
        let _proof = restored.db.transaction()?;
        let (plan, backup) = self.plan_locked(archive, expected, &restored, at)?;
        ensure!(
            token == plan.token && !plan.candidates.is_empty(),
            "empty or stale reclaim plan"
        );
        let applied_at = now()?;
        ensure!(applied_at >= at, "clock moved backwards");
        for obj in &plan.candidates {
            ensure!(
                tx.delete("offline_objects", &[&obj.id])?,
                "offline dependency disappeared"
            );
            for pin in ledger
                .pins
                .values_mut()
                .filter(|p| p.objects.contains(&obj.id))
            {
                pin.collected.insert(obj.id.clone());
            }
        }
        let receipt = Collection {
            token: token.into(),
            backup: expected.into(),
            generation: plan
                .generation
                .checked_add(1)
                .context("generation exhausted")?,
            applied_at,
            replay: false,
            objects_before: plan.objects_before,
            bytes_before: plan.bytes_before,
            objects_after: plan.objects_before - plan.candidates.len(),
            bytes_after: plan.bytes_before - plan.bytes,
            removed: plan.candidates,
            bytes: plan.bytes,
        };
        ledger.receipts.insert(token.into(), receipt.clone());
        self.advance_ledger(&mut ledger, applied_at)?;
        tx.put(
            "meta",
            &["epoch"],
            &self
                .epoch()?
                .checked_add(1)
                .context("object epoch exhausted")?,
        )?;
        self.checked_ledger()?;
        // Keep the shared advisory lock until the WAL commit is acknowledged.
        // Recheck the path as well as the open descriptor against replacement.
        let held = backup.metadata()?;
        let current = archive.symlink_metadata()?;
        ensure!(
            current.is_file()
                && current.nlink() == 1
                && current.mode() & 0o377 == 0
                && (held.dev(), held.ino()) == (current.dev(), current.ino()),
            "backup changed before commit"
        );
        ensure!(
            identity(proof)? == identity(restored.db.storage_path())?,
            "proof changed before commit"
        );
        restored.db.physical_generation()?;
        self.db.physical_generation()?;
        #[cfg(test)]
        stop("before");
        tx.commit()?;
        #[cfg(test)]
        stop("after");
        Ok(receipt)
    }
}

#[cfg(test)]
pub(super) fn stop(stage: &str) {
    if std::env::var("TABULA_P26_TEST_STOP").as_deref() == Ok(stage) {
        std::process::exit(86)
    }
}
