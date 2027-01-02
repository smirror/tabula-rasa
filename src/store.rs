use crate::hub::delivery::Admission;
use crate::kv::{self, Db, Transaction};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{cell::Cell, path::Path};

pub(crate) mod prepare;

pub type Id = String;

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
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

// Serde also accepts positional arrays for named structs. They cannot be
// evolved safely by field name. Decode the original slice (not Value, which
// discards duplicate keys); hashing and forwarding always use the raw bytes.
pub(crate) fn decode_record<T: serde::de::DeserializeOwned>(raw: &[u8]) -> Result<T> {
    if !raw.trim_ascii_start().starts_with(b"{") {
        return Err(crate::error::failure(
            crate::ErrorCode::InvalidData,
            "expected a named JSON record",
        ));
    }
    Ok(serde_json::from_slice(raw)?)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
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
    /// Logical key changes including auxiliary indexes, not disk I/O.
    pub rows_written: u64,
    pub materialized_bytes: u64,
    pub lock_wait_us: u64,
    /// Successful record transactions, from lock acquisition through sync.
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

use crate::authority::Binding;

impl Repo {
    pub(crate) fn session(&self) -> Option<&Binding> {
        self.db.session.get().map(AsRef::as_ref)
    }

    pub(crate) fn managed_session(&self) -> Result<&Binding> {
        self.session().context("expected managed session")
    }
}

pub struct Repo {
    pub(crate) db: Db,
    pub(crate) actor: Id,
    pub(crate) prepare: prepare::Detail,
    stats: Cell<Stats>,
    last_changes: Cell<u64>,
    pub(crate) transfer_limit: usize,
    pub(crate) walk_limits: crate::sync::WalkLimits,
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
        for object in objects {
            repo.insert(object.kind, &object.id, &object.data, Admission::ANONYMOUS)?;
        }
        Ok(())
    }
}

