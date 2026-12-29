//! Local memoization over an append-only object store. Never imported/exported.
//! A destructive object mutation invalidates even ancestors of the affected ID.
use crate::{Id, Repo};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};

// P8 commit certificates did not attest to move provenance. Version only
// this kind: node/blob proofs remain valid, and an older binary reopening
// the same DB cannot issue a commit certificate accepted by a newer reader.
fn proof_kind(kind: &str) -> &str {
    if kind == crate::store::COMMIT {
        "commit:moves-v1"
    } else {
        kind
    }
}

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch("
        CREATE INDEX IF NOT EXISTS by_kind ON objects(kind);
        CREATE TABLE IF NOT EXISTS integrity_epoch (singleton INTEGER PRIMARY KEY CHECK(singleton=1), value INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS certified (id TEXT PRIMARY KEY, kind TEXT NOT NULL, epoch INTEGER NOT NULL, prefix TEXT) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS invalidate_update AFTER UPDATE ON objects BEGIN UPDATE integrity_epoch SET value=value+1; END;
        CREATE TRIGGER IF NOT EXISTS invalidate_delete AFTER DELETE ON objects BEGIN UPDATE integrity_epoch SET value=value+1; END;
    ")?;
    // Legacy certificates (including commit certificates) never proved that
    // all names could be restored. NULL can never match a new context, even
    // the empty prefix. Serialize upgrades with other concurrent openers.
    let has_prefix = || {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('certified') WHERE name='prefix')",
            [],
            |r| r.get::<_, bool>(0),
        )
    };
    if !has_prefix()? {
        db.execute_batch(
            "SAVEPOINT upgrade_paths; UPDATE integrity_epoch SET value=value WHERE 0;",
        )?;
        if !has_prefix()? {
            db.execute_batch("ALTER TABLE certified ADD COLUMN prefix TEXT;")?;
        }
        db.execute_batch("RELEASE upgrade_paths;")?;
    }
    // REPLACE may suppress the implicit DELETE trigger. Before insertion the
    // old object is still present, even if its own certificate was never
    // persisted. Check the object table, not the partial certificate set.
    // An explicit rowid can also replace an object with a different ID.
    // Upgrade the old ID-only guard and invalidate its certificates once.
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger'
            AND name='guard_replacement' AND instr(sql,'NEW.rowid')>0)",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        db.execute_batch(
            "SAVEPOINT install_guard;
            DROP TRIGGER IF EXISTS invalidate_replace;
            DROP TRIGGER IF EXISTS guard_replacement;
            CREATE TRIGGER guard_replacement BEFORE INSERT ON objects
              WHEN EXISTS(SELECT 1 FROM objects WHERE id=NEW.id)
                OR EXISTS(SELECT 1 FROM objects WHERE rowid=NEW.rowid)
              BEGIN UPDATE integrity_epoch SET value=value+1; END;
            UPDATE integrity_epoch SET value=value+1;
            RELEASE install_guard;",
        )?;
    }
    // A store-wide upper bound, never a count of the current closure. Count
    // once at migration under the same write lock as trigger installation.
    // Deletions do not reduce it: an overestimate only forces a full walk.
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='count_object_insert')",[],|r|r.get::<_,bool>(0))? {
        db.execute_batch("SAVEPOINT install_count;
            CREATE TABLE IF NOT EXISTS object_bound(singleton INTEGER PRIMARY KEY CHECK(singleton=1), n INTEGER NOT NULL CHECK(n>=0));
            INSERT OR REPLACE INTO object_bound SELECT 1,count(*) FROM objects;
            CREATE TRIGGER IF NOT EXISTS count_object_insert AFTER INSERT ON objects
                BEGIN UPDATE object_bound SET n=n+1; END;
            RELEASE install_count;")?;
    }
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM integrity_epoch)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        db.execute("INSERT OR IGNORE INTO integrity_epoch VALUES(1,0)", [])?;
    }
    Ok(())
}

impl Repo {
    pub(crate) fn within_closure_bound(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT n<=? FROM object_bound WHERE singleton=1",
            [self.closure_limit as i64],
            |r| r.get(0),
        )?)
    }
    pub(crate) fn epoch(&self) -> Result<i64> {
        // Reuse the statement, never the epoch value: both the prepared
        // snapshot and the writer must read their own database view.
        Ok(self
            .db
            .prepare_cached("SELECT value FROM integrity_epoch WHERE singleton=1")?
            .query_row([], |r| r.get(0))?)
    }
    pub(crate) fn check_epoch(&self, epoch: i64) -> Result<()> {
        ensure!(
            epoch == self.epoch()?,
            "object store changed during validation; retry"
        );
        Ok(())
    }
    pub(crate) fn certified(&self, epoch: i64, id: &str, kind: &str, prefix: &str) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM certified WHERE id=?1 AND epoch=?2 AND prefix=?4
            AND (kind=?3 OR (?3='index' AND kind='node')))",
            )?
            .query_row(params![id, epoch, proof_kind(kind), prefix], |r| r.get(0))?)
    }
    // Only after the complete walk succeeded. Chunks bound the lock duration
    // on first publication. A partial cache is safe; it is not a receipt.
    pub(crate) fn certify<'a>(
        &self,
        epoch: i64,
        objects: impl Iterator<Item = (&'a Id, &'a str, &'a str)>,
    ) -> Result<()> {
        let mut rows = objects.peekable();
        while rows.peek().is_some() {
            let tx = self.write()?;
            self.check_epoch(epoch)?;
            {
                // Keep at most one context per ID. An alias at another
                // prefix must be visited, never inferred from this entry.
                let mut q=self.db.prepare_cached("INSERT INTO certified(id,kind,epoch,prefix) VALUES(?,?,?,?)
                    ON CONFLICT(id) DO UPDATE SET kind=excluded.kind,epoch=excluded.epoch,prefix=excluded.prefix
                    WHERE certified.epoch!=excluded.epoch OR certified.kind IN ('index','commit') OR certified.prefix IS NULL")?;
                for (id, kind, prefix) in rows.by_ref().take(4096) {
                    q.execute(params![id, proof_kind(kind), epoch, prefix])?;
                }
            }
            tx.commit()?;
        }
        self.check_epoch(epoch)
    }
}
