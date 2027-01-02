use super::*;
use crate::{Change, File, Repo};

mod durability;
mod visibility;
pub(super) use visibility::after_wal;

#[cfg(target_os = "macos")]
#[test]
fn ordinary_ack_fsync_propagates_os_errors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ack = tempfile::tempfile_in(dir.path())?;
    lease::sync_ack(&ack)?;
    lease::sync_ack(&fs::File::open(dir.path())?)?;
    let (socket, _peer) = std::os::unix::net::UnixStream::pair()?;
    let fd: std::os::fd::OwnedFd = socket.into();
    let err = lease::sync_ack(&fs::File::from(fd)).unwrap_err();
    assert!(err.raw_os_error().is_some());
    Ok(())
}

#[test]
fn ambiguous_sync_fences_all_handles_and_replay_recovers_once() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let repo = Repo::init(&path)?;
    let other = Repo::open(&path)?;
    let file = File::plain(b"atomic".to_vec());
    let plan = repo.confirm("work", vec![Change::Put("x".into(), file.clone())])?;
    let record = |r: &Repo| r.record(&plan, &[], "same", "once", |_| Ok(file.clone()));
    // Exercise the same error path for either possible outcome of a failed
    // synchronous write. No retry may succeed through a stale handle.
    let before = repo.db.state_digest()?;
    repo.db.fail_sync.set(Some(SyncFault::Before));
    assert!(record(&repo).unwrap_err().to_string().contains("uncertain"));
    assert!(other.tip("work").is_err());
    drop(other);
    drop(repo);
    let repo = Repo::open(&path)?;
    let other = Repo::open(&path)?;
    assert_eq!(repo.db.state_digest()?, before);
    repo.db.fail_sync.set(Some(SyncFault::After));
    assert!(record(&repo).unwrap_err().to_string().contains("uncertain"));
    assert!(other.tip("work").is_err());
    assert!(record(&other).is_err());
    assert!(Repo::open(&path).is_err());
    drop(other);
    drop(repo);
    let reopened = Repo::open(&path)?;
    assert_eq!(reopened.tip("work")?.generation, 1);
    let tip = record(&reopened)?;
    assert_eq!(tip.generation, 1);
    assert_eq!(tip, reopened.tip("work")?);
    assert_eq!(tip, record(&reopened)?);
    assert_eq!(file, reopened.read(&tip.head, "x")?);
    assert_eq!(
        reopened
            .db
            .scan::<(String, String)>("operations", &[])?
            .len(),
        1
    );
    Ok(())
}

#[test]
fn conflicting_writers_share_one_generation_and_one_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let repo = Repo::init(&path)?;
    let gate = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let jobs = ["a", "b"].map(|name| {
            let path = &path;
            let gate = &gate;
            scope.spawn(move || {
                let r = Repo::open(path).unwrap();
                let f = File::plain(name.as_bytes().to_vec());
                let p = r
                    .confirm("work", vec![Change::Put("x".into(), f.clone())])
                    .unwrap();
                gate.wait();
                r.record(&p, &[], name, name, |_| Ok(f.clone()))
            })
        });
        jobs.map(|job| job.join().unwrap())
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(repo.tip("work")?.generation, 1);
    assert_eq!(
        repo.db.scan::<(String, String)>("operations", &[])?.len(),
        1
    );
    Ok(())
}

#[test]
fn pre_index_prototype_is_not_a_published_format() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    r.submit("main", &r.tip("work")?.head, "waiting", &[])?;
    drop(r);
    fs::write(path.join(READY), b"Tabula Rasa 3\n")?;
    let error = Repo::open(&path).err().context("prototype accepted")?;
    assert!(error.to_string().contains("unsupported store format"));
    Ok(())
}

fn assert_wal_format(path: &Path) -> Result<()> {
    assert_eq!(fs::read(path.join(READY))?, MAGIC);
    for entry in fs::read_dir(path)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("TABULA") {
            assert!(
                name == READY || name == lease::REQUEST || name == recovery::ACK,
                "unexpected marker: {name}"
            );
        }
    }
    Ok(())
}

#[test]
fn default_writes_and_checkpoint_need_no_sync_floor_or_clock() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let copy = tmp.path().join("copy");
    let repo = Repo::init(&path)?;
    let tip = repo.branch("saved", &repo.tip("main")?.head)?;
    repo.checkpoint(&copy)?;
    drop(repo);
    for dir in [&path, &copy] {
        let reopened = Repo::open(dir)?;
        assert_wal_format(dir)?;
        assert_eq!(reopened.tip("saved")?, tip);
        assert_eq!(reopened.db.read(lease::CLOCK)?, None);
    }
    Ok(())
}

