use crate::{
    group::Group,
    native::Native,
    record::{Record, Rows},
    store::{self, Store},
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

pub const MODES: &[&str] = &[
    "sqlite",
    "sqlite-full",
    "fjall",
    "fjall-group",
    "redb",
    "log",
    "log-group",
    "p20",
    "rocksdb",
    "lmdb",
];

pub enum Backend {
    Store(Store),
    Group(Group),
    Native(Native),
    #[cfg(p20_archive)]
    P20(crate::p20::P20),
}

// Grouping changes the commit path, not the on-disk format. Even a single
// selection writer uses the shared redb layout, unlike P9's numbered files.
fn store_mode(mode: &str) -> Result<&str> {
    match mode {
        "sqlite" | "sqlite-full" | "fjall" | "log" => Ok(mode),
        "redb" => Ok("redb-shared"),
        "fjall-group" => Ok("fjall"),
        "log-group" => Ok("log"),
        #[cfg(not(p20_archive))]
        "p20" => bail!("p20 requires the P20 archive"),
        _ => bail!("unknown storage mode: {mode}"),
    }
}

pub fn workers(
    dir: &Path,
    mode: &str,
    w: usize,
    limit: usize,
    wait_us: u64,
) -> Result<Vec<Backend>> {
    ensure!(w > 0, "no writers");
    let path = dir.join("shared");
    match mode {
        "log-group" | "fjall-group" => {
            let group = Group::open(&path, mode, limit, Duration::from_micros(wait_us))?;
            Ok((0..w).map(|_| Backend::Group(group.clone())).collect())
        }
        "rocksdb" | "lmdb" => {
            let native = Native::open(&path, mode)?;
            Ok((0..w).map(|_| Backend::Native(native.clone())).collect())
        }
        #[cfg(p20_archive)]
        "p20" => (0..w)
            .map(|_| Ok(Backend::P20(crate::p20::P20::open(&path)?)))
            .collect(),
        _ => {
            let stores = store::workers(dir, store_mode(mode)?, w)?;
            // As in Group, persist recovered receipts before acknowledging retries.
            if let Store::Fjall(db, ..) = &stores[0] {
                db.persist(fjall::PersistMode::SyncAll)?;
            }
            Ok(stores.into_iter().map(Backend::Store).collect())
        }
    }
}

impl Backend {
    pub fn write(&mut self, r: &Arc<Record>) -> Result<bool> {
        match self {
            Self::Store(store) => store.write(r),
            Self::Group(group) => group.write(Arc::clone(r)),
            Self::Native(native) => native.write(r),
            #[cfg(p20_archive)]
            Self::P20(db) => db.write(r),
        }
    }

    pub fn stats(&self) -> Value {
        match self {
            Self::Store(Store::Sqlite(db)) => {
                sqlite_stats(db).unwrap_or_else(|e| json!({"error": e.to_string()}))
            }
            Self::Store(Store::Fjall(db, space, _)) => {
                let db = db.inner();
                let space = space.inner();
                json!({
                    "compactions_completed": db.compactions_completed(),
                    "active_compactions": db.active_compactions(),
                    "compaction_micros": db.time_compacting().as_micros(),
                    "outstanding_flushes": db.outstanding_flushes(),
                    "sealed_memtables": space.sealed_memtable_count(),
                    "write_buffer_bytes": db.write_buffer_size(),
                    "l0_tables": space.l0_table_count(),
                    "tables": space.table_count(),
                })
            }
            Self::Store(Store::Append(log)) => {
                let log = log.lock().unwrap();
                json!({"encode_micros": log.encode_time.as_micros(), "sync_micros": log.sync_time.as_micros()})
            }
            Self::Store(Store::Redb(_)) => json!({}),
            Self::Group(group) => group.stats(),
            Self::Native(native) => native.stats(),
            #[cfg(p20_archive)]
            Self::P20(_) => json!({}),
        }
    }
}

fn sqlite_stats(db: &rusqlite::Connection) -> Result<Value> {
    let journal: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    let synchronous: i64 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    let fullfsync: i64 = db.query_row("PRAGMA fullfsync", [], |r| r.get(0))?;
    Ok(json!({"journal_mode": journal, "synchronous": synchronous, "fullfsync": fullfsync}))
}

pub fn load(dir: &Path, mode: &str) -> Result<Rows> {
    let path = dir.join("shared");
    ensure!(path.try_exists()?, "missing shared database");
    match mode {
        "rocksdb" | "lmdb" => Native::open(&path, mode)?.load(),
        #[cfg(p20_archive)]
        "p20" => crate::p20::P20::open(&path)?.load(),
        _ => store::load(dir, store_mode(mode)?, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::prepare;

    #[test]
    fn shared_roundtrip() -> Result<()> {
        let (first, tip) = prepare(0, 0, 1, None, |_| Ok(vec![1]))?;
        let (next, _) = prepare(0, 1, 1, Some(&tip), |_| Ok(vec![2]))?;
        let (stale, _) = prepare(0, 2, 1, None, |_| Ok(vec![3]))?;
        let [first, next, stale] = [first, next, stale].map(Arc::new);
        let expected: Rows = first
            .rows()
            .chain(next.rows())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for &mode in MODES {
            let tmp = crate::scratch()?;
            let dir = tmp.path();
            #[cfg(not(p20_archive))]
            if mode == "p20" {
                assert!(workers(dir, mode, 1, 2, 0).is_err());
                continue;
            }
            let mut seed = workers(dir, mode, 1, 2, 0)?;
            assert!(seed[0].write(&first)?, "{mode}");
            drop(seed);
            let mut writers = workers(dir, mode, 2, 2, 0)?;
            for writer in &writers {
                let stats = writer.stats();
                match mode {
                    "sqlite" | "sqlite-full" => {
                        assert_eq!(stats["journal_mode"], "wal");
                        assert_eq!(stats["synchronous"], 2);
                        assert!(stats["fullfsync"].is_number());
                        if mode == "sqlite-full" {
                            assert_eq!(stats["fullfsync"], 1);
                        }
                    }
                    "fjall" => assert!(stats["outstanding_flushes"].is_number()),
                    "log" => assert_eq!(stats["sync_micros"], 0),
                    "log-group" | "fjall-group" => assert_eq!(stats["batches"], 0),
                    "lmdb" => assert_eq!(stats["entries"], first.rows().count()),
                    "rocksdb" => assert!(stats["wal_syncs"].is_number()),
                    _ => {}
                }
            }
            assert!(writers[0].write(&stale).is_err(), "{mode}");
            assert!(writers[1].write(&next)?, "{mode}");
            assert!(!writers[0].write(&first)?, "{mode}");
            drop(writers);
            assert_eq!(load(dir, mode)?, expected, "{mode}");
        }
        Ok(())
    }
}