impl Repo {
    /// Create a store capable of receiving managed submissions later.
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        Self::create(path.as_ref(), true, false)
    }

    /// A worker can fetch and record locally, but cannot issue a hub policy.
    /// Never reconstruct an admission ledger from the commits it contains.
    pub fn init_terminal(path: impl AsRef<Path>) -> Result<Self> {
        Self::create(path.as_ref(), false, false)
    }

    /// New isolated terminal only. No migration or in-place enrollment.
    pub fn init_offline(path: impl AsRef<Path>) -> Result<Self> {
        Self::create(
            &crate::workspace::fresh_destination(path.as_ref())?,
            false,
            true,
        )
    }

    pub fn require_source(&self) -> Result<()> {
        ensure!(
            !self.db.offline(),
            "offline terminals cannot serve as sources"
        );
        Ok(())
    }

    fn create(path: &Path, track_delivery: bool, offline: bool) -> Result<Self> {
        kv::publish_store(path, offline, |stage| {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("actor: {e}"))?;
            let actor = format!("{:032x}", u128::from_be_bytes(random));
            let repo = Self::load(Db::create(stage)?, actor);
            let tx = repo.write()?;
            tx.put(
                "meta",
                &["format"],
                &if offline { kv::OFFLINE_VERSION } else { 3 },
            )?;
            if offline {
                repo.initialize_ledger()?;
            }
            tx.put("meta", &["actor"], &repo.actor)?;
            tx.put("meta", &["delivery"], &track_delivery)?;
            for key in ["epoch", "bound", "submission_seq"] {
                tx.put("meta", &[key], &0i64)?;
            }
            let snapshot = repo.put_json(NODE, &crate::tree::Node::default())?;
            let head = repo.put_json(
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
            let genesis = Tip {
                head,
                generation: 0,
            };
            for name in ["main", "work"] {
                tx.insert("refs", &[name], &genesis)?;
            }
            tx.commit()
        })?;
        Self::open(path)
    }
    pub(crate) fn load(db: Db, actor: Id) -> Self {
        Self {
            transfer_limit: crate::sync::MAX_OBJECTS,
            walk_limits: Default::default(),
            last_changes: Cell::new(db.total_changes()),
            db,
            actor,
            prepare: Default::default(),
            stats: Cell::default(),
            ancestry: Default::default(),
        }
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = Db::published(path.as_ref())?;
        let actor = db.required::<String>("meta", &["actor"])?;
        ensure!(
            actor.len() == 32 && actor.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid actor"
        );
        Ok(Self::load(db, actor))
    }
    /// Publish a consistent copy from a local handle at a new path using the
    /// current synchronous WAL format. The source keeps its format; the copy
    /// keeps the recovery receipts and watermark, not the legacy sync floor.
    pub fn checkpoint(&self, path: &Path) -> Result<()> {
        ensure!(self.session().is_none(), "local repository handle required");
        self.db.checkpoint(path)
    }
    pub(crate) fn tracks_delivery(&self) -> Result<bool> {
        self.db.required("meta", &["delivery"])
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
        let tx = self.db.transaction()?;
        if let Some(binding) = self.session() {
            binding.check_revision(self)?;
        }
        self.count(|s| s.lock_wait_us += start.elapsed().as_micros() as u64);
        Ok(tx)
    }
    pub(crate) fn put(&self, kind: &str, body: &[u8]) -> Result<Id> {
        self.put_with_admission(kind, body, Admission::ANONYMOUS)
    }
    pub(crate) fn put_with_admission(
        &self,
        kind: &str,
        body: &[u8],
        admission: Admission<'_>,
    ) -> Result<Id> {
        ensure!(body.len() <= MAX_BYTES, "oversize object");
        let id = digest(kind, body);
        self.insert(kind, &id, body, admission)?;
        Ok(id)
    }
    fn insert(&self, kind: &str, id: &str, body: &[u8], admission: Admission<'_>) -> Result<()> {
        let inserted = self
            .db
            .insert_object(id, kind, body, || admission.record(self, kind, id))?;
        if !inserted {
            ensure!(self.get(kind, id)? == body, "object mismatch");
        } else {
            self.count(|stats| {
                stats.object_bytes_written += body.len() as u64;
                if kind == NODE {
                    stats.node_writes += 1;
                }
                if kind == BLOB {
                    stats.blob_bytes_written += body.len() as u64;
                }
            });
        }
        Ok(())
    }
    pub(crate) fn get(&self, kind: &str, id: &str) -> Result<Vec<u8>> {
        let (actual, bytes) = self
            .db
            .object(id)?
            .ok_or_else(|| crate::gap::Missing::new(kind, id))?;
        ensure!(
            kind == actual && bytes.len() <= MAX_BYTES,
            "invalid stored {kind}: {id}"
        );
        ensure!(digest(kind, &bytes) == id, "corrupt {kind}: {id}");
        let mut stats = self.stats.get();
        self.prepare.read(kind);
        stats.object_bytes_read += bytes.len() as u64;
        if kind == COMMIT {
            stats.commit_reads += 1;
        }
        if kind == NODE {
            stats.node_reads += 1;
        }
        if kind == BLOB {
            stats.blob_bytes_read += bytes.len() as u64;
        }
        self.stats.set(stats);
        Ok(bytes)
    }
    pub(crate) fn put_json(&self, kind: &str, value: &impl Serialize) -> Result<Id> {
        self.put(kind, &serde_json::to_vec(value)?)
    }
    pub fn commit(&self, id: &str) -> Result<Commit> {
        decode_record(&self.get(COMMIT, id)?)
    }
    pub fn tip(&self, name: &str) -> Result<Tip> {
        self.db.get("refs", &[name])?.ok_or_else(|| {
            crate::error::failure(crate::ErrorCode::NotFound, format!("unknown ref: {name}"))
        })
    }
    pub fn branch(&self, name: &str, head: &str) -> Result<Tip> {
        crate::check_path(name)?;
        let tx = self.write()?;
        self.commit(head)?;
        let tip = Tip {
            head: head.to_owned(),
            generation: 0,
        };
        tx.insert("refs", &[name], &tip)?;
        tx.commit()?;
        Ok(tip)
    }
    pub(crate) fn replay(&self, actor: &str, request: &str, payload: &str) -> Result<Option<Tip>> {
        crate::check_path(request)?;
        if let Some((old, result)) = self
            .db
            .get::<(String, String)>("operations", &[actor, request])?
        {
            ensure!(
                old == payload,
                crate::error::failure(
                    crate::ErrorCode::Conflict,
                    "request ID reused with another payload"
                )
            );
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
        ensure!(!self.db.is_autocommit(), "missing transaction");
        self.db.insert(
            "operations",
            &[actor, request],
            &(payload, serde_json::to_string(result)?),
        )
    }
    pub(crate) fn advance(&self, name: &str, expected: &Tip, head: &str) -> Result<Tip> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        ensure!(
            &self.tip(name)? == expected,
            crate::error::failure(crate::ErrorCode::Conflict, format!("stale tip: {name}"))
        );
        let tip = Tip {
            head: head.into(),
            generation: expected
                .generation
                .checked_add(1)
                .context("generation overflow")?,
        };
        self.db.put("refs", &[name], &tip)?;
        Ok(tip)
    }
}

