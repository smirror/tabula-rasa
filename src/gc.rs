//! Conservative reclamation. A local ref walk cannot distinguish a forgotten
//! version from an unpublished one, nor a stray blob from a receive checkpoint.
//! Discard only re-derivable closure certificates. Never delete objects.
use crate::{
    Id, Repo, Tip,
    store::{COMMIT, digest},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct GcPlan {
    pub token: Id,
    pub certificates: i64,
    pub certificate_payload: i64,
    pub objects_kept: i64,
    pub object_bytes_kept: i64,
}

type Certificate = (String, i64, Option<String>);

impl Repo {
    fn gc_snapshot(&self) -> Result<(GcPlan, Vec<Id>)> {
        let mut ids = self.db.object_ids(None)?;
        ids.sort_unstable();
        let mut object_bytes_kept = 0;
        for id in &ids {
            let (kind, bytes) = self.db.object(id)?.context("missing object")?;
            ensure!(digest(&kind, &bytes) == *id, "damaged object: {id}");
            object_bytes_kept += bytes.len() as i64;
        }
        for (_, tip) in self.db.scan::<Tip>("refs", &[])? {
            ensure!(
                self.db
                    .object(&tip.head)?
                    .is_some_and(|(kind, _)| kind == COMMIT),
                "missing ref target; repair before gc"
            );
        }
        let certs = self.db.scan::<Certificate>("certified", &[])?;
        let mut certificate_payload = 0;
        let mut selected = Vec::with_capacity(certs.len());
        for (mut key, (kind, _, prefix)) in certs {
            ensure!(key.len() == 1, "invalid certificate key");
            let id = key.pop().unwrap();
            ensure!(
                ids.binary_search(&id).is_ok(),
                "missing certified object; repair before gc"
            );
            certificate_payload +=
                (id.len() + kind.len() + prefix.as_ref().map_or(0, String::len)) as i64;
            selected.push(id);
        }
        Ok((
            GcPlan {
                // Bind to every logical key/value, including pending requests.
                token: self.db.state_digest()?,
                certificates: selected.len() as i64,
                certificate_payload,
                objects_kept: ids.len() as i64,
                object_bytes_kept,
            },
            selected,
        ))
    }

    /// Dry run. The token authorizes no future changes to the selection.
    pub fn gc_plan(&self) -> Result<GcPlan> {
        let tx = self.db.unchecked_transaction()?;
        let (plan, _) = self.gc_snapshot()?;
        tx.commit()?;
        Ok(plan)
    }

    /// Recheck under the writer lock. Only certificate keys enter the batch;
    /// RocksDB reclaims physical space during background compaction.
    pub fn gc_apply(&self, token: &str) -> Result<GcPlan> {
        let tx = self.write()?;
        let (plan, selected) = self.gc_snapshot()?;
        ensure!(plan.token == token, "stale gc plan; run gc again");
        for id in selected {
            ensure!(
                self.db.delete("certified", &[&id])?,
                "certificate disappeared"
            );
        }
        #[cfg(test)]
        stop("before");
        tx.commit()?;
        #[cfg(test)]
        stop("after");
        Ok(plan)
    }
}

#[cfg(test)]
fn stop(stage: &str) {
    if std::env::var("TABULA_TEST_GC_STOP").as_deref() == Ok(stage) {
        std::process::exit(72)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    #[test]
    fn gc_rejects_changed_receipts_and_damaged_objects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let r = Repo::init(dir.path().join("repo"))?;
        let head = r.tip("work")?.head;
        r.require_complete(&head)?;
        let keys = &["sender", "request"];
        r.db.put("deliveries", keys, &("manifest", false))?;
        let plan = r.gc_plan()?;
        assert!(plan.certificates > 0);
        r.db.put("deliveries", keys, &("manifest", true))?;
        assert!(r.gc_apply(&plan.token).is_err());
        let fresh = r.gc_plan()?;
        assert_eq!(fresh.certificates, plan.certificates);
        r.db.replace_object(&head, COMMIT, b"corrupt")?;
        assert!(r.gc_plan().is_err());
        assert!(r.gc_apply(&fresh.token).is_err());
        assert!(r.db.remove_object(&head)?);
        assert!(r.gc_plan().is_err());
        assert_eq!(
            r.db.scan::<Certificate>("certified", &[])?.len() as i64,
            plan.certificates
        );
        Ok(())
    }

    #[test]
    fn gc_crash_boundaries() -> Result<()> {
        if let Some(db) = std::env::var_os("TABULA_TEST_GC_DB") {
            let r = Repo::open(db)?;
            r.gc_apply(&r.gc_plan()?.token)?;
            panic!("did not stop");
        }
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("repo");
        let r = Repo::init(&db)?;
        let head = r.tip("work")?.head;
        r.require_complete(&head)?;
        let plan = r.gc_plan()?;
        assert!(plan.certificates > 0);
        drop(r);
        for stage in ["before", "after"] {
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "gc::tests::gc_crash_boundaries"])
                .env("TABULA_TEST_GC_DB", &db)
                .env("TABULA_TEST_GC_STOP", stage)
                .status()?;
            assert_eq!(status.code(), Some(72));
            let r = Repo::open(&db)?;
            r.audit_full(&head)?;
            let new = r.gc_plan()?;
            if stage == "before" {
                assert_eq!(new, plan);
            } else {
                assert_eq!(new.certificates, 0);
                r.gc_apply(&new.token)?;
                r.audit_full(&head)?;
            }
        }
        Ok(())
    }
}
