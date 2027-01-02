//! RocksDB has one read/write owner per directory. Keep it hot locally, but
//! yield between transactions to another CLI process (e.g. policy revocation
//! while a hub worker waits on TLS or a checker). Locks carry no user data
//! and disappear on process death. Never steal an active transaction.
use super::{Format, OPEN, READY, WAIT, recovery};
use crate::{ErrorCode, error::failure};
use anyhow::{Context, Result, ensure};
use rocksdb::{DB, DBRecoveryMode, Options, WriteBatch};
use std::{
    fs::{self, File, TryLockError},
    io::{Read, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    thread,
    time::{Duration, Instant},
};

pub(super) const REQUEST: &str = "TABULA-REQUEST";
// Legacy sync-floor bookkeeping. A checkpoint may carry this private key
// forward, but new stores neither advance it nor include it in logical state.
pub(super) const CLOCK: &[u8] = b"\0batch";
const WATERMARK: &str = "TABULA-SYNC";

// Existing sync-floor stores promised to detect active WAL truncation even
// at a complete batch boundary. Preserve that extra protection in place.
pub(super) fn persist_floor(path: &Path, batch: u64) -> Result<()> {
    persist_number(path, WATERMARK, batch)
}

pub(super) fn persist_number(path: &Path, name: &str, batch: u64) -> Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix(".tabula-sync-")
        .tempfile_in(path)?;
    file.write_all(&batch.to_be_bytes())?;
    file.write_all(&(!batch).to_be_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path.join(name))?;
    File::open(path)?.sync_all()?;
    Ok(())
}

fn clock(db: &DB) -> Result<u64> {
    let bytes = db.get(CLOCK)?.context("missing batch counter")?;
    Ok(u64::from_be_bytes(bytes.as_slice().try_into()?))
}

fn check_floor(path: &Path, db: &DB) -> Result<(u64, u64)> {
    let bytes = fs::read(path.join(WATERMARK)).context("missing sync watermark")?;
    ensure!(bytes.len() == 16, "invalid sync watermark");
    let floor = u64::from_be_bytes(bytes[..8].try_into()?);
    ensure!(
        floor != 0 && !floor == u64::from_be_bytes(bytes[8..].try_into()?),
        "invalid sync watermark"
    );
    let recovered = clock(db)?;
    ensure!(recovered >= floor, "WAL recovery lost acknowledged batches");
    Ok((floor, recovered))
}

struct Owner {
    // Drop RocksDB (including its LOCK) before releasing the ownership lock.
    db: DB,
    last: u64,
    _owner: Option<File>,
}

pub(super) struct Lease {
    pub(super) format: Format,
    pub(super) path: PathBuf,
    request: Option<File>,
    current: Mutex<Option<Owner>>,
}

pub(super) struct Engine<'a>(MutexGuard<'a, Option<Owner>>);
impl Deref for Engine<'_> {
    type Target = DB;
    fn deref(&self) -> &DB {
        &self.0.as_ref().expect("acquired owner").db
    }
}

impl Engine<'_> {
    pub(super) fn last(&self) -> u64 {
        self.0.as_ref().expect("acquired owner").last
    }
}

fn open(path: &Path, create: bool, format: Format, owner: Option<File>) -> Result<Owner> {
    let mut options = Options::default();
    options.create_if_missing(create);
    options.set_error_if_exists(create);
    options.set_use_fsync(true);
    // Tolerating a torn append alone cannot distinguish it from a lost
    // acknowledged batch. Check the independent watermark AND receipt window.
    options.set_recycle_log_file_num(0);
    options.set_wal_recovery_mode(match format {
        Format::Wal | Format::Offline => DBRecoveryMode::TolerateCorruptedTailRecords,
        Format::LegacyFloor => DBRecoveryMode::AbsoluteConsistency,
    });
    options.set_track_and_verify_wals_in_manifest(true);
    options.set_max_open_files(256);
    if !create {
        let view = DB::open_for_read_only(&options, path, false)?;
        if format == Format::LegacyFloor {
            check_floor(path, &view)?;
        }
        recovery::check(path, &view)?;
    }
    let db = DB::open(&options, path)?;
    db.flush_wal(true)?;
    let legacy = (format == Format::LegacyFloor)
        .then(|| check_floor(path, &db))
        .transpose()?;
    let last = recovery::recover(path, &db)?;
    if let Some((floor, recovered)) = legacy
        && recovered > floor
    {
        persist_floor(path, recovered)?;
    }
    Ok(Owner {
        db,
        last,
        _owner: owner,
    })
}

fn lock_until(
    start: Instant,
    timeout: Duration,
    mut attempt: impl FnMut() -> std::result::Result<(), TryLockError>,
) -> Result<()> {
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(TryLockError::WouldBlock) => return Err(failure(ErrorCode::Busy, "store busy")),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

#[test]
fn waiting_for_the_request_lock_has_a_deadline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(REQUEST);
    let held = File::create_new(&path)?;
    held.try_lock()?;
    let other = File::open(path)?;
    let error = lock_until(Instant::now(), Duration::from_millis(10), || {
        other.try_lock_shared()
    })
    .unwrap_err();
    assert_eq!(crate::classify_error(&error), ErrorCode::Busy);
    assert!(error.to_string().contains("store busy"));
    Ok(())
}

