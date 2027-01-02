use super::*;
use std::{sync::mpsc, thread, time::Duration};

thread_local! {
    static AT_WAL: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(in crate::kv) fn after_wal() {
    if let Some(f) = AT_WAL.take() {
        f();
    }
}

#[test]
fn readers_see_only_the_last_ack_during_sync_and_fence_after_failure() -> Result<()> {
    for fail in [false, true] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("db");
        let a = Repo::init(&path)?;
        let b = Repo::open(&path)?;
        let writer = Repo::open(&path)?;
        a.db.put("pair", &["one"], &1)?;
        let (entered, at_wal) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let handle = thread::spawn(move || -> Result<()> {
            let tx = writer.write()?;
            tx.delete("pair", &["one"])?;
            tx.put("pair", &["two"], &2)?;
            if fail {
                writer.db.fail_sync.set(Some(SyncFault::After));
            }
            AT_WAL.set(Some(Box::new(move || {
                entered.send(()).unwrap();
                paused.recv_timeout(Duration::from_secs(5)).unwrap();
            })));
            tx.commit()
        });
        at_wal.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(a.db.required::<u64>("pair", &["one"])?, 1);
        assert!(!a.db.contains("pair", &["two"])?);
        assert_eq!(
            b.db.scan::<u64>("pair", &[])?,
            [(vec!["one".to_string()], 1)]
        );
        resume.send(())?;
        assert_eq!(handle.join().unwrap().is_err(), fail);
        if fail {
            assert!(a.db.get::<u64>("pair", &["one"]).is_err());
            assert!(b.db.scan::<u64>("pair", &[]).is_err());
        } else {
            assert!(!a.db.contains("pair", &["one"])?);
            assert_eq!(b.db.required::<u64>("pair", &["two"])?, 2);
        }
        drop((a, b));
        let reopened = Repo::open(path)?;
        assert_eq!(
            reopened.db.scan::<u64>("pair", &[])?,
            [(vec!["two".to_string()], 2)]
        );
    }
    Ok(())
}

#[test]
fn active_scan_keeps_one_version_without_delaying_reader_or_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let reader = Repo::init(&path)?;
    let writer = Repo::open(&path)?;
    let point = Repo::open(&path)?;
    reader.db.put("pair", &["a"], &1)?;
    reader.db.put("pair", &["b"], &1)?;
    let (entered, scanning) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let scan = thread::spawn(move || -> Result<_> {
        let mut values = Vec::new();
        reader.db.visit(&key("pair", &[]), |_, value| {
            if values.is_empty() {
                entered.send(())?;
                paused.recv_timeout(Duration::from_secs(5))?;
            }
            values.push(serde_json::from_slice::<i64>(value)?);
            Ok(())
        })?;
        Ok(values)
    });
    scanning.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(point.db.required::<i64>("pair", &["b"])?, 1);
    let tx = writer.write()?;
    tx.put("pair", &["a"], &2)?;
    tx.put("pair", &["b"], &2)?;
    tx.commit()?;
    assert_eq!(point.db.required::<i64>("pair", &["b"])?, 2);
    resume.send(())?;
    assert_eq!(scan.join().unwrap()?, [1, 1]);
    Ok(())
}

