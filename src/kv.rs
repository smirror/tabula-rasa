//! One RocksDB per directory in this process, separate transactions per Repo.
//! A transaction owns the directory's writer gate from validation to WAL sync.
//! Its private overlay provides read-your-writes; dropping it aborts the batch.
use crate::{ErrorCode, error::failure};
use anyhow::{Context, Result, bail, ensure};
mod lease;
mod recovery;
#[cfg(test)]
mod tests;
use rocksdb::{Direction, IteratorMode, WriteBatch, WriteOptions, checkpoint::Checkpoint};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, TryLockError, Weak},
    time::{Duration, Instant},
};

mod logical;

const READY: &str = "TABULA";
const MAGIC: &[u8] = b"Tabula Rasa 3; pending-index; sync-wal\n";
const OFFLINE_MAGIC: &[u8] = b"Tabula Rasa 26; isolated-terminal; sync-wal\n";
pub(crate) const OFFLINE_VERSION: u64 = 26;
const LEGACY_MAGIC: &[u8] = b"Tabula Rasa 3; pending-index; sync-floor\n";
const WAIT: Duration = Duration::from_secs(15);

// The marker, never the presence/absence of a sidecar, fixes the recovery
// contract. An old store with a missing watermark must still fail closed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Wal,
    Offline,
    LegacyFloor,
}

impl Format {
    fn parse(marker: &[u8]) -> Result<Self> {
        match marker {
            MAGIC => Ok(Self::Wal),
            OFFLINE_MAGIC => Ok(Self::Offline),
            LEGACY_MAGIC => Ok(Self::LegacyFloor),
            _ => Err(failure(
                ErrorCode::UnsupportedFormat,
                "unsupported store format",
            )),
        }
    }
}

// Never replace even an empty directory created concurrently at the destination.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn publish_dir(src: &Path, dest: &Path) -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(src.as_os_str().as_bytes())?;
    let to = CString::new(dest.as_os_str().as_bytes())?;
    // SAFETY: both pointers are valid NUL-terminated paths for the duration of the call.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        // libc::renameat2 is not exposed on musl. Use the Linux syscall;
        // kernels without it fail closed rather than falling back to rename.
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn publish_dir(_: &Path, _: &Path) -> Result<()> {
    bail!("atomic no-replace directory publication unavailable")
}

pub(crate) fn publish(dest: &Path, create: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    publish_store(dest, false, create)
}

