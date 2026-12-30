//! RocksDB has one read/write owner per directory. Keep it hot locally, but
//! yield between transactions to another CLI process (e.g. policy revocation
//! while a hub worker waits on TLS or a checker). Locks carry no user data
//! and disappear on process death. Never steal an active transaction.
use super::{OPEN, READY, WAIT};
use anyhow::{Context, Result, bail, ensure};
use rocksdb::{DB, Options};
use std::{
    fs::{self, File, TryLockError},
    io::Write,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    thread,
    time::{Duration, Instant},
};

pub(super) const REQUEST: &str = "TABULA-REQUEST";
// Private engine bookkeeping, not part of the logical repository digest.
pub(super) const CLOCK: &[u8] = b"\0batch";
const WATERMARK: &str = "TABULA-SYNC";

// AbsoluteConsistency catches damaged records but cannot distinguish clean
// EOF from an active WAL truncated at a complete batch boundary. Keep an
// independent, atomically replaced lower bound on acknowledged batches.
pub(super) fn persist_floor(path: &Path, batch: u64) -> Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix(".tabula-sync-")
        .tempfile_in(path)?;
    file.write_all(&batch.to_be_bytes())?;
    file.write_all(&(!batch).to_be_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path.join(WATERMARK))?;
    File::open(path)?.sync_all()?;
    Ok(())
}

pub(super) fn clock(db: &DB) -> Result<u64> {
    let bytes = db.get(CLOCK)?.context("missing batch counter")?;
    Ok(u64::from_be_bytes(bytes.as_slice().try_into()?))
}

fn check_floor(path: &Path, db: &DB) -> Result<()> {
    let bytes = fs::read(path.join(WATERMARK)).context("missing sync watermark")?;
    ensure!(bytes.len() == 16, "invalid sync watermark");
    let floor = u64::from_be_bytes(bytes[..8].try_into()?);
    ensure!(
        floor != 0 && !floor == u64::from_be_bytes(bytes[8..].try_into()?),
        "invalid sync watermark"
    );
    let recovered = clock(db)?;
    ensure!(recovered >= floor, "WAL recovery lost acknowledged batches");
    // A crash or uncertain I/O result after WAL sync but before updating the
    // floor may leave the DB ahead. Fence that result before serving replays.
    if recovered > floor {
        persist_floor(path, recovered)?;
    } else {
        // The prior owner may have failed after rename but before dir sync.
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

struct Owner {
    // Drop RocksDB (including its LOCK) before releasing the ownership lock.
    db: DB,
    _owner: Option<File>,
}

pub(super) struct Lease {
    path: PathBuf,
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

fn open(path: &Path, create: bool) -> Result<DB> {
    let mut options = Options::default();
    options.create_if_missing(create);
    options.set_error_if_exists(create);
    options.set_use_fsync(true);
    // The default point-in-time policy can silently discard later receipts
    // and revocations. A damaged log must prevent the store from opening.
    options.set_wal_recovery_mode(rocksdb::DBRecoveryMode::AbsoluteConsistency);
    options.set_track_and_verify_wals_in_manifest(true);
    options.set_max_open_files(256);
    let db = DB::open(&options, path)?;
    db.flush_wal(true)?;
    if !create {
        check_floor(path, &db)?;
    }
    Ok(db)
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
            Err(TryLockError::WouldBlock) => bail!("store busy"),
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
    pub(super) fn new(path: &Path, create: bool, published: bool) -> Result<Self> {
        // A private staging DB is never handed to another process.
        let (request, current) = if published {
            monitor()?;
            (Some(File::open(path.join(REQUEST))?), None)
        } else {
            (
                None,
                Some(Owner {
                    db: open(path, create)?,
                    _owner: None,
                }),
            )
        };
        Ok(Self {
            path: path.to_owned(),
            request,
            current: Mutex::new(current),
        })
    }

    pub(super) fn acknowledge(&self, batch: u64) -> Result<()> {
        self.check_path()?;
        persist_floor(&self.path, batch)
    }

    pub(super) fn acquire(&self) -> Result<Engine<'_>> {
        let mut current = self
            .current
            .lock()
            .map_err(|_| anyhow::anyhow!("store lease poisoned"))?;
        if current.is_none() {
            let start = Instant::now();
            let signal = File::open(self.path.join(REQUEST))?;
            let owner = File::open(self.path.join(READY))?;
            // A waiting process holds a shared request lock. The current owner
            // detects this by trying (never waiting for) the exclusive lock.
            lock_until(start, WAIT, || signal.try_lock_shared())?;
            lock_until(start, WAIT, || owner.try_lock())?;
            drop(signal);
            self.check_path()?;
            *current = Some(Owner {
                db: open(&self.path, false)?,
                _owner: Some(owner),
            });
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
