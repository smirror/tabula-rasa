//! Conservative reclamation. A local ref walk cannot distinguish a forgotten
//! version from an unpublished one, nor a stray blob from a receive checkpoint.
//! Discard only re-derivable closure certificates. Never delete objects.
use crate::{Id, Repo, store::digest};
use anyhow::{Context, Result, ensure};
use rusqlite::types::ValueRef;
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct GcPlan {
    pub token: Id,
    pub certificates: i64,
    pub certificate_payload: i64,
    pub objects_kept: i64,
    pub object_bytes_kept: i64,
    pub free_pages: i64,
    pub page_size: i64,
}

// Bind a plan to the exact typed contents, including pending requests and
// mutable refs, not just a count/epoch. No DB-wide materialization in memory.
fn field(h: &mut Sha256, bytes: &[u8]) {
    h.update((bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

impl Repo {
    fn gc_state(&self, include_cache: bool) -> Result<Id> {
        let mut hash = Sha256::new();
        field(&mut hash, b"gc-certificates-v1");
        let mut schema = self.db.prepare("SELECT name,sql FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
        let mut tables = schema.query([])?;
        while let Some(row) = tables.next()? {
            let name: String = row.get(0)?;
            if name == "certified" && !include_cache {
                continue;
            }
            let sql: String = row.get(1)?;
            ensure!(
                name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !sql.to_uppercase().contains("VIRTUAL TABLE"),
                "unsupported table"
            );
            field(&mut hash, name.as_bytes());
            field(&mut hash, sql.as_bytes());
            // SQLite's rowid order (or primary key for WITHOUT ROWID tables)
            // remains stable inside the IMMEDIATE transaction.
            let mut stmt = self
                .db
                .prepare(&format!("SELECT * FROM \"{name}\" NOT INDEXED"))?;
            let width = stmt.column_count();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                hash.update([1]);
                for i in 0..width {
                    let value = row.get_ref(i)?;
                    match value {
                        ValueRef::Null => hash.update([0]),
                        ValueRef::Integer(n) => {
                            hash.update([1]);
                            hash.update(n.to_le_bytes());
                        }
                        ValueRef::Real(n) => {
                            hash.update([2]);
                            hash.update(n.to_le_bytes());
                        }
                        ValueRef::Text(s) => {
                            hash.update([3]);
                            field(&mut hash, s);
                        }
                        ValueRef::Blob(b) => {
                            hash.update([4]);
                            field(&mut hash, b);
                        }
                    }
                }
                if name == "objects" {
                    let id: &str = row.get_ref("id")?.as_str()?;
                    let kind = row.get_ref("kind")?.as_str()?;
                    ensure!(
                        digest(kind, row.get_ref("data")?.as_blob()?) == id,
                        "damaged object: {id}"
                    );
                }
            }
            hash.update([0]);
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    fn gc_snapshot(&self) -> Result<GcPlan> {
        let integrity: String = self.db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(integrity == "ok", "database check failed: {integrity}");
        let missing: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM refs r WHERE NOT EXISTS(
                SELECT 1 FROM objects o WHERE o.id=r.head AND o.kind='commit'))
             OR EXISTS(SELECT 1 FROM certified c WHERE NOT EXISTS(
                SELECT 1 FROM objects o WHERE o.id=c.id))",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            !missing,
            "missing ref target or certified object; repair before gc"
        );
        let (certificates, certificate_payload) = self.db.query_row(
            "SELECT count(*),coalesce(sum(length(id)+length(kind)+coalesce(length(prefix),0)),0)
             FROM certified",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (objects_kept, object_bytes_kept) = self.db.query_row(
            "SELECT count(*),coalesce(sum(length(data)),0) FROM objects",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(GcPlan {
            token: self.gc_state(true)?,
            certificates,
            certificate_payload,
            objects_kept,
            object_bytes_kept,
            free_pages: self
                .db
                .query_row("PRAGMA freelist_count", [], |r| r.get(0))?,
            page_size: self.db.query_row("PRAGMA page_size", [], |r| r.get(0))?,
        })
    }

    /// Dry run. The token authorizes no future changes to the selection.
    pub fn gc_plan(&self) -> Result<GcPlan> {
        let tx = self.db.unchecked_transaction()?;
        let plan = self.gc_snapshot()?;
        tx.commit()?;
        Ok(plan)
    }

    /// Recheck under writer lock. VACUUM has its own atomic SQLite transaction;
    /// if interrupted after eviction, a new dry run + apply can finish compaction.
    pub fn gc_apply(&self, token: &str) -> Result<GcPlan> {
        let tx = self.write()?;
        let plan = self.gc_snapshot()?;
        ensure!(plan.token == token, "stale gc plan; run gc again");
        let keep = self.gc_state(false)?;
        let n = self.db.execute("DELETE FROM certified", [])?;
        ensure!(
            n as i64 == plan.certificates && self.gc_state(false)? == keep,
            "gc changed protected data"
        );
        #[cfg(test)]
        stop("before");
        tx.commit()?;
        #[cfg(test)]
        stop("after");
        self.db
            .execute_batch("VACUUM main")
            .context("cache evicted; replan gc to retry compaction")?;
        let busy: i64 = self
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .context("compacted; checkpoint not confirmed")?;
        ensure!(
            busy == 0,
            "compacted; checkpoint busy, retry after readers finish"
        );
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
