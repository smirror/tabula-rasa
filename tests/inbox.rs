use anyhow::Result;
use tabula_rasa::{Change, File, Repo, Tip};

fn edit(r: &Repo, name: &str, files: &[(&str, u8)]) -> Result<Tip> {
    let p = r.confirm(
        name,
        files
            .iter()
            .map(|(k, v)| Change::Put(k.to_string(), File::plain(vec![*v])))
            .collect(),
    )?;
    r.record(&p, &[], name, name, |p| {
        Ok(File::plain(vec![
            files.iter().find(|x| x.0 == p).unwrap().1,
        ]))
    })
}
fn proof(r: &Repo, id: &str) -> Result<String> {
    let paths = r
        .index(&r.candidate(id)?.head)?
        .into_keys()
        .collect::<Vec<_>>();
    r.verify(id, &paths, &["/usr/bin/true".into()])
}
fn replicate(r: &Repo, peer: &Repo, t: &Tip, k: &str) -> Result<()> {
    let mut bundle = vec![];
    r.send(&t.head, &mut bundle)?;
    peer.receive(&bundle[..], k)?;
    assert_eq!(peer.index(&t.head)?, r.index(&t.head)?);
    for p in r.index(&t.head)?.keys() {
        assert_eq!(peer.read(&t.head, p)?, r.read(&t.head, p)?);
    }
    Ok(())
}
#[test]
fn out_of_order_acceptance_and_atomic_batch_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for reverse in [false, true] {
        let path = tmp.path().join(format!("db{reverse}"));
        let r = Repo::init(&path)?;
        let base = r.tip("main")?;
        for name in ["a", "b", "c"] {
            r.branch(name, &base.head)?;
        }
        let a = edit(&r, "a", &[("a", 1), ("a2", 2)])?;
        let b = edit(&r, "b", &[("b", 3)])?;
        let c = edit(&r, "c", &[("c", 4)])?;
        let peer = Repo::init(tmp.path().join(format!("peer{reverse}")))?;
        if reverse {
            r.submit("main", &a.head, "a", &[])?;
        }
        let receipt = r.submit("main", &b.head, "b", &["a".into()])?;
        drop(r);
        let r = Repo::open(&path)?;
        assert_eq!(r.status("main", "b")?, Some(receipt.clone()));
        assert_eq!(r.submit("main", &b.head, "b", &["a".into()])?, receipt);
        assert!(r.submit("main", &b.head, "b", &[]).is_err());
        assert!(r.submit("main", &a.head, "b", &["a".into()]).is_err());
        if !reverse {
            assert!(r.submit("main", &a.head, "a", &["b".into()]).is_err());
            r.submit("main", &c.head, "c", &[])?;
            let pack = r.batch("main", 16)?;
            assert_eq!(pack.included, ["c"]);
            assert_eq!(pack.waiting["b"], ["a"]);
            let t = r.adopt(&proof(&r, &pack.candidate.unwrap())?, "publish-c")?;
            replicate(&r, &peer, &t, "copy-c")?;
            assert_eq!(r.index(&t.head)?.len(), 1);
            r.submit("main", &a.head, "a", &[])?;
        }
        let before = r.tip("main")?;
        let pack = r.batch("main", 16)?;
        assert_eq!(pack.included, ["a", "b"]);
        let id = pack.candidate.unwrap();
        assert!(
            r.verify(&id, &["b".into()], &["/usr/bin/false".into()])
                .is_err()
        );
        assert_eq!(r.tip("main")?, before);
        assert_eq!(r.status("main", "b")?, Some(receipt));
        let p = proof(&r, &id)?;
        let t = r.adopt(&p, "publish")?;
        assert_eq!(t.generation, before.generation + 1);
        assert_eq!(r.adopt(&p, "publish")?, t);
        for request in ["a", "b"] {
            assert_eq!(
                r.status("main", request)?.unwrap().adopted.as_ref(),
                Some(&t)
            );
        }
        assert!(r.batch("main", 16)?.candidate.is_none());
        replicate(&r, &peer, &t, "combined")?;
        for (p, v) in [("a", 1), ("a2", 2), ("b", 3)] {
            assert_eq!(peer.read(&t.head, p)?.data, [v]);
        }
        assert_eq!(r.tip("b")?, b);
        assert_eq!(peer.tip("main")?, base);
    }
    Ok(())
}

#[test]
fn race_rejects_old_batch_proof_and_preserves_conflict_and_unrelated_work() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    let other = Repo::open(&path)?;
    let base = r.tip("main")?;
    for name in ["first", "second", "third"] {
        r.branch(name, &base.head)?;
    }
    let x = edit(&r, "first", &[("x", 1)])?;
    let y = edit(&r, "second", &[("x", 2)])?;
    let z = edit(&r, "third", &[("z", 3)])?;
    r.submit("main", &y.head, "pending", &[])?;
    r.submit("main", &z.head, "other", &[])?;
    let stale = proof(&r, &r.batch("main", 16)?.candidate.unwrap())?;
    let p = proof(&other, &other.propose("main", &x.head)?)?;
    let first = other.adopt(&p, "first-win")?;
    assert!(r.adopt(&stale, "stale").is_err());
    assert_eq!(r.tip("main")?, first);
    for key in ["pending", "other"] {
        assert!(r.status("main", key)?.unwrap().adopted.is_none());
    }
    let batch = r.batch("main", 16)?;
    assert_eq!(batch.included, ["other"]);
    assert!(batch.conflicts.contains_key("pending"));
    let id = batch.candidate.unwrap();
    let p = proof(&r, &id)?;
    let final_tip = r.adopt(&p, "integrate")?;
    assert_eq!(r.read(&final_tip.head, "x")?.data, [1]);
    assert_eq!(r.read(&final_tip.head, "z")?.data, [3]);
    assert_eq!(r.read(&y.head, "x")?.data, [2]);
    assert!(r.status("main", "pending")?.unwrap().adopted.is_none());
    Ok(())
}

#[test]
fn parallel_retries_and_incomplete_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    let head = edit(&r, "work", &[("x", 1), ("y", 2)])?.head;
    let sparse = Repo::init(tmp.path().join("incomplete"))?;
    sparse.fetch_paths(&r, &head, &["x".into()])?;
    assert!(sparse.submit("main", &head, "incomplete", &[]).is_err());
    assert!(sparse.status("main", "incomplete")?.is_none());
    let gate = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let c = Repo::open(&path).unwrap();
                gate.wait();
                c.submit("main", &head, "same", &[]).unwrap();
            });
        }
    });
    assert_eq!(r.batch("main", 10)?.included, ["same"]);
    Ok(())
}
