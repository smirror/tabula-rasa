use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{cell::Cell, path::Path, time::Duration};

pub type Id = String;
pub(crate) const BLOB: &str = "blob";
pub(crate) const NODE: &str = "node";
pub(crate) const COMMIT: &str = "commit";
pub const MAX_BYTES: usize = 16 * 1024 * 1024;

/// A rewrite cannot embed the final event ID (that event names the commit).
/// Bind it to its input intent instead. The full graph must supply its output
/// relation, even when the snapshot can be reconstructed from a partial fetch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum Origin {
    #[default]
    Unknown,
    Ordinary,
    Rewrite(Id),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Commit {
    #[serde(default)]
    pub origin: Origin,
    pub parents: Vec<Id>,
    pub snapshot: Id,
    pub author: String,
    pub message: String,
    pub operation: String,
    /// Rename edges are part of the immutable commit, not inferred from equal
    /// bytes. None denotes a legacy commit without provenance, or a non-linear tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renames: Option<Vec<(String, String)>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tip {
    pub head: Id,
    pub generation: i64,
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct Stats {
    /// File paths enumerated by named tree walks, counting repeated visits.
    pub paths_enumerated: u64,
    pub path_lookups: u64,
    /// File entries examined by a content-addressed closure (not path names).
    pub closure_files: u64,
    /// SQLite logical row changes, including auxiliary tables, not disk I/O.
    pub rows_written: u64,
    pub materialized_bytes: u64,
    pub lock_wait_us: u64,
    /// Successful record transactions, from lock acquisition through COMMIT.
    pub record_lock_us: u64,
    /// Fast record: address edits, read proofs and prepare the new index.
    pub record_prepare_us: u64,
    pub object_bytes_read: u64,
    pub object_bytes_written: u64,
    pub commit_reads: u64,
    pub node_reads: u64,
    pub node_writes: u64,
    pub blob_bytes_read: u64,
    pub blob_bytes_written: u64,
}

pub struct Repo {
    pub(crate) db: Connection,
    pub(crate) actor: Id,
    // A service connection is bound once, before dispatch. Ordinary local
    // operations have no network session and perform no policy SQL.
    pub(crate) hub_guard: Cell<Option<i64>>,
    #[cfg(feature = "hub-trials")]
    pub(crate) prepare: crate::hub::trials::prepare::Detail,
    stats: Cell<Stats>,
    last_changes: Cell<u64>,
    pub(crate) closure_limit: usize,
    pub(crate) ancestry: std::cell::RefCell<crate::integrate::Ancestry>,
}

pub(crate) fn digest(kind: &str, body: &[u8]) -> Id {
    let hash = Sha256::new()
        .chain_update(kind)
        .chain_update([0])
        .chain_update(body)
        .finalize();
    const HEX: &[u8] = b"0123456789abcdef";
    let mut id = String::with_capacity(64);
    for byte in hash {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 15) as usize] as char);
    }
    id
}

/// Keep the address bound to immutable bytes until the write transaction.
pub(crate) struct Prepared {
    kind: &'static str,
    data: Vec<u8>,
    id: Id,
}

impl Prepared {
    pub(crate) fn new(kind: &'static str, data: Vec<u8>) -> Result<Self> {
        ensure!(data.len() <= MAX_BYTES, "oversize object");
        let id = digest(kind, &data);
        Ok(Self { kind, data, id })
    }
    pub(crate) fn id(&self) -> &Id {
        &self.id
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.data
    }
    pub(crate) fn store_all(repo: &Repo, objects: impl Iterator<Item = Self>) -> Result<()> {
        // One statement handle per prepared patch, not per blob or trie node.
        // Keep the same insert order, duplicate verification and triggers.
        let mut statement = repo.db.prepare_cached(INSERT_OBJECT)?;
        for object in objects {
            repo.insert_with(&mut statement, object.kind, &object.id, &object.data)?;
        }
        Ok(())
    }
}

// Skip duplicates before INSERT: even an ignored row would run the
// BEFORE INSERT replacement guard and invalidate other readers.
const INSERT_OBJECT: &str =
    "INSERT INTO objects SELECT ?1,?2,?3 WHERE NOT EXISTS(SELECT 1 FROM objects WHERE id=?1)";

