use anyhow::Result;
use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};
use tabula_rasa::{Change::*, File, Repo, Tip, work};

fn file(p: &str) -> File<Vec<u8>> {
    File {
        data: p.as_bytes().to_vec(),
        executable: p == "z",
    }
}

#[test]
fn identical_commits_receipts_and_retries_in_both_directions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("old");
    let copy = tmp.path().join("fast");
    let repo = Repo::init(&path)?;
    let edits = ["z", "b", "ab", "ac"].map(|p| Put(p.into(), file(p)));
    let plan = repo.confirm("work", edits.to_vec())?;
    let base = repo.record(&plan, &[], "base", "", |p| Ok(file(p)))?;
    drop(repo);
    // Same store identity and starting tip, independent durable writes.
    fs::copy(&path, &copy)?;
    let old = Repo::open(&path)?;
    let fast = Repo::open(&copy)?;
    let edits = vec![
        Rename("z".into(), "a".into()),
        Delete("b".into()),
        Put("ab".into(), file("new")),
        Put("d".into(), file("new")),
    ];
    let plan = old.confirm("work", edits.clone())?;
    let control = old.record(&plan, &[], "r", "msg", |_| Ok(file("new")))?;
    let tip = fast.record_fast("work", &base, edits.clone(), "r", "msg", |_| {
        Ok(file("new"))
    })?;
    assert_eq!(tip, control);
    assert_eq!(fast.read(&tip.head, "a")?, file("z"));
    assert_eq!(fast.read(&tip.head, "ac")?, file("ac"));
    assert!(fast.read(&tip.head, "b").is_err());
    assert_eq!(
        old.record_fast("work", &base, edits.clone(), "r", "msg", |_| panic!())?,
        tip
    );
    let next = fast.record_fast(
        "work",
        &tip,
        vec![Put("d".into(), file("new"))],
        "again",
        "",
        |_| Ok(file("new")),
    )?;
    assert_eq!(next.generation, tip.generation + 1);
    let commit = fast.commit(&next.head)?;
    assert_eq!(commit.parents, std::slice::from_ref(&tip.head));
    assert_eq!(commit.snapshot, fast.commit(&tip.head)?.snapshot);
    drop(fast);
    let fast = Repo::open(copy)?;
    assert_eq!(fast.record(&plan, &[], "r", "msg", |_| panic!())?, tip);
    assert_eq!(
        fast.record_fast("work", &base, edits.clone(), "r", "msg", |_| panic!())?,
        tip
    );
    assert!(
        fast.record_fast("work", &base, edits, "r", "other", |_| panic!())
            .is_err()
    );
    assert_eq!(fast.tip("work")?, next);
    fast.audit_full(&next.head)
}

#[test]
fn real_reread_detects_content_or_executable_change_before_writing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let r = Repo::init(root.join("db"))?;
    let tip = r.tip("work")?;
    fs::write(root.join("a"), "one")?;
    fs::write(root.join("b"), "two")?;
    let edits = vec![
        Put("a".into(), work::read(root, "a")?),
        Put("b".into(), work::read(root, "b")?),
    ];
    r.take_stats();
    for mode in [false, true] {
        let mut reads = vec![];
        let result = r.record_fast("work", &tip, edits.clone(), "r", "", |p| {
            reads.push(p.to_owned());
            if p == "b" {
                if mode {
                    fs::set_permissions(root.join(p), fs::Permissions::from_mode(0o700))?;
                } else {
                    fs::write(root.join(p), "bad")?;
                }
            }
            work::read(root, p)
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed since confirmation")
        );
        assert_eq!(reads, ["a", "b"]);
        assert_eq!(r.tip("work")?, tip);
        assert_eq!(r.take_stats().rows_written, 0);
        fs::write(root.join("b"), "two")?;
    }
    Ok(())
}

#[test]
fn sparse_proofs_and_namespace_checks_before_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let hub = Repo::init(dir.path().join("hub"))?;
    let local = Repo::init(dir.path().join("local"))?;
    let seed = ["docs/a", "docs/b", "hidden/x"].map(|p| Put(p.into(), file(p)));
    let head = hub
        .record_fast("work", &hub.tip("work")?, seed.to_vec(), "s", "", |p| {
            Ok(file(p))
        })?
        .head;
    local.fetch_paths(&hub, &head, &["docs/a".into(), "docs/b".into()])?;
    let tip = local.branch("task", &head)?;
    for edits in [
        vec![],
        vec![Delete("missing".into())],
        vec![Put("docs".into(), file("x"))],
        vec![Put("docs/a/x".into(), file("x"))],
        vec![Put("hidden/y".into(), file("x"))],
        vec![Rename("docs/a".into(), "docs/b".into())],
        vec![Delete("docs/a".into()), Delete("docs/a".into())],
        vec![Put("new".into(), file("x")), Put("new/x".into(), file("x"))],
    ] {
        assert!(
            local
                .record_fast("task", &tip, edits, "r", "", |_| panic!())
                .is_err()
        );
    }
    assert_eq!(local.tip("task")?, tip);
    local.take_stats();
    let updated = |p: &str| file(&format!("updated {p}"));
    let edits = ["docs/a", "docs/b"].map(|p| Put(p.into(), updated(p)));
    let next = local.record_fast("task", &tip, edits.to_vec(), "r", "", |p| Ok(updated(p)))?;
    let stats = local.take_stats();
    assert_eq!(stats.commit_reads, 1);
    assert_eq!(stats.node_reads, 8); // root, docs/, a and b
    assert_eq!(local.read(&next.head, "docs/a")?, updated("docs/a"));
    assert!(local.index(&next.head).is_err());
    Ok(())
}

