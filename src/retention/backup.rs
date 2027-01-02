//! A logical backup carries the authoritative key/value bytes, not a RocksDB
//! directory, locks, a TLS identity, workspace files or derived indexes.
use super::{Root, frame, index};
use crate::{
    Id, Repo,
    kv::{self, Db},
    store::COMMIT,
    workspace::fresh_destination,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufReader, BufWriter, Write},
    path::Path,
};

type Row = (Vec<u8>, Vec<u8>);
pub(super) const RESTORED: &str = "TABULA-RESTORED";

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BackupReport {
    pub digest: Id,
    pub actor: Id,
    pub rows: usize,
    pub objects: u64,
    pub pending: usize,
    pub rewrites: usize,
    pub epoch: i64,
    pub delivery: bool,
    pub offline: bool,
}

fn read(archive: &Path, expected: &str) -> Result<Vec<Row>> {
    ensure!(
        archive.symlink_metadata()?.is_file(),
        "expected regular backup file"
    );
    let file = File::open(archive)?;
    ensure!(file.metadata()?.is_file(), "backup is not a file");
    frame::read(BufReader::new(file), expected)
}

fn reopen(db: Db) -> Result<Repo> {
    let actor = db.required::<String>("meta", &["actor"])?;
    ensure!(
        actor.len() == 32 && actor.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid backup actor"
    );
    Ok(Repo::load(db, actor))
}

impl Repo {
    fn check_backup_locked(&self, rows: usize, digest: Id) -> Result<BackupReport> {
        let offline = self.db.required::<u64>("meta", &["format"])? == kv::OFFLINE_VERSION;
        self.db.check_format(offline)?;
        if offline {
            self.checked_ledger()?;
        }
        ensure!(
            self.db.required::<String>("meta", &["actor"])? == self.actor,
            "changed actor"
        );
        // Sparse identity traces consult this primary evidence ahead of local
        // events. A valid JSON string alone is not a verified rewrite intent.
        for (key, raw) in self.db.scan::<String>("identity_intents", &[])? {
            ensure!(
                key.len() == 1 && crate::store::digest("rewrite", raw.as_bytes()) == key[0],
                "invalid rewrite intent"
            );
            let (task, tip, _): (String, crate::Tip, crate::Edit) = serde_json::from_str(&raw)?;
            crate::check_path(&task)?;
            ensure!(
                tip.generation >= 0 && crate::store::valid_id(&tip.head),
                "invalid intent tip"
            );
        }
        let epoch = self.epoch()?;
        let bound = self.db.required::<i64>("meta", &["bound"])?;
        let objects = self.inspect_objects_locked()?.values().sum::<u64>();
        ensure!(
            epoch >= 0
                && bound >= 0
                && objects <= bound as u64
                && (!offline || objects == bound as u64),
            "invalid backup counters"
        );
        let expected = self.rewrite_ids()?;
        let actual = self.db.scan::<bool>("rewrites", &[])?;
        ensure!(
            actual.len() == expected.len()
                && actual
                    .iter()
                    .all(|(k, v)| *v && k.len() == 1 && expected.contains(&k[0])),
            "inconsistent rewrite index"
        );
        let evidence = self.retention_evidence_locked()?;
        let mut pending = 0;
        for root in evidence.roots {
            match root {
                Root::Task { tip, .. } | Root::Replay { result: tip, .. } => {
                    self.get(COMMIT, &tip.head)?;
                }
                Root::Submission { pending: true, .. } => pending += 1,
                _ => (),
            }
        }
        self.tip("main")?;
        self.tip("work")?;
        Ok(BackupReport {
            digest,
            actor: self.actor.clone(),
            rows,
            objects,
            pending,
            rewrites: expected.len(),
            epoch,
            delivery: self.tracks_delivery()?,
            offline,
        })
    }

    fn rewrite_ids(&self) -> Result<BTreeSet<Id>> {
        // object_ids(Some("rewrite")) consults the very index we are rebuilding.
        let mut ids = BTreeSet::new();
        for id in self.db.object_ids(None)? {
            if self.db.object(&id)?.context("missing object")?.0 == "rewrite" {
                ids.insert(id);
            }
        }
        Ok(ids)
    }

