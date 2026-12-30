use super::*;
use crate::{Change, File, Repo};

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