#[test]
fn concurrent_change_or_late_receipt_failure_cannot_publish() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let other = Repo::open(&db)?;
    let sql = Connection::open(&db)?;
    let tip = r.tip("work")?;
    let edits = || vec![Put("x".into(), file("x"))];
    let result = r.record_fast("work", &tip, edits(), "r", "", |_| {
        // Even a destructive update restoring the same bytes invalidates proofs.
        sql.execute("UPDATE objects SET data=data WHERE kind='node'", [])?;
        Ok(file("x"))
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("object store changed")
    );
    let count = || {
        sql.query_row("SELECT count(*) FROM objects", [], |row| {
            row.get::<_, i64>(0)
        })
    };
    let before = count()?;
    sql.execute_batch(
        "CREATE TRIGGER fail BEFORE INSERT ON operations BEGIN SELECT RAISE(ABORT,'fail'); END;",
    )?;
    assert!(
        r.record_fast("work", &tip, edits(), "r", "", |_| Ok(file("x")))
            .is_err()
    );
    assert_eq!(r.tip("work")?, tip);
    assert_eq!(count()?, before);
    sql.execute_batch("DROP TRIGGER fail")?;
    let race = r.record_fast("work", &tip, edits(), "late", "", |_| {
        other.record_fast("work", &tip, edits(), "r", "", |_| Ok(file("x")))?;
        Ok(file("x"))
    });
    assert!(race.unwrap_err().to_string().contains("stale tip"));
    let replay = r.record_fast("work", &tip, edits(), "r", "", |_| panic!())?;
    assert_eq!(replay.generation, 1);
    assert_eq!(r.tip("work")?, replay);
    Ok(())
}

#[test]
fn corrupt_second_blob_rolls_back_first_insert_and_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let sql = Connection::open(&db)?;
    let tip = r.record_fast(
        "work",
        &r.tip("work")?,
        vec![Put("b".into(), file("b"))],
        "seed",
        "",
        |p| Ok(file(p)),
    )?;
    assert_eq!(
        sql.execute("UPDATE objects SET data=x'00' WHERE kind='blob'", [])?,
        1
    );
    r.take_stats();
    let result = r.record_fast(
        "work",
        &tip,
        vec![Put("a".into(), file("a")), Put("b".into(), file("b"))],
        "batch",
        "",
        |p| Ok(file(p)),
    );
    assert!(result.unwrap_err().to_string().contains("corrupt blob"));
    assert_eq!(r.take_stats().blob_bytes_written, 1);
    assert_eq!(r.tip("work")?, tip);
    let (blobs, receipts): (i64, i64) = sql.query_row(
        "SELECT (SELECT count(*) FROM objects WHERE kind='blob'),
                (SELECT count(*) FROM operations WHERE request='batch')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((blobs, receipts), (1, 0));
    Ok(())
}

#[test]
fn cli_pins_tip_and_replays_only_the_same_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let repo = Repo::init(root.join("db"))?;
    let base = repo.tip("work")?;
    fs::create_dir(root.join("view"))?;
    fs::write(root.join("view/x"), "first")?;
    let call = |request: &str| {
        Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(root)
            .args([
                "--db",
                "db",
                "record-fast",
                "work",
                &base.head,
                "0",
                "view",
                request,
                "msg",
                "x",
            ])
            .output()
    };
    let response = call("op")?;
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let tip: Tip = serde_json::from_slice(&response.stdout)?;
    assert_eq!(call("op")?.stdout, response.stdout);
    assert!(!call("stale")?.status.success());
    fs::write(root.join("view/x"), "second")?;
    assert!(!call("op")?.status.success());
    assert_eq!(repo.tip("work")?, tip);
    assert_eq!(repo.read(&tip.head, "x")?.data, b"first");
    assert_eq!(fs::read(root.join("view/x"))?, b"second");
    Ok(())
}