fn init_legacy(path: &Path) -> Result<()> {
    // Use the existing lease instead of racing a second raw DB::open
    // against the handoff monitor's last reference.
    let repo = Repo::init(path)?;
    let batch = 1u64;
    let mut options = WriteOptions::default();
    options.set_sync(true);
    // Construct the pre-enrollment on-disk layout (no P21 receipt keys).
    {
        let db = repo.db.shared.lease.acquire()?;
        let mut writes = WriteBatch::default();
        for entry in db.iterator(IteratorMode::Start) {
            let (key, _) = entry?;
            if recovery::private(&key) {
                writes.delete(key);
            }
        }
        writes.put(lease::CLOCK, batch.to_be_bytes());
        db.write_opt(writes, &options)?;
    }
    drop(repo);
    fs::remove_file(path.join(recovery::ACK))?;
    lease::persist_floor(path, batch)?;
    fs::write(path.join(READY), LEGACY_MAGIC)?;
    Ok(())
}

#[test]
fn legacy_floor_advances_on_write_and_recovers_after_sync_gap() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    init_legacy(&path)?;
    let floor = path.join("TABULA-SYNC");
    let initial = fs::read(&floor)?;
    let repo = Repo::open(&path)?;
    let head = repo.tip("main")?.head;
    repo.branch("first", &head)?;
    let acknowledged = fs::read(&floor)?;
    assert_ne!(acknowledged, initial);
    repo.db.fail_sync.set(Some(SyncFault::After));
    assert!(
        repo.branch("second", &head)
            .unwrap_err()
            .to_string()
            .contains("uncertain")
    );
    drop(repo);
    assert_eq!(fs::read(&floor)?, acknowledged);
    let reopened = Repo::open(&path)?;
    assert_eq!(reopened.tip("second")?.head, head);
    assert_ne!(fs::read(&floor)?, acknowledged);
    Ok(())
}

#[test]
fn legacy_store_refuses_tampered_or_missing_floor() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    init_legacy(&path)?;
    let floor = path.join("TABULA-SYNC");
    let mut bytes = fs::read(&floor)?;
    bytes[15] ^= 1;
    fs::write(&floor, bytes)?;
    assert!(Repo::open(&path).is_err());
    fs::remove_file(floor)?;
    assert!(Repo::open(&path).is_err());
    Ok(())
}

#[test]
fn legacy_checkpoint_uses_wal_only_without_changing_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let copy = tmp.path().join("copy");
    init_legacy(&path)?;
    let repo = Repo::open(&path)?;
    let floor = fs::read(path.join("TABULA-SYNC"))?;
    repo.checkpoint(&copy)?;
    let checkpoint = Repo::open(&copy)?;
    assert_eq!(checkpoint.db.state_digest()?, repo.db.state_digest()?);
    let clock = checkpoint.db.read(lease::CLOCK)?;
    checkpoint.branch("new", &checkpoint.tip("main")?.head)?;
    assert_eq!(checkpoint.db.read(lease::CLOCK)?, clock);
    assert_wal_format(&copy)?;
    assert_eq!(fs::read(path.join(READY))?, LEGACY_MAGIC);
    assert_eq!(fs::read(path.join("TABULA-SYNC"))?, floor);
    Ok(())
}

fn active_wal(path: &Path) -> Result<std::path::PathBuf> {
    fs::read_dir(path)?
        .filter_map(|f| f.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .max()
        .context("no active log")
}

#[test]
fn incomplete_wal_tail_recovers_the_last_complete_batch_and_replays_once() -> Result<()> {
    // Stop both between WAL blocks and partway through a physical fragment.
    const BLOCK: u64 = 32 * 1024;
    for (format, cut) in [
        (Format::Wal, 4 * BLOCK),
        (Format::Wal, 4 * BLOCK + 123),
        (Format::Offline, 4 * BLOCK + 123),
        (Format::LegacyFloor, 4 * BLOCK),
    ] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("db");
        let repo = match format {
            Format::Wal => Repo::init(&path)?,
            Format::Offline => Repo::init_offline(&path)?,
            Format::LegacyFloor => {
                init_legacy(&path)?;
                Repo::open(&path)?
            }
        };
        let record = |r: &Repo, base: &crate::Tip, request: &str, file: &File<Vec<u8>>| {
            r.record_fast(
                "work",
                base,
                vec![Change::Put("x".into(), file.clone())],
                request,
                "record",
                |_| Ok(file.clone()),
            )
        };
        let original = repo.tip("work")?;
        let small = File::plain(b"acknowledged".to_vec());
        let first = record(&repo, &original, "one", &small)?;
        let before = repo.db.state_digest()?;
        let wal = active_wal(&path)?;
        // Do not acknowledge the fragmented batch or advance the legacy floor.
        assert!((1..cut).contains(&fs::metadata(&wal)?.len()));
        let large = File::plain(vec![7; 256 * 1024]);
        repo.db.fail_sync.set(Some(SyncFault::After));
        let error = record(&repo, &first, "two", &large).unwrap_err();
        assert!(error.to_string().contains("uncertain"));
        drop(repo);
        assert!(fs::metadata(&wal)?.len() > cut);
        fs::OpenOptions::new().write(true).open(wal)?.set_len(cut)?;

        if format == Format::LegacyFloor {
            let err = Repo::open(&path)
                .err()
                .context("accepted torn legacy WAL")?;
            assert!(err.to_string().contains("Corruption"), "{err:#}");
            continue;
        }
        let recovered = Repo::open(&path)?;
        assert_eq!(recovered.db.state_digest()?, before);
        assert_eq!(record(&recovered, &original, "one", &small)?, first);
        let second = record(&recovered, &first, "two", &large)?;
        assert_eq!(second.generation, first.generation + 1);
        drop(recovered);
        let reopened = Repo::open(&path)?;
        assert_eq!(record(&reopened, &first, "two", &large)?, second);
        assert_eq!(reopened.tip("work")?, second);
        assert_eq!(reopened.read(&first.head, "x")?, small);
        assert_eq!(reopened.read(&second.head, "x")?, large);
    }
    Ok(())
}

