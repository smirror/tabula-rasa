use super::*;
use crate::Tip;

fn record(r: &Repo, base: &Tip, name: &str) -> Result<Tip> {
    let file = File::plain(name.as_bytes().to_vec());
    r.record_fast(
        "work",
        base,
        vec![Change::Put("document".into(), file.clone())],
        name,
        name,
        |_| Ok(file.clone()),
    )
}

#[test]
fn process_exit_between_wal_and_ack_recovers_receipts_and_parents() -> Result<()> {
    // Child exits *inside* commit, without running any destructors. The parent
    // retains the exact pre-crash results independently of the database.
    const CHILD: &str = "TABULA_TEST_UNACKED_BATCH";
    if let Some(path) = std::env::var_os(CHILD) {
        let r = Repo::open(path)?;
        let first = r.tip("work")?;
        r.db.fail_sync.set(Some(SyncFault::ExitAfterWal));
        record(&r, &first, "two")?;
        panic!("missing process stop");
    }
    for legacy in [false, true] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("db");
        let r = if legacy {
            init_legacy(&path)?;
            Repo::open(&path)?
        } else {
            Repo::init(&path)?
        };
        let base = r.tip("work")?;
        let first = record(&r, &base, "one")?;
        let receipt = r.submit("main", &first.head, "job", &[])?;
        let main = r.tip("main")?;
        drop(r);
        let ack = fs::read(path.join(recovery::ACK))?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::process_exit_between_wal_and_ack_recovers_receipts_and_parents"
                )
                .split_once("::")
                .unwrap()
                .1,
            ])
            .env(CHILD, &path)
            .output()?;
        assert_eq!(child.status.code(), Some(85), "{child:?}");
        assert_eq!(fs::read(path.join(recovery::ACK))?, ack);
        let r = Repo::open(&path)?;
        assert_ne!(fs::read(path.join(recovery::ACK))?, ack);
        let second = r.tip("work")?;
        assert_eq!(second.generation, first.generation + 1);
        for _ in 0..2 {
            assert_eq!(r.tip("main")?, main);
            assert_eq!(r.submit("main", &first.head, "job", &[])?, receipt);
            for (previous, expected, name) in [(&base, &first, "one"), (&first, &second, "two")] {
                assert_eq!(&record(&r, previous, name)?, expected);
                assert_eq!(r.commit(&expected.head)?.parents, [previous.head.as_str()]);
                assert_eq!(r.read(&expected.head, "document")?.data, name.as_bytes());
            }
            assert_eq!(r.tip("work")?, second);
        }
        drop(r);
        assert_eq!(Repo::open(&path)?.tip("work")?, second);
    }
    Ok(())
}

#[test]
fn acknowledged_tail_loss_prevents_open_and_preserves_original_log() -> Result<()> {
    for mode in ["boundary", "empty", "absent"] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("db");
        let r = Repo::init(&path)?;
        let first = record(&r, &r.tip("work")?, "one")?;
        let wal = active_wal(&path)?;
        let boundary = fs::metadata(&wal)?.len();
        record(&r, &first, "two")?;
        drop(r);
        assert!(boundary > 0 && fs::metadata(&wal)?.len() > boundary);
        if mode == "absent" {
            fs::remove_file(&wal)?;
        } else {
            let length = if mode == "empty" { 0 } else { boundary };
            fs::OpenOptions::new()
                .write(true)
                .open(&wal)?
                .set_len(length)?;
        }
        let evidence = fs::read(&wal).ok();
        let ack = fs::read(path.join(recovery::ACK))?;
        for _ in 0..2 {
            let e = Repo::open(&path)
                .err()
                .context("accepted lost WAL batches")?;
            assert!(
                e.to_string().contains("lost acknowledged") || e.to_string().contains("Corruption"),
                "{mode}: {e:#}"
            );
            assert_eq!(fs::read(&wal).ok(), evidence);
            assert_eq!(fs::read(path.join(recovery::ACK))?, ack);
        }
    }
    Ok(())
}

#[test]
fn missing_middle_receipt_stops_even_when_later_batches_survive() -> Result<()> {
    for legacy in [false, true] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("db");
        let r = if legacy {
            init_legacy(&path)?;
            Repo::open(&path)?
        } else {
            Repo::init(&path)?
        };
        let first = record(&r, &r.tip("work")?, "one")?;
        // Model the *recovered state* of a missing batch: a later complete
        // transaction and its clock survive, an earlier receipt is absent.
        {
            let engine = r.db.shared.lease.acquire()?;
            let id = engine.last();
            let (slot, _) = engine
                .iterator(IteratorMode::Start)
                .flatten()
                .find(|(k, v)| recovery::private(k) && v[..8] == id.to_be_bytes())
                .unwrap();
            engine.delete(slot)?;
        }
        let last = record(&r, &first, "two")?;
        assert_eq!(r.tip("work")?, last);
        drop(r);
        let err = Repo::open(&path).err().context("opened despite gap")?;
        assert!(
            err.to_string().contains("missing recovery receipt"),
            "{err:#}"
        );
    }
    Ok(())
}

#[test]
fn receipt_window_wraps_and_checkpoint_is_independent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let mut r = Repo::init(&path)?;
    let mut tip = r.tip("work")?;
    for i in 1..=130 {
        tip = record(&r, &tip, &format!("step-{i}"))?;
        if matches!(i, 60..=64 | 123..=129) {
            drop(r);
            r = Repo::open(&path)?;
            assert_eq!(r.tip("work")?, tip);
        }
    }
    let copy = tmp.path().join("copy");
    r.checkpoint(&copy)?;
    let checkpoint = Repo::open(&copy)?;
    assert_eq!(checkpoint.db.state_digest()?, r.db.state_digest()?);
    record(&checkpoint, &tip, "extra")?;
    assert_eq!(r.tip("work")?, tip);
    drop(checkpoint);
    fs::remove_file(copy.join(recovery::ACK))?;
    assert!(Repo::open(&copy).is_err());
    drop(r);
    let mut bytes = fs::read(path.join(recovery::ACK))?;
    bytes[0] ^= 1;
    fs::write(path.join(recovery::ACK), bytes)?;
    assert!(Repo::open(&path).is_err());
    Ok(())
}