impl Repo {
    /// Create a store capable of receiving managed submissions later.
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        Self::create(path.as_ref(), true)
    }

    /// A worker can fetch and record locally, but cannot issue a hub policy.
    /// Never reconstruct an admission ledger from the commits it contains.
    pub fn init_terminal(path: impl AsRef<Path>) -> Result<Self> {
        Self::create(path.as_ref(), false)
    }

    fn create(path: &Path, track_delivery: bool) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let db = Self::connect(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        // New v2 stores append payloads in insertion order. Only a narrow
        // address index is scattered by the hashes, instead of entire nodes.
        // Keep existing databases untouched, including their page geometry.
        db.execute_batch("BEGIN IMMEDIATE;
          CREATE TABLE identity(actor TEXT PRIMARY KEY);
          INSERT INTO identity VALUES(lower(hex(randomblob(16))));
          CREATE TABLE objects(id TEXT NOT NULL PRIMARY KEY, kind TEXT NOT NULL, data BLOB NOT NULL);
          CREATE INDEX by_kind ON objects(id) WHERE kind='rewrite';
          CREATE TABLE refs(name TEXT PRIMARY KEY, head TEXT NOT NULL, generation INTEGER NOT NULL);
          CREATE TABLE operations(actor TEXT, request TEXT, payload TEXT NOT NULL, result TEXT NOT NULL, PRIMARY KEY(actor,request)) WITHOUT ROWID;
          PRAGMA user_version=2;")?;
        if track_delivery {
            // Reserve the authenticated sender before a managed insert. Every
            // other admission (including genesis) remains unattributed.
            db.execute_batch(
                "CREATE TABLE hub_deliveries(version TEXT PRIMARY KEY, sender TEXT) WITHOUT ROWID;
                 CREATE TRIGGER mark_unattributed AFTER INSERT ON objects WHEN NEW.kind='commit'
                   BEGIN INSERT INTO hub_deliveries VALUES(NEW.id,NULL) ON CONFLICT DO NOTHING; END;",
            )?;
        }
        let repo = Self::load(db)?;
        let snapshot = repo.put_json(NODE, &crate::tree::Node::default())?;
        let genesis = repo.put_json(
            COMMIT,
            &Commit {
                snapshot,
                parents: vec![],
                author: "tabula".into(),
                operation: "init".into(),
                origin: Origin::Ordinary,
                renames: None,
                message: "empty".into(),
            },
        )?;
        repo.db.execute(
            "INSERT INTO refs VALUES('main',?1,0), ('work',?1,0)",
            [&genesis],
        )?;
        repo.db.execute_batch("COMMIT")?;
        Ok(repo)
    }

    fn connect(path: &Path) -> Result<Connection> {
        ensure!(path.symlink_metadata()?.is_file(), "not a regular store");
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // The default SQLite handler backs off to 100 ms even when competing
        // writers commit in microseconds. Retry short bursts promptly, then
        // sleep longer for sustained contention. Never spin or retry a whole
        // transaction: SQLite still decides whether a lock can be retried.
        let mut started = std::time::Instant::now();
        db.busy_handler(Some(move |attempt: i32| {
            if attempt == 0 {
                started = std::time::Instant::now();
            }
            let left = Duration::from_secs(15).saturating_sub(started.elapsed());
            if left.is_zero() {
                return false;
            }
            let delay = match attempt {
                0..=31 => Duration::from_micros(250),
                32..=63 => Duration::from_millis(1),
                _ => Duration::from_millis(10),
            };
            std::thread::sleep(delay.min(left));
            true
        }))?;
        db.pragma_update(None, "synchronous", "FULL")?;
        Ok(db)
    }
    fn load(db: Connection) -> Result<Self> {
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version == 2,
            "unsupported store format: expected v2 with history provenance"
        );
        let actor = db.query_row("SELECT actor FROM identity", [], |r| r.get(0))?;
        crate::cert::install(&db)?;
        // Additive v2 extension. Receipts and refs share one transaction.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS submissions(
                target TEXT NOT NULL, request TEXT NOT NULL, payload TEXT NOT NULL,
                adopted TEXT, PRIMARY KEY(target,request));
             CREATE INDEX IF NOT EXISTS pending_submissions ON submissions(target) WHERE adopted IS NULL;"
        )?;
        Ok(Self {
            hub_guard: Cell::new(None),
            closure_limit: crate::sync::MAX_OBJECTS,
            last_changes: Cell::new(db.total_changes()),
            db,
            actor,
            #[cfg(feature = "hub-trials")]
            prepare: Default::default(),
            stats: Cell::default(),
            ancestry: Default::default(),
        })
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::load(Self::connect(path.as_ref())?)
    }
    // Never bootstrap this from a possibly partial legacy replica: a
    // missing commit may already have been delivered by another sender.
    pub(crate) fn tracks_delivery(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='mark_unattributed')
             AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hub_deliveries')",
            [],
            |row| row.get(0),
        )?)
    }
    pub fn take_stats(&self) -> Stats {
        let mut stats = self.stats.take();
        let changes = self.db.total_changes();
        stats.rows_written = changes - self.last_changes.replace(changes);
        stats
    }
    pub(crate) fn count(&self, update: impl FnOnce(&mut Stats)) {
        let mut stats = self.stats.get();
        update(&mut stats);
        self.stats.set(stats);
    }
    pub(crate) fn write(&self) -> Result<Transaction<'_>> {
        let start = std::time::Instant::now();
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        if let Some(revision) = self.hub_guard.get() {
            crate::hub::check_revision(self, revision)?;
        }
        let mut stats = self.stats.get();
        stats.lock_wait_us += start.elapsed().as_micros() as u64;
        self.stats.set(stats);
        Ok(tx)
    }
    pub(crate) fn put(&self, kind: &str, body: &[u8]) -> Result<Id> {
        ensure!(body.len() <= MAX_BYTES, "oversize object");
        let id = digest(kind, body);
        self.insert(kind, &id, body)?;
        Ok(id)
    }
    fn insert(&self, kind: &str, id: &str, body: &[u8]) -> Result<()> {
        let mut statement = self.db.prepare_cached(INSERT_OBJECT)?;
        self.insert_with(&mut statement, kind, id, body)
    }
    fn insert_with(
        &self,
        statement: &mut rusqlite::Statement<'_>,
        kind: &str,
        id: &str,
        body: &[u8],
    ) -> Result<()> {
        let count = statement.execute(params![id, kind, body])?;
        if count == 0 {
            // A duplicate is safe only if the old bytes still match their address.
            ensure!(self.get(kind, id)? == body, "object mismatch");
        } else {
            let mut stats = self.stats.get();
            stats.object_bytes_written += body.len() as u64;
            if kind == NODE {
                stats.node_writes += 1;
            }
            if kind == BLOB {
                stats.blob_bytes_written += body.len() as u64;
            }
            self.stats.set(stats);
        }
        Ok(())
    }
    pub(crate) fn get(&self, kind: &str, id: &str) -> Result<Vec<u8>> {
        let bytes: Vec<u8> = self
            .db
            .prepare_cached("SELECT data FROM objects WHERE id=? AND kind=? AND length(data)<=?")?
            .query_row(params![id, kind, MAX_BYTES as i64], |r| r.get(0))
            .optional()?
            .ok_or_else(|| -> anyhow::Error {
                // Do not advertise an oversized or wrongly typed object as
                // resumable absence. The ordinary success path is unchanged.
                match self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM objects WHERE id=?)",
                    [id],
                    |row| row.get::<_, bool>(0),
                ) {
                    Ok(false) => crate::gap::Missing::new(kind, id).into(),
                    _ => anyhow::anyhow!("invalid stored {kind}: {id}"),
                }
            })?;
        ensure!(digest(kind, &bytes) == id, "corrupt {kind}: {id}");
        self.account_read(kind, bytes.len());
        Ok(bytes)
    }
    pub(crate) fn account_read(&self, kind: &str, length: usize) {
        let mut stats = self.stats.get();
        #[cfg(feature = "hub-trials")]
        self.prepare.read(kind);
        stats.object_bytes_read += length as u64;
        if kind == COMMIT {
            stats.commit_reads += 1;
        }
        if kind == NODE {
            stats.node_reads += 1;
        }
        if kind == BLOB {
            stats.blob_bytes_read += length as u64;
        }
        self.stats.set(stats);
    }
    pub(crate) fn put_json(&self, kind: &str, value: &impl Serialize) -> Result<Id> {
        self.put(kind, &serde_json::to_vec(value)?)
    }
    pub fn commit(&self, id: &str) -> Result<Commit> {
        Ok(serde_json::from_slice(&self.get(COMMIT, id)?)?)
    }
    pub fn tip(&self, name: &str) -> Result<Tip> {
        self.db
            .prepare_cached("SELECT head,generation FROM refs WHERE name=?")?
            .query_row([name], |r| {
                Ok(Tip {
                    head: r.get(0)?,
                    generation: r.get(1)?,
                })
            })
            .with_context(|| format!("unknown ref: {name}"))
    }
    pub fn branch(&self, name: &str, head: &str) -> Result<Tip> {
        crate::check_path(name)?;
        self.commit(head)?;
        self.db
            .execute("INSERT INTO refs VALUES(?,?,0)", params![name, head])?;
        Ok(Tip {
            head: head.to_owned(),
            generation: 0,
        })
    }
    pub(crate) fn replay(&self, actor: &str, request: &str, payload: &str) -> Result<Option<Tip>> {
        crate::check_path(request)?;
        let row: Option<(String, String)> = self
            .db
            .prepare_cached("SELECT payload,result FROM operations WHERE actor=? AND request=?")?
            .query_row(params![actor, request], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((old, result)) = row {
            ensure!(old == payload, "request ID reused with another payload");
            return Ok(Some(serde_json::from_str(&result)?));
        }
        Ok(None)
    }
    pub(crate) fn remember(
        &self,
        actor: &str,
        request: &str,
        payload: &str,
        result: &Tip,
    ) -> Result<()> {
        self.db
            .prepare_cached("INSERT INTO operations VALUES(?,?,?,?)")?
            .execute(params![
                actor,
                request,
                payload,
                serde_json::to_string(result)?
            ])?;
        Ok(())
    }
    // Only called under a write transaction, together with the operation receipt.
    pub(crate) fn advance(&self, name: &str, expected: &Tip, head: &str) -> Result<Tip> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        let changed = self
            .db
            .prepare_cached(
                "UPDATE refs SET head=?, generation=generation+1
             WHERE name=? AND head=? AND generation=?",
            )?
            .execute(params![head, name, expected.head, expected.generation])?;
        ensure!(changed == 1, "stale tip: {name}");
        self.tip(name)
    }
}