impl Lease {
    // A pathname can now refer to another repository. Never return a cached
    // handle for the previous directory or resume its session against the new one.
    pub(super) fn check_path(&self) -> Result<()> {
        #[cfg(unix)]
        if let Some(signal) = &self.request {
            use std::os::unix::fs::MetadataExt;
            let old = signal.metadata()?;
            let new = self.path.join(REQUEST).symlink_metadata()?;
            ensure!(
                new.is_file() && (old.dev(), old.ino()) == (new.dev(), new.ino()),
                "store replaced"
            );
        }
        Ok(())
    }
    pub(super) fn new(path: &Path, create: bool, published: Option<Format>) -> Result<Self> {
        // Staging and import verification always use the current format.
        let format = published.unwrap_or(Format::Wal);
        let (request, current) = if published.is_some() {
            monitor()?;
            (Some(File::open(path.join(REQUEST))?), None)
        } else {
            (None, Some(open(path, create, format, None)?))
        };
        Ok(Self {
            format,
            path: path.to_owned(),
            request,
            current: Mutex::new(current),
        })
    }

    pub(super) fn legacy_token(&self, db: &DB, batch: &mut WriteBatch) -> Result<Option<u64>> {
        if self.format != Format::LegacyFloor {
            return Ok(None);
        }
        let token = db
            .latest_sequence_number()
            .checked_add(1)
            .context("sequence exhausted")?;
        batch.put(CLOCK, token.to_be_bytes());
        Ok(Some(token))
    }

    pub(super) fn acknowledge(
        &self,
        engine: &mut Engine<'_>,
        token: Option<u64>,
        last: u64,
    ) -> Result<()> {
        self.check_path()?;
        if let Some(token) = token {
            persist_floor(&self.path, token)?;
        }
        persist_number(&self.path, recovery::ACK, last)?;
        engine.0.as_mut().expect("acquired owner").last = last;
        Ok(())
    }

    pub(super) fn acquire(&self) -> Result<Engine<'_>> {
        let mut current = self
            .current
            .lock()
            .map_err(|_| anyhow::anyhow!("store lease poisoned"))?;
        if current.is_none() {
            let start = Instant::now();
            let signal = File::open(self.path.join(REQUEST))?;
            let mut owner = File::open(self.path.join(READY))?;
            // A waiting process holds a shared request lock. The current owner
            // detects this by trying (never waiting for) the exclusive lock.
            lock_until(start, WAIT, || signal.try_lock_shared())?;
            lock_until(start, WAIT, || owner.try_lock())?;
            drop(signal);
            self.check_path()?;
            // Recheck the locked marker after waiting for another process.
            let mut marker = Vec::new();
            owner.read_to_end(&mut marker)?;
            ensure!(
                Format::parse(&marker)? == self.format,
                "store format changed"
            );
            *current = Some(open(&self.path, false, self.format, Some(owner))?);
        }
        Ok(Engine(current))
    }

    fn yield_if_requested(&self) {
        let Some(signal) = &self.request else { return };
        let Ok(mut slot) = self.current.try_lock() else {
            return;
        };
        if slot.is_some() {
            match signal.try_lock() {
                Ok(()) => {
                    let _ = signal.unlock();
                }
                Err(TryLockError::WouldBlock) => *slot = None,
                Err(TryLockError::Error(_)) => (),
            }
        }
    }
}

#[test]
fn handoff_cannot_silently_switch_recovery_contracts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("store");
    let repo = crate::Repo::init(&path)?;
    // Hold the same gate as the monitor so the handoff is deterministic.
    {
        let _gate = repo.db.shared.writer.lock().unwrap();
        let signal = File::open(path.join(REQUEST))?;
        signal.try_lock_shared()?;
        let lease = &repo.db.shared.lease;
        lease.yield_if_requested();
        assert!(lease.current.lock().unwrap().is_none());
        fs::write(path.join(READY), super::LEGACY_MAGIC)?;
    }
    let err = repo.tip("work").unwrap_err();
    assert_eq!(err.root_cause().to_string(), "store format changed");
    Ok(())
}

// One monitor per process, irrespective of the number of repositories. Weak
// entries cannot keep repositories alive after a caller drops the last handle.
fn monitor() -> Result<()> {
    static START: OnceLock<std::io::Result<()>> = OnceLock::new();
    START
        .get_or_init(|| {
            thread::Builder::new()
                .name("tabula-handoff".into())
                .spawn(|| {
                    loop {
                        thread::sleep(Duration::from_millis(20));
                        let Ok(registry) = OPEN.lock() else { return };
                        // Upgrade only under the registry lock. No opener can
                        // observe the monitor as the last user of a fenced DB.
                        for store in registry.values() {
                            if let Some(shared) = store.upgrade()
                                && let Ok(_writer) = shared.writer.try_lock()
                            {
                                shared.lease.yield_if_requested();
                            }
                        }
                    }
                })
                .map(|_| ())
        })
        .as_ref()
        .map_err(|e| anyhow::anyhow!("cannot start store handoff: {e}"))?;
    Ok(())
}
