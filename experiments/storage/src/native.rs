use crate::record::{Record, Rows};
use anyhow::{Result, bail, ensure};
use lmdb::{Cursor, Database, Environment, Transaction, WriteFlags};
use rocksdb::{
    DB, IteratorMode, Options, WriteBatch, WriteOptions,
    statistics::{Histogram, Ticker},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone)]
pub struct Native(Arc<Shared>);

struct Shared {
    engine: Engine,
    // Serialize RocksDB's check + batch. Both engines must fence every clone
    // after an uncertain commit, before it can even look up a receipt.
    uncertain: Mutex<bool>,
}

enum Engine {
    Rocks(DB, Options),
    Lmdb(Environment, Database),
}

impl Native {
    pub fn open(path: &Path, mode: &str) -> Result<Self> {
        std::fs::create_dir_all(path)?;
        let engine = match mode {
            "rocksdb" => {
                let mut options = Options::default();
                options.create_if_missing(true);
                options.enable_statistics();
                // Separate maintenance probe, never a replacement for default trials.
                if option_env!("SELECTION_ROCKS_MAINTENANCE") == Some("1") {
                    options.set_write_buffer_size(2 * 1024 * 1024);
                    options.set_level_zero_file_num_compaction_trigger(4);
                }
                Engine::Rocks(DB::open(&options, path)?, options)
            }
            "lmdb" => {
                // Reserve virtual address space, not preallocated file bytes.
                let env = Environment::new().set_map_size(16 << 30).open(path)?;
                let db = env.open_db(None)?;
                Engine::Lmdb(env, db)
            }
            _ => bail!("unknown native mode: {mode}"),
        };
        Ok(Self(Arc::new(Shared {
            engine,
            uncertain: Mutex::new(false),
        })))
    }

