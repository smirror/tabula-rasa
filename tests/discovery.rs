use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use tabula_rasa::{Change, Discovery, File, Repo, Tip};

fn record(r: &Repo, key: &str, files: &BTreeMap<String, Vec<u8>>) -> Result<Tip> {
    let plan = r.confirm(
        "work",
        files
            .iter()
            .map(|(k, v)| Change::Put(k.clone(), File::plain(v.clone())))
            .collect(),
    )?;
    r.record(&plan, &[], key, key, |p| Ok(File::plain(files[p].clone())))
}
fn seeds() -> Vec<String> {
    vec!["docs/a.md".into(), "docs/b.md".into()]
}
#[test]
fn pinned_frontiers_match_full_replica_even_after_source_advances() -> Result<()> {
    let root = tempfile::tempdir()?;
    let a = Repo::init(root.path().join("source"))?;
    let b = Repo::init(root.path().join("partial"))?;
    let full = Repo::init(root.path().join("full"))?;
    let mut files = BTreeMap::from([
        (
            "docs/a.md".into(),
            b"[chapter](sub/c.md#top) ![image](img/p.bin)".to_vec(),
        ),
        (
            "docs/b.md".into(),
            b"[duplicate](sub/c.md) [self](#here)".to_vec(),
        ),
        (
            "docs/sub/c.md".into(),
            b"[loop](../a.md) [leaf](d.md)".to_vec(),
        ),
        ("docs/sub/d.md".into(), b"![p](../img/p.bin)".to_vec()),
        ("docs/img/p.bin".into(), vec![255, 0, 128]),
        (
            "docs/deps.list".into(),
            b"common.toml\ncommon.toml\n".to_vec(),
        ),
        ("docs/common.toml".into(), b"theme = 1".to_vec()),
    ]);
    let expected = files.keys().cloned().collect::<BTreeSet<String>>();
    let size: usize = files.values().map(Vec::len).sum();
    for i in 0..3993 {
        files.insert(
            format!("unused/{i:04}"),
            format!("unrelated-{i}").into_bytes(),
        );
    }
    let t = record(&a, "seed", &files)?;
    a.take_stats();
    full.fetch_paths(&a, &t.head, &files.keys().cloned().collect::<Vec<_>>())?;
    let all = a.take_stats();
    assert_eq!(full.index(&t.head)?.len(), 4000);
    let original = b.tip("work")?;
    let mut d = Discovery::new(&b, &t.head, "docs", &seeds())?;
    assert!(!d.step(&b, &a)?);
    let first = a.take_stats();
    assert!(d.paths().is_err());
    assert!(b.read(&t.head, "docs/sub/c.md").is_err());
    let new = record(
        &a,
        "change",
        &BTreeMap::from([("docs/sub/c.md".into(), b"new".to_vec())]),
    )?;
    assert_ne!(new.head, t.head);
    a.take_stats();
    assert!(!d.step(&b, &a)?);
    assert!(d.step(&b, &a)?);
    assert_eq!(d.rounds(), 3);
    let rest = a.take_stats();
    assert_eq!(d.paths()?, &expected);
    assert_eq!(first.blob_bytes_read + rest.blob_bytes_read, size as u64);
    assert!(first.object_bytes_read + rest.object_bytes_read < all.object_bytes_read);
    for path in &expected {
        assert_eq!(b.read(&t.head, path)?, full.read(&t.head, path)?);
    }
    assert!(b.read(&t.head, "unused/0000").is_err());
    assert!(b.index(&t.head).is_err());
    assert_eq!(b.tip("work")?, original);
    eprintln!(
        "P7 full payload={} body={} scoped payload={} body={} paths={} rounds={}",
        all.object_bytes_read,
        all.blob_bytes_read,
        first.object_bytes_read + rest.object_bytes_read,
        size,
        expected.len(),
        d.rounds()
    );
    Ok(())
}
#[test]
fn bad_sources_stop_instead_of_silently_shrinking_inputs() -> Result<()> {
    for text in [
        "[ref](missing.md)",
        "[ref](../private.md)",
        "[ref](/outside)",
        "[ref](https://external)",
        "[ref][unknown]",
        "[ref](sub/../../other)",
        "[ref](.git/config)",
        "[ref](bad%2fpath)",
        "[broken",
        "<img src='x'>",
    ] {
        let root = tempfile::tempdir()?;
        let a = Repo::init(root.path().join("a"))?;
        let b = Repo::init(root.path().join("b"))?;
        let t = record(
            &a,
            "seed",
            &BTreeMap::from([
                ("docs/a.md".into(), text.as_bytes().to_vec()),
                ("private.md".into(), b"private".to_vec()),
            ]),
        )?;
        let mut d = Discovery::new(&b, &t.head, "docs", &seeds()[..1])?;
        assert!(
            (|| -> Result<()> {
                while !d.step(&b, &a)? {}
                Ok(())
            })()
            .is_err(),
            "{text}"
        );
        assert!(d.paths().is_err());
        assert!(b.read(&t.head, "private.md").is_err());
        assert_eq!(b.tip("work")?.generation, 0);
    }
    Ok(())
}
#[test]
fn previous_frontiers_must_still_be_readable_before_success() -> Result<()> {
    for phase in ["between", "after"] {
        for path in ["docs/a.md", "docs/deps.list"] {
            for mutation in ["corrupt", "missing", "same"] {
                let root = tempfile::tempdir()?;
                let db = root.path().join("dest");
                let a = Repo::init(root.path().join("source"))?;
                let b = Repo::init(&db)?;
                let files = BTreeMap::from([
                    ("docs/a.md".into(), b"[b](b.md)".to_vec()),
                    ("docs/b.md".into(), b"next".to_vec()),
                    ("docs/deps.list".into(), b"shared.ini".to_vec()),
                    ("docs/shared.ini".into(), b"cfg".to_vec()),
                ]);
                let t = record(&a, "seed", &files)?;
                let id = a.index(&t.head)?[path].data.clone();
                let mut scan = Discovery::new(&b, &t.head, "docs", &seeds()[..1])?;
                assert!(!scan.step(&b, &a)?);
                if phase == "after" {
                    assert!(scan.step(&b, &a)?);
                }
                let prior = scan.rounds();
                let other = rusqlite::Connection::open(&db)?;
                let sql = match mutation {
                    "corrupt" => "INSERT OR REPLACE INTO objects VALUES(?,'blob',x'ff')",
                    "missing" => "DELETE FROM objects WHERE id=?",
                    _ => "UPDATE objects SET data=data WHERE id=?",
                };
                assert_eq!(other.execute(sql, [&id])?, 1);
                let result = scan.step(&b, &a);
                if mutation != "same" {
                    assert!(result.is_err(), "{phase} {path} {mutation}");
                    assert!(scan.paths().is_err());
                    assert_eq!(scan.rounds(), prior);
                    assert!(b.submit("main", &t.head, "entry", &[]).is_err());
                    assert!(b.status("main", "entry")?.is_none());
                    // Repair only this disposable test fixture and retry the same frontier.
                    if mutation == "corrupt" {
                        other.execute("DELETE FROM objects WHERE id=?", [&id])?;
                    }
                    b.fetch_body(&a, &t.head, path)?;
                    assert!(scan.step(&b, &a)?);
                } else {
                    assert!(result?);
                }
                assert_eq!(scan.rounds(), 2);
                assert_eq!(
                    scan.paths()?,
                    &files.keys().cloned().collect::<BTreeSet<_>>()
                );
                for p in scan.paths()? {
                    assert_eq!(b.read(&t.head, p)?, a.read(&t.head, p)?);
                }
                b.audit_full(&t.head)?;
                b.submit("main", &t.head, "entry", &[])?;
                assert_eq!(b.tip("main")?.generation, 0);
            }
        }
    }
    Ok(())
}

