use crate::{
    log::Log,
    record::{Record, Rows},
};
use anyhow::{Result, ensure};
use fjall::{OptimisticTxDatabase, OptimisticTxKeyspace, PersistMode, Readable};
use redb::{Database, Durability, ReadableDatabase, ReadableTable, TableDefinition};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

pub const MODES: [&str; 6] = [
    "sqlite",
    "fjall",
    "fjall-serial",
    "redb",
    "redb-shared",
    "log",
];
pub const COMPARISON: [&str; 5] = ["sqlite", "log", "buffa", "lazy", "binary"];
const TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");

pub enum Store {
    Sqlite(Connection),
    Fjall(
        OptimisticTxDatabase,
        OptimisticTxKeyspace,
        Option<Arc<Mutex<()>>>,
    ),
    Redb(Arc<Database>),
    Append(Arc<Mutex<Log>>),
}

fn redb(path: &Path) -> Result<Arc<Database>> {
    let db = Database::create(path)?;
    let tx = db.begin_write()?;
    tx.open_table(TABLE)?;
    tx.commit()?;
    Ok(Arc::new(db))
}

fn sqlite(path: &Path, mode: &str) -> Result<Connection> {
    let db = Connection::open(path)?;
    if mode == "sqlite-full" {
        db.pragma_update(None, "fullfsync", true)?;
        let actual: i64 = db.query_row("PRAGMA fullfsync", [], |r| r.get(0))?;
        ensure!(actual == 1, "SQLite fullfsync not enabled");
    }
    Ok(db)
}

pub fn workers(dir: &Path, mode: &str, w: usize) -> Result<Vec<Store>> {
    let shared = dir.join("shared");
    Ok(match mode {
        "sqlite" | "sqlite-full" => {
            let mut stores = Vec::new();
            for _ in 0..w {
                let db = sqlite(&shared, mode)?;
                db.busy_timeout(Duration::from_secs(15))?;
                let journal: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
                ensure!(journal == "wal");
                db.execute_batch("PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID;")?;
                stores.push(Store::Sqlite(db));
            }
            stores
        }
        "fjall" | "fjall-serial" => {
            let db = OptimisticTxDatabase::builder(shared).open()?;
            let space = db.keyspace("kv", Default::default)?;
            let lock = (mode == "fjall-serial").then(|| Arc::new(Mutex::new(())));
            (0..w)
                .map(|_| Store::Fjall(db.clone(), space.clone(), lock.clone()))
                .collect()
        }
        "redb" => (0..w)
            .map(|i| Ok(Store::Redb(redb(&dir.join(i.to_string()))?)))
            .collect::<Result<_>>()?,
        "redb-shared" => {
            let db = redb(&shared)?;
            (0..w).map(|_| Store::Redb(db.clone())).collect()
        }
        "log" | "buffa" | "lazy" | "binary" => {
            let log = Arc::new(Mutex::new(Log::open(&shared, mode, None)?));
            (0..w).map(|_| Store::Append(log.clone())).collect()
        }
        _ => unreachable!(),
    })
}

impl Store {
    pub fn write(&mut self, record: &Record) -> Result<bool> {
        match self {
            Self::Sqlite(db) => {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if !record.is_new(|key| {
                    Ok(tx
                        .prepare_cached("SELECT v FROM kv WHERE k=?")?
                        .query_row([key], |r| r.get(0))
                        .optional()?)
                })? {
                    return Ok(false);
                }
                {
                    let mut insert = tx.prepare_cached("INSERT OR REPLACE INTO kv VALUES (?,?)")?;
                    for row in record.rows() {
                        insert.execute(row)?;
                    }
                }
                tx.commit()?;
            }
            Self::Fjall(db, space, lock) => {
                let _guard = lock.as_ref().map(|m| m.lock().unwrap());
                let mut tx = db.write_tx()?.durability(Some(PersistMode::SyncAll));
                if !record.is_new(|key| Ok(tx.get(&*space, key)?.map(|v| v.to_vec())))? {
                    return Ok(false);
                }
                for (key, value) in record.rows() {
                    tx.insert(&*space, key.as_bytes(), value.as_slice());
                }
                tx.commit()??;
            }
            Self::Redb(db) => {
                let mut tx = db.begin_write()?;
                tx.set_durability(Durability::Immediate)?;
                {
                    let mut table = tx.open_table(TABLE)?;
                    if !record.is_new(|key| Ok(table.get(key)?.map(|v| v.value().to_vec())))? {
                        return Ok(false);
                    }
                    for (key, value) in record.rows() {
                        table.insert(key.as_str(), value.as_slice())?;
                    }
                }
                tx.commit()?;
            }
            Self::Append(log) => return log.lock().unwrap().write(record),
        }
        Ok(true)
    }
}

// Reopen independently of the writers, without creating or seeding any tables.
pub fn load(dir: &Path, mode: &str, who: usize) -> Result<Rows> {
    let shared = dir.join("shared");
    let mut rows = Rows::new();
    match mode {
        "sqlite" | "sqlite-full" => {
            let db = sqlite(&shared, mode)?;
            let mut select = db.prepare("SELECT k,v FROM kv")?;
            for row in select.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (k, v) = row?;
                rows.insert(k, v);
            }
        }
        "fjall" | "fjall-serial" => {
            let db = OptimisticTxDatabase::builder(shared).open()?;
            ensure!(db.keyspace_exists("kv"));
            let space = db.keyspace("kv", Default::default)?;
            for row in db.read_tx().iter(&space) {
                let (k, v) = row.into_inner()?;
                rows.insert(String::from_utf8(k.to_vec())?, v.to_vec());
            }
        }
        "redb" | "redb-shared" => {
            let path = if mode == "redb" {
                dir.join(who.to_string())
            } else {
                shared
            };
            let db = Database::open(path)?;
            let table = db.begin_read()?.open_table(TABLE)?;
            for row in table.iter()? {
                let (k, v) = row?;
                rows.insert(k.value().to_owned(), v.value().to_vec());
            }
        }
        "log" | "buffa" | "lazy" | "binary" => {
            Log::open(&shared, mode, Some(&mut rows))?;
        }
        _ => unreachable!(),
    }
    Ok(rows)
}