    fn lock(&self) -> Result<MutexGuard<'_, bool>> {
        let guard = self
            .0
            .uncertain
            .lock()
            .map_err(|_| anyhow::anyhow!("native lock poisoned"))?;
        ensure!(!*guard, "uncertain commit; reopen database");
        Ok(guard)
    }

    pub fn write(&self, record: &Record) -> Result<bool> {
        let mut uncertain = self.lock()?;
        let commit: Result<()> = match &self.0.engine {
            Engine::Rocks(db, _) => {
                if !record.is_new(|key| Ok(db.get(key)?))? {
                    return Ok(false);
                }
                let mut batch = WriteBatch::default();
                for (key, value) in record.rows() {
                    batch.put(key, value);
                }
                let mut options = WriteOptions::default();
                options.set_sync(true);
                db.write_opt(batch, &options).map_err(Into::into)
            }
            Engine::Lmdb(env, db) => {
                let mut tx = env.begin_rw_txn()?;
                if !record.is_new(|key| match tx.get(*db, &key) {
                    Ok(value) => Ok(Some(value.to_vec())),
                    Err(lmdb::Error::NotFound) => Ok(None),
                    Err(err) => Err(err.into()),
                })? {
                    return Ok(false);
                }
                for (key, value) in record.rows() {
                    tx.put(*db, key, value, WriteFlags::empty())?;
                }
                tx.commit().map_err(Into::into)
            }
        };
        *uncertain = commit.is_err();
        commit?;
        Ok(true)
    }

    pub fn load(&self) -> Result<Rows> {
        let _guard = self.lock()?;
        let mut rows = Rows::new();
        match &self.0.engine {
            Engine::Rocks(db, _) => {
                for row in db.iterator(IteratorMode::Start) {
                    let (key, value) = row?;
                    rows.insert(String::from_utf8(key.into_vec())?, value.into_vec());
                }
            }
            Engine::Lmdb(env, db) => {
                let tx = env.begin_ro_txn()?;
                let mut cursor = tx.open_ro_cursor(*db)?;
                for (key, value) in cursor.iter() {
                    rows.insert(std::str::from_utf8(key)?.to_owned(), value.to_vec());
                }
                // lmdb 0.8's iterator also stops on cursor errors.
                ensure!(rows.len() == env.stat()?.entries(), "incomplete LMDB scan");
            }
        }
        Ok(rows)
    }

    pub fn stats(&self) -> Value {
        let Ok(_guard) = self.lock() else {
            return Value::Null;
        };
        match &self.0.engine {
            Engine::Rocks(_, options) => {
                let compaction = options.get_histogram_data(Histogram::CompactionTime);
                json!({
                    "compactions": compaction.count(),
                    "compaction_micros": compaction.sum(),
                    "compaction_read_bytes": options.get_ticker_count(Ticker::CompactReadBytes),
                    "compaction_write_bytes": options.get_ticker_count(Ticker::CompactWriteBytes),
                    "flush_write_bytes": options.get_ticker_count(Ticker::FlushWriteBytes),
                    "stall_micros": options.get_ticker_count(Ticker::StallMicros),
                    "wal_bytes": options.get_ticker_count(Ticker::WalFileBytes),
                    "wal_syncs": options.get_ticker_count(Ticker::WalFileSynced),
                })
            }
            Engine::Lmdb(env, _) => env.stat().map_or(Value::Null, |stat| {
                json!({
                    "entries": stat.entries(),
                    "page_size": stat.page_size(),
                    "depth": stat.depth(),
                    "branch_pages": stat.branch_pages(),
                    "leaf_pages": stat.leaf_pages(),
                    "overflow_pages": stat.overflow_pages(),
                })
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{record::prepare, scratch};
    use std::{sync::Barrier, thread};

    #[test]
    fn reopen_replay_and_isolation() -> Result<()> {
        let (first, tip) = prepare(0, 0, 1, None, |_| Ok(vec![1]))?;
        let (second, _) = prepare(0, 1, 1, Some(&tip), |_| Ok(vec![2]))?;
        let (reused, _) = prepare(0, 0, 1, None, |_| Ok(vec![3]))?;
        for mode in ["rocksdb", "lmdb"] {
            let tmp = scratch()?;
            let path = tmp.path().join("shared");
            let db = Native::open(&path, mode)?;
            let independent = Native::open(&tmp.path().join("other"), mode)?;
            assert!(db.write(&first)?);
            assert!(db.clone().write(&second)?);
            assert!(independent.load()?.is_empty());
            assert!(independent.write(&reused)?);
            drop(db);
            let db = Native::open(&path, mode)?;
            assert!(!db.write(&first)?);
            assert!(db.write(&reused).is_err());
            let expected: Rows = first
                .rows()
                .chain(second.rows())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(db.load()?, expected);
            let clone = db.clone();
            *db.lock()? = true;
            assert!(clone.write(&first).is_err());
            assert!(clone.load().is_err());
            assert!(clone.stats().is_null());
        }
        Ok(())
    }

    #[test]
    fn concurrent_same_tip_has_one_winner() -> Result<()> {
        let (a, _) = prepare(0, 0, 1, None, |_| Ok(vec![1]))?;
        let (b, _) = prepare(0, 1, 1, None, |_| Ok(vec![2]))?;
        for mode in ["rocksdb", "lmdb"] {
            let tmp = scratch()?;
            let db = Native::open(tmp.path(), mode)?;
            let barrier = Barrier::new(2);
            let write = |db: Native, record: &Record| {
                barrier.wait();
                db.write(record)
            };
            let (left, right) = thread::scope(|s| {
                let left = s.spawn(|| write(db.clone(), &a));
                let right = write(db.clone(), &b);
                (left.join().unwrap(), right)
            });
            let winner = match (left, right) {
                (Ok(true), Err(e)) if e.to_string() == "stale tip" => &a,
                (Err(e), Ok(true)) if e.to_string() == "stale tip" => &b,
                results => panic!("unexpected CAS results: {results:?}"),
            };
            assert_eq!(
                db.load()?,
                winner
                    .rows()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Rows>()
            );
        }
        Ok(())
    }
}