#[test]
fn failed_ack_replacement_fences_store_and_recovers_first_sender() -> Result<()> {
    use crate::hub::{Member, Policy, Session};
    use crate::store::{COMMIT, digest};

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let archive = tmp.path().join("backup");
    let local = Repo::init(&path)?;
    let member = |leaf: &str| Member {
        leaves: vec![leaf.repeat(64)],
        grants: vec!["read".into(), "submit".into()],
    };
    local.set_policy(&Policy {
        rule: crate::Rule::nonempty("check"),
        members: [("alice".into(), member("a")), ("bob".into(), member("b"))].into(),
    })?;
    let alice = Repo::open(&path)?;
    Session::open(&alice, &"a".repeat(64))?;
    let head = local.tip("main")?.head;
    let mut commit = local.commit(&head)?;
    commit.parents.push(head);
    commit.message = "first delivery".into();
    let id = digest(COMMIT, &serde_json::to_vec(&commit)?);
    let ack = path.join(recovery::ACK);
    let prior = fs::read(&ack)?;
    let target = ack.clone();
    AT_WAL.set(Some(Box::new(move || {
        // A regular file cannot be renamed over this directory.
        fs::remove_file(&target).unwrap();
        fs::create_dir(target).unwrap();
    })));
    let err = alice.put_series_commit(&commit, "hub/alice").unwrap_err();
    assert!(err.to_string().contains("uncertain"), "{err:#}");
    assert!(err.is::<tempfile::PersistError>(), "{err:#}");
    for repo in [&alice, &local] {
        assert!(repo.tip("main").unwrap_err().to_string().contains("fenced"));
        let err = repo.put(crate::store::BLOB, b"new write").unwrap_err();
        assert!(err.to_string().contains("fenced"), "{err:#}");
    }
    let err = local.backup(&archive).unwrap_err();
    assert!(err.to_string().contains("fenced"), "{err:#}");
    assert!(!archive.exists());
    let err = Repo::open(&path).err().expect("opened fenced store");
    assert!(err.to_string().contains("fenced"), "{err:#}");
    drop((alice, local));

    fs::remove_dir(&ack)?;
    let mut corrupt = prior.clone();
    corrupt[8] ^= 1;
    fs::write(&ack, &corrupt)?;
    let err = Repo::open(&path).err().expect("corrupt ACK accepted");
    assert!(
        format!("{err:#}").contains("invalid recovery watermark"),
        "{err:#}"
    );
    assert_eq!(fs::read(&ack)?, corrupt);

    // Undo only the test's witness damage. The intact WAL is one batch ahead.
    fs::write(&ack, &prior)?;
    let recovered = Repo::open(&path)?;
    let next = u64::from_be_bytes(prior[..8].try_into()?) + 1;
    assert_eq!(
        fs::read(&ack)?,
        [next.to_be_bytes(), (!next).to_be_bytes()].concat()
    );
    let check = |repo: &Repo| -> Result<()> {
        assert_eq!(repo.commit(&id)?, commit);
        let sender: Option<String> = repo.db.required("hub_deliveries", &[&id])?;
        assert_eq!(sender.as_deref(), Some("hub/alice"));
        Ok(())
    };
    check(&recovered)?;
    let bob = Repo::open(&path)?;
    Session::open(&bob, &"b".repeat(64))?;
    assert_eq!(bob.put_series_commit(&commit, "hub/bob")?, id);
    check(&recovered)?;
    let report = recovered.backup(&archive)?;
    let restored = tmp.path().join("restored");
    Repo::restore_backup(&archive, &report.digest, &restored)?;
    check(&Repo::open(restored)?)
}

#[test]
fn uncertain_overlap_commits_offline_promotion_with_second_copy() -> Result<()> {
    use crate::store::{BLOB, digest};

    let body = b"overlap";
    let id = digest(BLOB, body);
    for offline_first in [false, true] {
        for applied in [false, true] {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("device");
            let repo = Repo::init_offline(&path)?;
            let insert = |offline| -> Result<()> {
                if offline {
                    let tx = repo.write()?;
                    tx.add_offline(BLOB, &id, body)?;
                    tx.commit()
                } else {
                    repo.put(BLOB, body).map(|_| ())
                }
            };
            insert(offline_first)?;
            assert!(!repo.db.contains("offline_promoted", &[&id])?);
            repo.db.fail_sync.set(Some(if applied {
                SyncFault::After
            } else {
                SyncFault::Before
            }));
            let err = insert(!offline_first).unwrap_err();
            assert!(err.to_string().contains("uncertain"), "{err:#}");
            drop(repo);
            let repo = Repo::open(path)?;
            assert_eq!(
                repo.db.contains("objects", &[&id])?,
                !offline_first || applied
            );
            assert_eq!(
                repo.db.offline_object(&id)?.is_some(),
                offline_first || applied
            );
            assert_eq!(
                repo.db.get::<bool>("offline_promoted", &[&id])?,
                applied.then_some(true)
            );
        }
    }
    Ok(())
}