#[test]
fn compatibility_legacy_commit_keeps_its_original_bytes_and_id() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let snapshot = r.commit(&r.tip("main")?.head)?.snapshot;
    let raw = format!(
        r#"{{ "message":"legacy", "snapshot":"{snapshot}", "parents":[], "author":"a", "operation":"init" }}"#
    );
    let id = r.put(COMMIT, raw.as_bytes())?;
    let commit = r.commit(&id)?;
    assert_eq!(commit.origin, Origin::Unknown);
    assert_eq!(commit.renames, None);
    let encoded = format!(
        r#"{{"origin":"Unknown","parents":[],"snapshot":"{snapshot}","author":"a","message":"legacy","operation":"init"}}"#
    );
    assert_eq!(serde_json::to_string(&commit)?, encoded);
    assert_ne!(digest(COMMIT, encoded.as_bytes()), id);
    assert_eq!(r.get(COMMIT, &id)?, raw.as_bytes());
    // An omitted origin is readable, not evidence of ordinary history.
    assert!(r.send(&id, &mut Vec::new()).is_err());
    let raw = raw.replacen('{', r#"{"origin":"Ordinary","#, 1);
    let id = r.put(COMMIT, raw.as_bytes())?;
    let mut bundle = Vec::new();
    r.send(&id, &mut bundle)?;
    let dest = Repo::init(tmp.path().join("dest"))?;
    assert_eq!(dest.receive(&bundle[..], "legacy")?, id);
    for repo in [&r, &dest] {
        assert_eq!(repo.get(COMMIT, &id)?, raw.as_bytes());
    }
    Ok(())
}

#[test]
fn compatibility_future_commit_cannot_be_interpreted_as_current() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let before = r.tip("main")?;
    let raw = r.get(COMMIT, &before.head)?;
    let mut future = br#"{"future":1,"#.to_vec();
    future.extend_from_slice(&raw[1..]);
    let id = r.put(COMMIT, &future)?;
    assert!(r.commit(&id).is_err());
    assert!(r.send(&id, &mut Vec::new()).is_err());
    for body in [
        br#"["Ordinary",[],"snapshot","a","m","operation",null]"#.as_slice(),
        br#"{"parents":[],"snapshot":"s","author":"a","message":"m","message":"m","operation":"op"}"#,
    ] {
        let bad = r.put(COMMIT, body)?;
        assert_eq!(crate::classify_error(&r.commit(&bad).unwrap_err()), crate::ErrorCode::InvalidData);
    }
    assert_eq!(r.tip("main")?, before);
    assert_eq!(r.get(COMMIT, &id)?, future);
    Ok(())
}

#[test]
fn compatibility_future_metadata_is_not_downgraded() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    r.db.put("meta", &["format"], &4_u64)?;
    let ack = std::fs::read(path.join("TABULA-ACK"))?;
    let error = Repo::open(&path).err().expect("future format accepted");
    assert_eq!(
        crate::classify_error(&error),
        crate::ErrorCode::UnsupportedFormat
    );
    assert_eq!(r.db.required::<u64>("meta", &["format"])?, 4);
    assert_eq!(std::fs::read(path.join("TABULA-ACK"))?, ack);
    Ok(())
}

#[test]
fn tip_only_reports_unknown_for_missing_refs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("repo"))?;
    assert_eq!(
        repo.tip("missing").unwrap_err().to_string(),
        "unknown ref: missing"
    );
    repo.db.put("refs", &["work"], &false)?;
    let error = repo.tip("work").unwrap_err();
    assert_eq!(error.to_string(), "invalid refs value");
    assert!(error.is::<serde_json::Error>());
    Ok(())
}