pub(crate) fn publish_store(
    dest: &Path,
    offline: bool,
    create: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    use std::io::Write;
    ensure!(dest.file_name().is_some(), "missing destination name");
    match dest.symlink_metadata() {
        Ok(_) => bail!("destination already exists: {}", dest.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = tempfile::Builder::new()
        .prefix(".tabula-build-")
        .tempdir_in(parent)?;
    let path = tmp.path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    create(path)?;
    fs::File::create_new(path.join(lease::REQUEST))?.sync_all()?;
    let mut ready = fs::File::create_new(path.join(READY))?;
    ready.write_all(if offline { OFFLINE_MAGIC } else { MAGIC })?;
    ready.sync_all()?;
    fs::File::open(path)?.sync_all()?;
    publish_dir(path, dest)?;
    // Ownership transferred. Do not run cleanup on a reused staging name.
    let _ = tmp.keep();
    fs::File::open(parent)?
        .sync_all()
        .context("published; parent sync failed, verify destination")?;
    Ok(())
}

struct Shared {
    lease: lease::Lease,
    writer: Mutex<()>,
}
static OPEN: LazyLock<Mutex<BTreeMap<PathBuf, Weak<Shared>>>> = LazyLock::new(Default::default);

// Every application handle participates in the same critical section as the
// monitor's Weak::upgrade. Otherwise the monitor can become the last owner and
// call rocksdb_close on its detached thread during C++ static destruction.
struct SharedHandle(Option<Arc<Shared>>);

impl Deref for SharedHandle {
    type Target = Shared;

    fn deref(&self) -> &Shared {
        self.0.as_deref().expect("live store handle")
    }
}

impl Drop for SharedHandle {
    fn drop(&mut self) {
        // Consume the strong reference under OPEN, but close the last engine
        // on this thread *outside* OPEN so unrelated stores can make progress.
        let registry = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let last = self.0.take().and_then(Arc::into_inner);
        drop(registry);
        drop(last);
    }
}

type Overlay = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
#[cfg(test)]
#[derive(Copy, Clone)]
enum SyncFault {
    Before,
    After,
    ExitAfterWal,
}
pub(crate) struct Db {
    shared: SharedHandle,
    pending: RefCell<Option<Overlay>>,
    changes: Cell<u64>,
    pub(crate) session: std::cell::OnceCell<Arc<crate::authority::Binding>>,
    #[cfg(test)]
    fault: RefCell<Option<(String, usize)>>,
    #[cfg(test)]
    fail_sync: Cell<Option<SyncFault>>,
    #[cfg(test)]
    no_wait: Cell<bool>,
}

// A fixed namespace followed by individually terminated UTF-8 components.
// Embedded zeroes are escaped, so a prefix never selects a partial component.
fn key(table: &str, parts: &[&str]) -> Vec<u8> {
    let mut buf = table.as_bytes().to_vec();
    buf.push(0);
    for part in parts {
        for b in part.bytes() {
            buf.push(b);
            if b == 0 {
                buf.push(255);
            }
        }
        buf.extend([0, 0]);
    }
    buf
}
fn decode(mut raw: &[u8]) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    while !raw.is_empty() {
        let mut bytes = Vec::new();
        loop {
            let i = raw
                .iter()
                .position(|&b| b == 0)
                .context("unterminated key")?;
            bytes.extend_from_slice(&raw[..i]);
            let tag = *raw.get(i + 1).context("short key")?;
            raw = &raw[i + 2..];
            match tag {
                0 => break,
                255 => bytes.push(0),
                _ => bail!("invalid key escape"),
            }
        }
        parts.push(String::from_utf8(bytes)?);
    }
    Ok(parts)
}

pub(crate) struct Transaction<'a> {
    db: &'a Db,
    _gate: MutexGuard<'a, ()>,
}
impl Deref for Transaction<'_> {
    type Target = Db;
    fn deref(&self) -> &Db {
        self.db
    }
}
impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        self.db.pending.take();
    }
}
impl Transaction<'_> {
    #[cfg(test)]
    pub(crate) fn rollback(self) -> Result<()> {
        drop(self);
        Ok(())
    }
    pub(crate) fn commit(self) -> Result<()> {
        let pending = self.pending.take().context("no transaction")?;
        if pending.is_empty() {
            return Ok(());
        }
        // Even an implicit single-object transaction must recheck the grant.
        // Read the durable policy (not this batch) while still holding the gate.
        if let Some(binding) = self.session.get() {
            let (current, _): (i64, String) = self.required("hub_policy", &["main"])?;
            ensure!(current == binding.revision, "hub policy changed");
        }
        let mut batch = WriteBatch::default();
        for (key, value) in pending {
            if let Some(value) = value {
                batch.put(key, value)
            } else {
                batch.delete(key)
            }
        }
        let mut options = WriteOptions::default();
        options.disable_wal(false);
        options.set_sync(true);
        self.shared.lease.check_path()?;
        let engine = self.shared.lease.acquire()?;
        let token = self.shared.lease.legacy_token(&engine, &mut batch)?;
        let write = || -> Result<u64> {
            let last = recovery::append(&engine, engine.last(), &mut batch)?;
            engine.write_opt(batch, &options)?;
            #[cfg(test)]
            tests::after_wal();
            Ok(last)
        };
        #[cfg(not(test))]
        let result = write();
        #[cfg(test)]
        let result = match self.fail_sync.take() {
            Some(SyncFault::Before) => Err(anyhow::anyhow!("injected I/O error before write")),
            Some(SyncFault::ExitAfterWal) => write().map(|_| std::process::exit(85)),
            Some(SyncFault::After) => {
                write().and_then(|_| Err(anyhow::anyhow!("injected I/O error after write")))
            }
            None => write(),
        };
        if let Err(e) = result.and_then(|last| self.shared.lease.acknowledge(&engine, token, last))
        {
            // The batch may have reached the WAL. No handle may acknowledge a
            // replay until the last handle closes and recovery succeeds.
            self.shared.lease.fence();
            return Err(e).context("uncertain WAL write; close all handles and reopen");
        }
        Ok(())
    }
}

