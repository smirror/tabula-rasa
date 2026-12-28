//! Local memoization over an append-only object store. Never imported/exported.
//! A destructive object mutation invalidates even ancestors of the affected ID.
use crate::{Id, Repo};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch("
        CREATE INDEX IF NOT EXISTS by_kind ON objects(kind);
        CREATE TABLE IF NOT EXISTS integrity_epoch (singleton INTEGER PRIMARY KEY CHECK(singleton=1), value INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS certified (id TEXT PRIMARY KEY, kind TEXT NOT NULL, epoch INTEGER NOT NULL) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS invalidate_update AFTER UPDATE ON objects BEGIN UPDATE integrity_epoch SET value=value+1; END;
        CREATE TRIGGER IF NOT EXISTS invalidate_delete AFTER DELETE ON objects BEGIN UPDATE integrity_epoch SET value=value+1; END;
        CREATE TRIGGER IF NOT EXISTS invalidate_replace AFTER INSERT ON objects WHEN EXISTS(SELECT 1 FROM certified WHERE id=NEW.id) BEGIN UPDATE integrity_epoch SET value=value+1; END;
    ")?;
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM integrity_epoch)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        db.execute("INSERT OR IGNORE INTO integrity_epoch VALUES(1,0)", [])?;
    }
    Ok(())
}

impl Repo {
    pub(crate) fn epoch(&self) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT value FROM integrity_epoch WHERE singleton=1",
            [],
            |r| r.get(0),
        )?)
    }
    pub(crate) fn check_epoch(&self, epoch: i64) -> Result<()> {
        ensure!(
            epoch == self.epoch()?,
            "object store changed during validation; retry"
        );
        Ok(())
    }
    pub(crate) fn certified(&self, epoch: i64, id: &str, kind: &str) -> Result<bool> {
        Ok(self.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM certified WHERE id=?1 AND epoch=?2 AND (kind=?3 OR (?3='index' AND kind='node')))")?.query_row(params![id,epoch,kind],|r|r.get(0))?)
    }
    // Only after the complete walk succeeded. Chunks bound the lock duration
    // on first publication. A partial cache is safe; it is not a receipt.
    pub(crate) fn certify<'a>(
        &self,
        epoch: i64,
        objects: impl Iterator<Item = (&'a Id, &'a str)>,
    ) -> Result<()> {
        let mut rows = objects.peekable();
        while rows.peek().is_some() {
            let tx = self.write()?;
            self.check_epoch(epoch)?;
            {
                let mut q=self.db.prepare_cached("INSERT INTO certified VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET kind=excluded.kind,epoch=excluded.epoch WHERE certified.epoch!=excluded.epoch OR certified.kind='index'")?;
                for (id, kind) in rows.by_ref().take(4096) {
                    q.execute(params![id, kind, epoch])?;
                }
            }
            tx.commit()?;
        }
        self.check_epoch(epoch)
    }
}