#[test]
fn legacy_complete_batch_truncation_cannot_hide_acknowledged_writes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    init_legacy(&path)?;
    let r = Repo::open(&path)?;
    let head = r.tip("main")?.head;
    r.branch("earlier", &head)?;
    let log = active_wal(&path)?;
    let boundary = fs::metadata(&log)?.len();
    assert!(boundary > 0);
    r.branch("later", &head)?;
    drop(r);
    assert!(fs::metadata(&log)?.len() > boundary);
    fs::OpenOptions::new()
        .write(true)
        .open(log)?
        .set_len(boundary)?;
    for _ in 0..2 {
        let error = Repo::open(&path)
            .err()
            .context("truncated WAL was accepted")?;
        assert!(
            error.to_string().contains("lost acknowledged batches"),
            "{error:#}"
        );
    }
    Ok(())
}

#[test]
fn damaged_wal_cannot_reopen_at_an_earlier_generation() -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    let head = r.tip("main")?.head;
    r.branch("earlier", &head)?;
    r.branch("later", &head)?;
    drop(r);
    let mut logs = Vec::new();
    for item in fs::read_dir(&path)? {
        let entry = item?;
        if entry.path().extension().is_some_and(|ext| ext == "log") && entry.metadata()?.len() > 8 {
            logs.push(entry.path());
        }
    }
    logs.sort();
    let mut log = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(logs.last().context("expected a WAL")?)?;
    let mut b = [0];
    log.seek(SeekFrom::End(-1))?;
    log.read_exact(&mut b)?;
    log.seek(SeekFrom::End(-1))?;
    log.write_all(&[b[0] ^ 1])?;
    log.sync_all()?;
    drop(log);
    assert!(Repo::open(&path).is_err(), "corrupt WAL silently accepted");
    Ok(())
}

#[test]
fn replaced_directory_cannot_reuse_a_cached_handle() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let other = tmp.path().join("other");
    let a = Repo::init(&path)?;
    let b_actor = Repo::init(&other)?.actor;
    let moved = tmp.path().join("moved");
    fs::rename(&path, &moved)?;
    fs::rename(&other, &path)?;
    assert!(Repo::open(&path).is_err());
    assert!(a.write().is_err());
    // Restore the live DB path before closing the engine.
    fs::rename(&path, &other)?;
    fs::rename(&moved, &path)?;
    drop(a);
    assert_eq!(Repo::open(&other)?.actor, b_actor);
    Ok(())
}

#[test]
fn metadata_scans_include_pending_changes_and_never_leak_them() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let repo = Repo::init(&path)?;
    let other = Repo::open(&path)?;
    let db = &repo.db;
    for k in ["a", "b", "c"] {
        db.put("fixture", &["a", k], &0)?;
    }
    let before = db.state_digest()?;
    let tx = repo.write()?;
    tx.delete("fixture", &["a", "a"])?;
    tx.put("fixture", &["a", "b"], &1)?;
    tx.put("fixture", &["a", "b\0"], &2)?;
    tx.put("fixture", &["a\0", "b"], &3)?;
    let scan = tx.scan::<i64>("fixture", &["a"])?;
    assert_eq!(scan.iter().map(|(_, v)| *v).collect::<Vec<_>>(), [1, 2, 0]);
    assert_eq!(scan[1].0, ["a", "b\0"]);
    assert_eq!(before, other.db.state_digest()?);
    let after = db.state_digest()?;
    assert_ne!(before, after);
    tx.commit()?;
    assert_eq!(after, other.db.state_digest()?);
    Ok(())
}

#[test]
fn failed_staging_and_concurrent_destination_are_never_published() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dest = tmp.path().join("db");
    let result = publish(&dest, |stage| {
        fs::write(stage.join("incomplete"), b"data")?;
        bail!("failure during verification")
    });
    assert!(result.is_err());
    assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
    let result = publish(&dest, |_| {
        fs::create_dir(&dest)?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read_dir(&dest)?.count(), 0);
    assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    Ok(())
}
