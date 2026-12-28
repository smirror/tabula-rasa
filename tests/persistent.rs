use anyhow::Result;
use std::{fs, process::Command};
use tabula_rasa::{Change::*, File, Repo, Tip, reference};

#[test]
fn a01_a02_a07_reference_partial_and_rename() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let full = Repo::init(tmp.path().join("full"))?;
    let sparse = Repo::init(tmp.path().join("partial"))?;
    let files = reference::fixture(4000);
    let seed = full.confirm(
        "work",
        files
            .iter()
            .map(|(p, f)| Put(p.clone(), f.clone()))
            .collect(),
    )?;
    let base = full.record(&seed, &[], "base", "seed", |p| Ok(files[p].clone()))?;
    sparse.fetch_index(&full, &base.head)?;
    sparse.branch("task", &base.head)?;
    assert!(sparse.read(&base.head, "docs/000003").is_err());
    sparse.fetch_body(&full, &base.head, "docs/000000")?;
    assert_eq!(
        sparse.read(&base.head, "docs/000000")?,
        files["docs/000000"]
    );
    let value = File {
        data: vec![0, 255],
        executable: true,
    };
    let edits = [0, 1].map(|i| Put(format!("docs/{i:06}"), value.clone()));
    let oracle = reference::apply(&files, &edits, None)?;
    sparse.take_stats();
    let plan = sparse.confirm("task", edits.to_vec())?;
    let t = sparse.record(&plan, &[], "change", "two files", |_| Ok(value.clone()))?;
    let stats = sparse.take_stats();
    println!("A01: {stats:?}");
    assert!(stats.node_reads < 100 && stats.node_writes < 30 && stats.blob_bytes_read <= 2);
    let control = full.confirm("work", edits.to_vec())?;
    let remote = full.record(&control, &[], "change", "two files", |_| Ok(value.clone()))?;
    assert_eq!(
        sparse.commit(&t.head)?.snapshot,
        full.commit(&remote.head)?.snapshot
    );
    assert_eq!(full.index(&remote.head)?.len(), oracle.len());
    for (path, file) in &oracle {
        assert_eq!(&full.read(&remote.head, path)?, file);
    }
    for dest in ["docs", "docs/000002", "docs/000001/child"] {
        assert!(
            sparse
                .confirm("task", vec![Rename("docs/000000".into(), dest.into())])
                .is_err()
        );
    }
    let ops = vec![
        Rename("docs/000003".into(), "moved".into()),
        Delete("docs/000001".into()),
        Put("new".into(), value.clone()),
    ];
    let plan = sparse.confirm("task", ops.clone())?;
    assert!(
        sparse
            .record(&plan, &["docs/000003".into()], "mv", "", |_| panic!())
            .is_err()
    );
    assert_eq!(sparse.tip("task")?, t);
    let changed = sparse.record(&plan, &[], "mv", "", |_| Ok(value.clone()))?;
    sparse.fetch_body(&full, &changed.head, "moved")?;
    let oracle = reference::apply(&oracle, &ops, None)?;
    assert_eq!(sparse.read(&changed.head, "moved")?, oracle["moved"]);
    assert_eq!(
        sparse.index(&changed.head)?.keys().collect::<Vec<_>>(),
        oracle.keys().collect::<Vec<_>>()
    );
    assert!(sparse.read(&changed.head, "docs/000002").is_err());
    Ok(())
}

#[test]
fn cli_receipt_guards_versions_and_preserves_unselected() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let run = |args: &[&str], ok: bool| {
        let output = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(dir)
            .args(["--db", "db"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            ok,
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    run(&["init"], true);
    fs::create_dir(dir.join("work"))?;
    fs::create_dir(dir.join("out"))?;
    fs::write(dir.join("work/x"), "x1")?;
    fs::write(dir.join("work/y"), "y1")?;
    fs::write(
        dir.join("plan"),
        run(&["check", "work", "work", "x", "y"], true),
    )?;
    let cmd = ["record", "plan", "work", "r1", "one", "x"];
    fs::write(dir.join("work/x"), "x2")?;
    run(&cmd, false);
    fs::write(dir.join("work/x"), "x1")?;
    let t: Tip = serde_json::from_slice(&run(&cmd, true))?;
    assert_eq!(t.generation, 1);
    run(&["show", &t.head], true);
    run(&["restore", &t.head, "out", "y"], false);
    run(&["record", "plan", "work", "bad", "old", "y"], false);
    run(&["check", "work", "work", "--at", "0", "y"], false);
    fs::write(
        dir.join("p2"),
        run(&["check", "work", "work", "--at", "1", "y"], true),
    )?;
    let u: Tip = serde_json::from_slice(&run(&["record", "p2", "work", "r2", "two"], true))?;
    for p in ["x", "y"] {
        run(&["restore", &u.head, "out", p], true);
        assert_eq!(
            fs::read_to_string(dir.join("out").join(p))?,
            format!("{p}1")
        );
        run(&["restore", &u.head, "out", p], false);
    }
    Ok(())
}

#[test]
fn corruption_and_incomplete_index_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("db");
    let repo = Repo::init(&db)?;
    let file = File::plain(vec![3]);
    let edit = Put("x".into(), file.clone());
    let p = repo.confirm("work", vec![edit.clone()])?;
    let t = repo.record(&p, &[], "r", "", |_| Ok(file.clone()))?;
    let sql = rusqlite::Connection::open(&db)?;
    sql.execute("UPDATE objects SET data=x'00' WHERE kind='blob'", [])?;
    assert!(repo.read(&t.head, "x").is_err());
    sql.execute(
        "DELETE FROM objects WHERE id=?",
        [repo.commit(&t.head)?.snapshot],
    )?;
    assert!(repo.confirm("work", vec![edit]).is_err());
    assert_eq!(repo.tip("work")?, t);
    Ok(())
}
