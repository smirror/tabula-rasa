use anyhow::Result;
use rusqlite::Connection;
use tabula_rasa::{Change, Edit, File, Repo, Tip};

fn record(r: &Repo, key: &str, n: usize) -> Result<Tip> {
    let file = |p: &str| File::plain(format!("{key}:{p}").repeat(256).into_bytes());
    let changes = (0..n)
        .map(|i| {
            let p = format!("docs/{i:04}");
            Change::Put(p.clone(), file(&p))
        })
        .collect();
    let plan = r.confirm("work", changes)?;
    r.record(&plan, &[], key, key, |p| Ok(file(p)))
}

#[test]
fn additions_and_retries_match_complete_replica() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    let control = Repo::init(tmp.path().join("full"))?;
    let base = record(&a, "base", 256)?;
    let edit = record(&a, "edit", 1)?;
    assert!(a.sync_from(&a, &edit.head, "same", None).is_err());
    let initial = b.sync_from(&a, &base.head, "first", None)?;
    let delta = b.sync_from(&a, &edit.head, "next", None)?;
    let retry = b.sync_from(&a, &edit.head, "next", None)?;
    assert!(initial.complete && delta.complete && retry.complete && retry.replay);
    assert!(!initial.replay && !delta.replay);
    assert!(delta.payload_bytes < initial.payload_bytes);
    assert_eq!((retry.transferred, retry.payload_bytes), (0, 0));
    assert_eq!(delta.reused, initial.objects);
    assert!(b.sync_from(&a, &base.head, "next", None).is_err());
    for (phase, t, s) in [
        ("initial", &base, initial),
        ("delta", &edit, delta),
        ("retry", &edit, retry),
    ] {
        let mut bundle = vec![];
        assert_eq!(a.send(&t.head, &mut bundle)?, s.objects);
        assert_eq!(s.reused + s.transferred, s.objects);
        assert_eq!(control.receive(bundle.as_slice(), phase)?, t.head);
        assert_eq!(control.index(&t.head)?, b.index(&t.head)?);
        for path in b.index(&t.head)?.keys() {
            assert_eq!(control.read(&t.head, path)?, b.read(&t.head, path)?);
        }
        b.audit_full(&t.head)?;
        eprintln!(
            "P8 {phase}: total={} reused={} sent={} payload={} manifest={} bundle={}",
            s.objects,
            s.reused,
            s.transferred,
            s.payload_bytes,
            s.manifest_bytes,
            bundle.len()
        );
    }
    assert_eq!(b.tip("work")?.generation, 0);
    assert_eq!(b.tip("main")?.generation, 0);
    Ok(())
}

#[test]
fn interrupted_rewrite_has_no_visible_relation_or_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("b");
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(&path)?;
    let old = record(&a, "base", 3)?;
    let edit = a.rewrite(
        "work",
        &old,
        "split",
        Edit::Split {
            first: vec!["docs/0000".into()],
        },
    )?;
    let part = b.sync_from(&a, &edit.head, "pull", Some(1))?;
    assert!(!part.complete && part.remaining > 0 && part.transferred == 1);
    assert!(b.sync_from(&a, &old.head, "pull", None).is_err());
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TRIGGER interrupt BEFORE UPDATE ON deliveries BEGIN SELECT RAISE(ABORT,'cut'); END;")?;
    let err = b.sync_from(&a, &edit.head, "pull", None).unwrap_err();
    assert!(err.to_string().contains("cut"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM incoming_edits", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    assert!(b.successors(&old.head)?.is_empty());
    assert!(b.submit("main", &edit.head, "inert", &[]).is_err());
    assert!(b.status("main", "inert")?.is_none());
    db.execute_batch("DROP TRIGGER interrupt")?;
    drop(db);
    drop(b);
    let b = Repo::open(&path)?;
    let resumed = b.sync_from(&a, &edit.head, "pull", None)?;
    assert!(resumed.complete && !resumed.replay && resumed.transferred == 0);
    assert!(b.sync_from(&a, &edit.head, "pull", None)?.replay);
    assert_eq!(b.successors(&old.head)?.len(), 1);
    b.audit_full(&edit.head)?;
    assert_eq!(b.tip("main")?.generation, 0);
    Ok(())
}

#[test]
fn incomplete_or_corrupt_peer_is_not_a_success_even_on_replay() -> Result<()> {
    for (source, sql) in [
        (true, "DELETE FROM objects WHERE kind='blob'"),
        (true, "UPDATE objects SET data=x'ff' WHERE kind='blob'"),
        (false, "UPDATE objects SET data=x'ff' WHERE kind='blob'"),
    ] {
        let tmp = tempfile::tempdir()?;
        let from = tmp.path().join("a");
        let to = tmp.path().join("b");
        let a = Repo::init(&from)?;
        let b = Repo::init(&to)?;
        let t = record(&a, "seed", 2)?;
        b.sync_from(&a, &t.head, "pull", None)?;
        assert_eq!(
            Connection::open(if source { from } else { to })?.execute(sql, [])?,
            2
        );
        for request in ["pull", "another"] {
            assert!(b.sync_from(&a, &t.head, request, None).is_err());
        }
        assert_eq!(b.tip("main")?.generation, 0);
        assert!(b.status("main", "pull")?.is_none());
    }
    Ok(())
}

#[test]
fn diverged_peers_keep_both_conflicting_versions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    let left = record(&a, "left", 1)?;
    let right = record(&b, "right", 1)?;
    a.sync_from(&b, &right.head, "pull", None)?;
    b.sync_from(&a, &left.head, "pull", None)?;
    for (r, own, peer) in [(&a, &left, &right), (&b, &right, &left)] {
        assert_eq!(&r.tip("work")?, own);
        r.submit("work", &peer.head, "entry", &[])?;
        let batch = r.batch("work", 1)?;
        assert!(batch.candidate.is_none() && batch.conflicts.contains_key("entry"));
        assert!(r.status("work", "entry")?.unwrap().adopted.is_none());
        assert_ne!(
            r.read(&own.head, "docs/0000")?,
            r.read(&peer.head, "docs/0000")?
        );
        assert_eq!(&r.tip("work")?, own);
    }
    Ok(())
}
