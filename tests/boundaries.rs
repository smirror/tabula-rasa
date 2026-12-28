use anyhow::Result;
use std::{
    io::Cursor,
    sync::{Arc, Barrier},
    time::Instant,
};
use tabula_rasa::{
    Change::{Put, Rename},
    File, Repo,
};

#[test]
fn sparse_proofs_inherit_unseen_siblings_and_fail_closed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let src = Repo::init(tmp.path().join("src"))?;
    let dst = Repo::init(tmp.path().join("dst"))?;
    let value = |p: &str| File::plain(p.as_bytes().to_vec());
    let base = src.confirm(
        "work",
        ["a/x", "a/y", "b/z"]
            .map(|p| Put(p.into(), value(p)))
            .to_vec(),
    )?;
    let t = src.record(&base, &[], "seed", "", |p| Ok(value(p)))?;
    dst.fetch_paths(&src, &t.head, &["a/x".into()])?;
    let local = dst.branch("partial", &t.head)?;
    assert!(dst.index(&t.head).is_err());
    let mv = Rename("a/x".into(), "b/free".into());
    assert!(dst.confirm("partial", vec![mv.clone()]).is_err());
    assert_eq!(dst.tip("partial")?, local);
    dst.fetch_paths(&src, &t.head, &["b/free".into()])?;
    let edits = vec![mv, Put("new".into(), value("new"))];
    let plan = dst.confirm("partial", edits.clone())?;
    let changed = dst.record(&plan, &[], "r", "", |p| Ok(value(p)))?;
    let plan = src.confirm("work", edits)?;
    let full = src.record(&plan, &[], "r", "", |p| Ok(value(p)))?;
    assert_eq!(
        src.commit(&full.head)?.snapshot,
        dst.commit(&changed.head)?.snapshot
    );
    assert_eq!(dst.read(&changed.head, "b/free")?, value("a/x"));
    assert!(dst.read(&changed.head, "b/z").is_err());
    dst.fetch_index(&src, &t.head)?;
    assert_eq!(dst.index(&changed.head)?, src.index(&full.head)?);
    dst.fetch_body(&src, &changed.head, "b/z")?;
    assert_eq!(dst.read(&changed.head, "b/z")?, value("b/z"));
    Ok(())
}

#[test]
fn simultaneous_records_one_generation_one_winner() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("db");
    let repo = Repo::init(&db)?;
    let barrier = Arc::new(Barrier::new(2));
    let mut workers = vec![];
    for p in ["x", "y"] {
        let peer = Repo::open(&db)?;
        let file = File::plain(p.as_bytes().to_vec());
        let plan = peer.confirm("work", vec![Put(p.into(), file.clone())])?;
        let sync = barrier.clone();
        workers.push(std::thread::spawn(move || {
            sync.wait();
            peer.record(&plan, &[], p, "", |_| Ok(file.clone()))
        }));
    }
    let results = workers
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|t| t.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .find_map(|r| r.as_ref().err())
            .unwrap()
            .to_string()
            .contains("stale tip")
    );
    let tip = repo.tip("work")?;
    assert_eq!(tip.generation, 1);
    assert_eq!(repo.index(&tip.head)?.len(), 1);
    Ok(())
}

#[test]
fn confirmation_is_not_portable_across_replicas() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = Repo::init(dir.path().join("a"))?;
    let b = Repo::init(dir.path().join("b"))?;
    assert_eq!(a.tip("work")?, b.tip("work")?);
    let file = File::plain(vec![1]);
    let p = a.confirm("work", vec![Put("x".into(), file)])?;
    assert!(b.record(&p, &[], "r", "", |_| panic!()).is_err());
    assert_eq!(b.tip("work")?, p.expected);
    Ok(())
}

#[test]
fn reject_bad_formats_and_oversize_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let repo = Repo::init(&db)?;
    let tip = repo.tip("work")?;
    for header in [b"TABULA02\xff\xff\xff\xff", b"TABULA99\x00\x00\x00\x00"] {
        assert!(repo.receive(Cursor::new(header), "bad").is_err());
    }
    let f = File::plain(vec![0; 16 * 1024 * 1024 + 1]);
    assert!(repo.confirm("work", vec![Put("large".into(), f)]).is_err());
    assert!(
        repo.confirm("work", vec![Put("a".repeat(241), File::plain(vec![]))])
            .is_err()
    );
    assert_eq!(repo.tip("work")?, tip);
    drop(repo);
    rusqlite::Connection::open(&db)?.pragma_update(None, "user_version", 999)?;
    assert!(Repo::open(&db).is_err());
    Ok(())
}

#[test]
fn deep_large_wide_and_long() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let deep = "a/".repeat(119) + "xy";
    let large = File::plain(
        (0..4 * 1024 * 1024)
            .map(|i| (i % 256) as u8)
            .collect::<Vec<_>>(),
    );
    let mut changes = vec![Put(deep.clone(), large.clone())];
    changes.extend((0..4096).map(|i| Put(format!("flat/{i:04}"), File::plain(vec![1]))));
    let start = Instant::now();
    let p = r.confirm("work", changes)?;
    let base = r.record(&p, &[], "base", "", |path| {
        Ok(if path == deep {
            large.clone()
        } else {
            File::plain(vec![1])
        })
    })?;
    assert_eq!(r.read(&base.head, &deep)?, large);
    let seed = start.elapsed();
    r.take_stats();
    let start = Instant::now();
    for i in 0..256u32 {
        let f = File::plain(i.to_be_bytes().to_vec());
        let p = r.confirm("work", vec![Put("flat/0000".into(), f.clone())])?;
        r.record(&p, &[], &i.to_string(), "", |_| Ok(f.clone()))?;
    }
    let stats = r.take_stats();
    println!(
        "wide + deep + binary seed/read={seed:?}, 256 updates={:?}, {stats:?}",
        start.elapsed()
    );
    assert_eq!(stats.blob_bytes_read, 0);
    assert_eq!(r.tip("work")?.generation, 257);
    assert_eq!(r.read(&r.tip("work")?.head, &deep)?, large);
    assert_eq!(r.read(&base.head, "flat/0000")?.data, [1]);
    Ok(())
}