impl Db {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        Self::connect(path, true, None)
    }
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_stage(path, false)
    }
    pub(crate) fn open_stage(path: &Path, offline: bool) -> Result<Self> {
        let db = Self::connect(path, false, None)?;
        db.check_format(offline)?;
        Ok(db)
    }
    pub(crate) fn storage_path(&self) -> &Path {
        &self.shared.lease.path
    }
    pub(crate) fn physical_generation(&self) -> Result<u64> {
        ensure!(!self.is_autocommit(), "expected writer gate");
        self.shared.lease.check_path()?;
        let engine = self.shared.lease.acquire()?;
        let path = self.storage_path();
        if self.offline() {
            let marker = path.join(READY);
            ensure!(
                marker.symlink_metadata()?.is_file() && fs::read(marker)? == OFFLINE_MAGIC,
                "offline marker changed"
            );
            ensure!(
                path.join(recovery::ACK).symlink_metadata()?.is_file(),
                "missing recovery witness"
            );
            let (ack, last) = recovery::check(path, &engine)?;
            ensure!(
                ack == Some(last) && last == engine.last(),
                "ambiguous recovery state"
            );
        }
        Ok(engine.last())
    }
    pub(crate) fn offline(&self) -> bool {
        self.shared.lease.format == Format::Offline
    }
    pub(crate) fn check_format(&self, offline: bool) -> Result<()> {
        ensure!(
            self.required::<u64>("meta", &["format"])? == if offline { OFFLINE_VERSION } else { 3 }
                && (!offline
                    || (!self.required::<bool>("meta", &["delivery"])?
                        && self.contains("offline_state", &["ledger"])?))
                && (offline || !self.contains("offline_state", &["ledger"])?),
            failure(ErrorCode::UnsupportedFormat, "unsupported store format")
        );
        Ok(())
    }
    pub(crate) fn published(path: &Path) -> Result<Self> {
        let meta = path.symlink_metadata().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                failure(
                    ErrorCode::NotFound,
                    format!("store not found: {}", path.display()),
                )
            } else {
                e.into()
            }
        })?;
        if meta.is_file() {
            return Err(failure(
                ErrorCode::UnsupportedFormat,
                "expected a RocksDB directory; migrate legacy v2 with tools/migrate_v2.py into a new path",
            ));
        }
        ensure!(
            meta.is_dir(),
            failure(ErrorCode::UnsupportedFormat, "unsupported store format")
        );
        let marker = fs::read(path.join(READY)).context("not a published store")?;
        let db = Self::connect(path, false, Some(Format::parse(&marker)?))?;
        db.check_format(db.offline())?;
        Ok(db)
    }
    fn connect(path: &Path, create: bool, published: Option<Format>) -> Result<Self> {
        let path = path.canonicalize()?;
        let make = || -> Result<Arc<Shared>> {
            Ok(Arc::new(Shared {
                lease: lease::Lease::new(&path, create, published)?,
                writer: Mutex::new(()),
            }))
        };
        let shared = if let Some(format) = published {
            let mut map = OPEN
                .lock()
                .map_err(|_| anyhow::anyhow!("store registry poisoned"))?;
            map.retain(|_, v| v.strong_count() != 0);
            if let Some(shared) = map.get(&path).and_then(Weak::upgrade) {
                ensure!(shared.lease.format == format, "store format changed");
                shared
            } else {
                let shared = make()?;
                map.insert(path, Arc::downgrade(&shared));
                shared
            }
        } else {
            make()?
        };
        let db = Self {
            shared: SharedHandle(Some(shared)),
            pending: RefCell::default(),
            changes: Cell::default(),
            session: std::cell::OnceCell::new(),
            #[cfg(test)]
            fault: RefCell::default(),
            #[cfg(test)]
            fail_sync: Cell::default(),
            #[cfg(test)]
            no_wait: Cell::default(),
        };
        db.healthy()?;
        db.shared.lease.check_path()?;
        Ok(db)
    }
    fn healthy(&self) -> Result<()> {
        self.shared.lease.healthy()
    }
    pub(crate) fn total_changes(&self) -> u64 {
        self.changes.get()
    }
    pub(crate) fn is_autocommit(&self) -> bool {
        self.pending.borrow().is_none()
    }
    pub(crate) fn transaction(&self) -> Result<Transaction<'_>> {
        ensure!(self.is_autocommit(), "nested transaction");
        let start = Instant::now();
        let gate = loop {
            match self.shared.writer.try_lock() {
                Ok(gate) => break gate,
                Err(TryLockError::Poisoned(_)) => bail!("writer poisoned"),
                Err(TryLockError::WouldBlock) => {
                    #[cfg(test)]
                    if self.no_wait.get() {
                        return Err(failure(ErrorCode::Busy, "store busy"));
                    }
                    ensure!(
                        start.elapsed() < WAIT,
                        failure(ErrorCode::Busy, "store busy")
                    );
                    std::thread::sleep(Duration::from_micros(250));
                }
            }
        };
        self.healthy()?;
        self.shared.lease.check_path()?;
        self.pending.replace(Some(BTreeMap::new()));
        Ok(Transaction {
            db: self,
            _gate: gate,
        })
    }
    pub(crate) fn unchecked_transaction(&self) -> Result<Transaction<'_>> {
        self.transaction()
    }
    fn atomic<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.is_autocommit() {
            return f();
        }
        let tx = self.transaction()?;
        let result = f()?;
        tx.commit()?;
        Ok(result)
    }
    #[cfg(test)]
    pub(crate) fn refuse_contention(&self) {
        self.no_wait.set(true)
    }
    #[cfg(test)]
    pub(crate) fn fail_after(&self, table: &str, n: usize) {
        self.fault.replace(Some((table.into(), n)));
    }
    #[cfg(test)]
    pub(crate) fn fail_next(&self, table: &str) {
        self.fail_after(table, 0)
    }
    fn set(&self, k: Vec<u8>, v: Option<Vec<u8>>) -> Result<()> {
        #[cfg(test)]
        {
            let mut fault = self.fault.borrow_mut();
            if let Some((table, n)) = fault.as_mut()
                && k.starts_with(&key(table, &[]))
            {
                if *n == 0 {
                    *fault = None;
                    bail!("injected write failure")
                }
                *n -= 1;
            }
        }
        self.pending
            .borrow_mut()
            .as_mut()
            .context("missing transaction")?
            .insert(k, v);
        self.changes.set(self.changes.get() + 1);
        Ok(())
    }
    fn read(&self, k: &[u8]) -> Result<Option<Vec<u8>>> {
        self.healthy()?;
        if let Some(v) = self.pending.borrow().as_ref().and_then(|p| p.get(k)) {
            return Ok(v.clone());
        }
        let value = self.shared.lease.acquire()?.read(|view| view.get(k))?;
        self.healthy()?;
        Ok(value)
    }
    pub(crate) fn contains(&self, table: &str, parts: &[&str]) -> Result<bool> {
        let k = key(table, parts);
        self.healthy()?;
        if let Some(v) = self.pending.borrow().as_ref().and_then(|p| p.get(&k)) {
            return Ok(v.is_some());
        }
        let present = self
            .shared
            .lease
            .acquire()?
            .read(|view| view.get_pinned(k).map(|v| v.is_some()))?;
        self.healthy()?;
        Ok(present)
    }
    pub(crate) fn get<T: DeserializeOwned>(
        &self,
        table: &str,
        parts: &[&str],
    ) -> Result<Option<T>> {
        self.read(&key(table, parts))?
            .map(|v| serde_json::from_slice(&v))
            .transpose()
            .with_context(|| format!("invalid {table} value"))
    }
    pub(crate) fn required<T: DeserializeOwned>(&self, table: &str, parts: &[&str]) -> Result<T> {
        self.get(table, parts)?
            .with_context(|| format!("missing {table} entry"))
    }
    pub(crate) fn put<T: Serialize + ?Sized>(
        &self,
        table: &str,
        parts: &[&str],
        value: &T,
    ) -> Result<()> {
        self.atomic(|| self.set(key(table, parts), Some(serde_json::to_vec(value)?)))
    }
    pub(crate) fn insert<T: Serialize + ?Sized>(
        &self,
        table: &str,
        parts: &[&str],
        value: &T,
    ) -> Result<()> {
        self.atomic(|| {
            ensure!(!self.contains(table, parts)?, "duplicate {table} entry");
            self.put(table, parts, value)
        })
    }
    pub(crate) fn delete(&self, table: &str, parts: &[&str]) -> Result<bool> {
        self.atomic(|| {
            if !self.contains(table, parts)? {
                return Ok(false);
            }
            self.set(key(table, parts), None)?;
            Ok(true)
        })
    }
    // Overlay entries supersede the snapshot, including deletions. Merge in
    // byte order without materializing blob contents for scans or GC tokens.
    fn visit(&self, prefix: &[u8], mut f: impl FnMut(&[u8], &[u8]) -> Result<()>) -> Result<()> {
        self.healthy()?;
        let pending = self.pending.borrow();
        let mut changes = pending
            .iter()
            .flat_map(|m| m.range(prefix.to_vec()..))
            .take_while(|(k, _)| k.starts_with(prefix))
            .peekable();
        let engine = self.shared.lease.acquire()?;
        engine.read(|view| -> Result<()> {
            for item in view.iterator(IteratorMode::From(prefix, Direction::Forward)) {
                let (k, v) = item?;
                if !k.starts_with(prefix) {
                    break;
                }
                while changes
                    .peek()
                    .is_some_and(|(a, _)| a.as_slice() < k.as_ref())
                {
                    if let Some((a, Some(b))) = changes.next() {
                        f(a, b)?
                    }
                }
                if changes
                    .peek()
                    .is_some_and(|(a, _)| a.as_slice() == k.as_ref())
                {
                    continue;
                }
                f(&k, &v)?;
            }
            Ok(())
        })?;
        for (k, v) in changes {
            if let Some(v) = v {
                f(k, v)?
            }
        }
        self.healthy()
    }
    pub(crate) fn scan<T: DeserializeOwned>(
        &self,
        table: &str,
        parts: &[&str],
    ) -> Result<Vec<(Vec<String>, T)>> {
        let mut out = Vec::new();
        self.visit(&key(table, parts), |k, v| {
            out.push((decode(&k[table.len() + 1..])?, serde_json::from_slice(v)?));
            Ok(())
        })?;
        Ok(out)
    }
    pub(crate) fn state_digest(&self) -> Result<String> {
        let mut hash = Sha256::new();
        self.visit(&[], |k, v| {
            if k == lease::CLOCK || recovery::private(k) {
                return Ok(());
            }
            for data in [k, v] {
                hash.update((data.len() as u64).to_le_bytes());
                hash.update(data);
            }
            Ok(())
        })?;
        Ok(format!("{:x}", hash.finalize()))
    }
    pub(crate) fn object(&self, id: &str) -> Result<Option<(String, Vec<u8>)>> {
        let Some(mut raw) = self.read(&key("objects", &[id]))? else {
            return Ok(None);
        };
        let end = raw.iter().position(|b| *b == 0).context("invalid object")?;
        let kind = std::str::from_utf8(&raw[..end])?.to_owned();
        raw.drain(..=end);
        Ok(Some((kind, raw)))
    }
    pub(crate) fn object_ids(&self, kind: Option<&str>) -> Result<Vec<String>> {
        let mut out = vec![];
        let table = if kind == Some("rewrite") {
            "rewrites"
        } else {
            "objects"
        };
        self.visit(&key(table, &[]), |k, v| {
            if table == "rewrites"
                || kind.is_none_or(|s| v.split(|b| *b == 0).next() == Some(s.as_bytes()))
            {
                let mut parts = decode(&k[table.len() + 1..])?;
                ensure!(parts.len() == 1, "invalid object key");
                out.push(parts.pop().unwrap());
            }
            Ok(())
        })?;
        Ok(out)
    }
    /// Run `on_insert` only for a new object, in the same write transaction.
    pub(crate) fn insert_object(
        &self,
        id: &str,
        kind: &str,
        data: &[u8],
        on_insert: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        self.atomic(|| {
            if self.offline() && self.contains("offline_objects", &[id])? {
                self.put("offline_promoted", &[id], &true)?;
            }
            if self.contains("objects", &[id])? {
                return Ok(false);
            }
            ensure!(!kind.contains('\0'), "invalid kind");
            self.set(
                key("objects", &[id]),
                Some([kind.as_bytes(), b"\0", data].concat()),
            )?;
            let n = self.required::<i64>("meta", &["bound"])?;
            self.put(
                "meta",
                &["bound"],
                &n.checked_add(1).context("object bound overflow")?,
            )?;
            if kind == "rewrite" {
                self.put("rewrites", &[id], &true)?;
            }
            on_insert()?;
            Ok(true)
        })
    }
    pub(crate) fn remove_object(&self, id: &str) -> Result<bool> {
        self.atomic(|| {
            if !self.delete("objects", &[id])? {
                return Ok(false);
            }
            self.delete("rewrites", &[id])?;
            let epoch = self.required::<i64>("meta", &["epoch"])?;
            self.put(
                "meta",
                &["epoch"],
                &epoch.checked_add(1).context("epoch overflow")?,
            )?;
            Ok(true)
        })
    }
    #[cfg(test)]
    pub(crate) fn replace_object(&self, id: &str, kind: &str, data: &[u8]) -> Result<()> {
        self.atomic(|| {
            self.remove_object(id)?;
            self.insert_object(id, kind, data, || Ok(()))?;
            Ok(())
        })
    }
    pub(crate) fn checkpoint(&self, path: &Path) -> Result<()> {
        let _tx = self.transaction()?;
        let offline = self.offline();
        self.check_format(offline)?;
        publish_store(path, offline, |stage| {
            let copy = stage.join("checkpoint");
            let engine = self.shared.lease.acquire()?;
            Checkpoint::new(&*engine)?.create_checkpoint(&copy)?;
            for file in fs::read_dir(&copy)? {
                let file = file?;
                fs::rename(file.path(), stage.join(file.file_name()))?;
            }
            // The DB checkpoint contains the receipt ring but not our sidecar.
            // Use the source owner's last acknowledged value, not a value
            // inferred from the copy. Check it before atomic publication.
            fs::remove_dir(copy)?;
            lease::persist_number(stage, recovery::ACK, engine.last())?;
            let staged = Db::open_stage(stage, offline)?;
            ensure!(
                staged.shared.lease.acquire()?.last() == engine.last(),
                "checkpoint receipt mismatch"
            );
            Ok(())
        })
    }
}