#[test]
fn missing_prior_absence_proof_is_not_an_optional_manifest() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("dest");
    let a = Repo::init(root.path().join("source"))?;
    let b = Repo::init(&db)?;
    let t = record(
        &a,
        "seed",
        &BTreeMap::from([
            ("docs/a.md".into(), b"[b](b.md)".to_vec()),
            ("docs/b.md".into(), b"next".to_vec()),
            ("docs/different".into(), b"unrelated".to_vec()),
        ]),
    )?;
    b.fetch_paths(&a, &t.head, &seeds()[..1])?;
    let other = rusqlite::Connection::open(&db)?;
    other.execute_batch("CREATE TEMP TABLE baseline AS SELECT id FROM objects")?;
    let mut d = Discovery::new(&b, &t.head, "docs", &seeds()[..1])?;
    assert!(!d.step(&b, &a)?);
    // Remove only the extra path evidence for the absent deps.list.
    assert!(
        other.execute(
            "DELETE FROM objects WHERE kind='node' AND id NOT IN (SELECT id FROM baseline)",
            []
        )? > 0
    );
    b.read(&t.head, "docs/a.md")?;
    assert!(d.step(&b, &a).is_err());
    assert!(d.paths().is_err());
    b.fetch_paths(&a, &t.head, &["docs/deps.list".into()])?;
    assert!(d.step(&b, &a)?);
    assert_eq!(d.paths()?.len(), 2);
    Ok(())
}

#[test]
fn missing_source_retries_same_frontier_without_optional_manifest() -> Result<()> {
    let root = tempfile::tempdir()?;
    let a = Repo::init(root.path().join("a"))?;
    let b = Repo::init(root.path().join("b"))?;
    let relay = Repo::init(root.path().join("relay"))?;
    let t = record(
        &a,
        "seed",
        &BTreeMap::from([
            ("docs/a.md".into(), b"[b](b.md)".to_vec()),
            ("docs/b.md".into(), b"ok".to_vec()),
            ("docs/different".into(), b"unrelated".to_vec()),
        ]),
    )?;
    relay.fetch_paths(&a, &t.head, &["docs/a.md".into()])?;
    let mut d = Discovery::new(&b, &t.head, "docs", &seeds()[..1])?;
    assert!(d.step(&b, &relay).is_err());
    assert_eq!(d.rounds(), 0);
    assert!(!d.step(&b, &a)?);
    assert!(d.step(&b, &relay).is_err());
    assert_eq!(d.rounds(), 1);
    assert!(d.step(&b, &a)?);
    assert_eq!(d.paths()?.len(), 2);
    assert!(Discovery::new(&b, &t.head, "doc", &seeds()).is_err());
    Ok(())
}