    fn rebuild(&self) -> Result<()> {
        let tx = self.write()?;
        for id in self.rewrite_ids()? {
            tx.insert("rewrites", &[&id], &true)?;
        }
        for ([target, request], seq) in index::pending(self)? {
            tx.insert("pending_submissions", &[&target, &request], &seq)?;
        }
        tx.commit()
    }

    /// Publish only to a new file. Keep the returned digest separately.
    pub fn backup(&self, destination: &Path) -> Result<BackupReport> {
        ensure!(
            self.hub_guard.get().is_none(),
            "local repository handle required"
        );
        let dest = fresh_destination(destination)?;
        let parent = dest.parent().context("missing backup parent")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let report = {
            let _tx = self.db.transaction()?;
            let rows = self.db.logical_rows()?;
            let mut out = BufWriter::new(file.as_file_mut());
            let digest = frame::write(&mut out, &rows)?;
            out.flush()?;
            self.check_backup_locked(rows.len(), digest)?
        };
        let mut permissions = file.as_file().metadata()?.permissions();
        permissions.set_readonly(true);
        file.as_file().set_permissions(permissions)?;
        file.as_file().sync_all()?;
        read(file.path(), &report.digest)?;
        file.persist_noclobber(&dest)?;
        File::open(parent)?
            .sync_all()
            .context("backup published; check destination")?;
        Ok(report)
    }

    pub(super) fn compare_locked(&self, expected: &str) -> Result<BackupReport> {
        let rows = self.db.logical_rows()?;
        let digest = frame::write(io::sink(), &rows)?;
        ensure!(digest == expected, "backup and repository differ");
        self.check_backup_locked(rows.len(), digest)
    }

    /// Compare this DB (original or restored) to an independently identified
    /// backup. Not a substitute for an actual fresh restore.
    pub fn verify_backup(&self, archive: &Path, expected: &str) -> Result<BackupReport> {
        ensure!(
            self.hub_guard.get().is_none(),
            "local repository handle required"
        );
        let _tx = self.db.transaction()?;
        read(archive, expected)?;
        self.compare_locked(expected)
    }

    /// Recover into a new DB; never change a live pointer or contact a peer.
    pub fn restore_backup(
        archive: &Path,
        expected: &str,
        destination: &Path,
    ) -> Result<BackupReport> {
        let dest = fresh_destination(destination)?;
        let rows = read(archive, expected)?;
        Self::publish_recovery(rows, expected, &dest, true)
    }

    /// Explicit rollback, not an in-place downgrade. Require a full, matching
    /// independent recovery before projecting ordinary state into a new v3
    /// terminal. Offline data remains in the original, archive and proof.
    pub fn export_ordinary(
        &self,
        archive: &Path,
        expected: &str,
        proof: &Path,
        destination: &Path,
    ) -> Result<BackupReport> {
        let dest = fresh_destination(destination)?;
        self.terminal()?;
        let restored = Self::open(proof)?;
        ensure!(
            self.db.storage_path() != restored.db.storage_path(),
            "cannot verify against self"
        );
        let _tx = self.db.transaction()?;
        let _proof = restored.db.transaction()?;
        let (_, _locked_backup) =
            self.plan_locked(archive, expected, &restored, super::ledger::now()?)?;
        let rows = self.db.ordinary_projection()?;
        let digest = frame::write(io::sink(), &rows)?;
        Self::publish_recovery(rows, &digest, &dest, false)
    }

    fn publish_recovery(
        rows: Vec<Row>,
        expected: &str,
        dest: &Path,
        witness_required: bool,
    ) -> Result<BackupReport> {
        let mut report = None;
        let offline = Db::dump_offline(&rows)?;
        kv::publish_store(dest, offline, |stage| {
            {
                let db = Db::create(stage)?;
                let tx = db.transaction()?;
                db.stage_logical(rows)?;
                tx.commit()?;
                reopen(db)?.rebuild()?;
            }
            // Force WAL recovery and independent re-read before publication.
            let repo = reopen(Db::open_stage(stage, offline)?)?;
            let _tx = repo.db.transaction()?;
            report = Some(repo.compare_locked(expected)?);
            if witness_required {
                let mut witness = File::create_new(stage.join(RESTORED))?;
                write!(witness, "{expected}:{}", repo.db.physical_generation()?)?;
                witness.sync_all()?;
            }
            #[cfg(test)]
            super::reclaim::stop("restore");
            Ok(())
        })?;
        report.context("no restore evidence")
    }
}
