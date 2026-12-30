use anyhow::Result;
use tabula_rasa::{Change, Edit, File, Repo, Tip};
fn put(p: &str, x: u8) -> Change<Vec<u8>> {
    Change::Put(p.into(), File::plain(vec![x]))
}
fn save(r: &Repo, name: &str, key: &str, edits: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    let plan = r.confirm(name, edits.clone())?;
    r.record(&plan, &[], key, key, |p| {
        Ok(edits
            .iter()
            .find_map(|c| match c {
                Change::Put(k, f) if k == p => Some(f.clone()),
                _ => None,
            })
            .unwrap())
    })
}
fn publish(r: &Repo, t: &Tip, k: &str) -> Result<Tip> {
    let c = r.propose("main", &t.head)?;
    let p = r.verify(&c, &["check".into()], &["/usr/bin/true".into()])?;
    r.adopt(&p, k)
}
#[test]
fn same_candidate_or_conflict_as_full_indexes() -> Result<()> {
    use Change::{Delete, Rename};
    for (left, right, ok) in [
        (put("x", 3), put("q", 8), true),
        (put("x", 3), put("x", 3), true),
        (put("x", 3), put("x", 4), false),
        (Delete("x".into()), put("q", 4), true),
        (Delete("x".into()), put("x", 4), false),
        (Rename("x".into(), "m".into()), put("q", 8), true),
        (Rename("x".into(), "m".into()), Delete("x".into()), false),
        (
            Rename("x".into(), "m".into()),
            Rename("x".into(), "m".into()),
            true,
        ),
        (put("dir", 3), put("dir/a", 8), false),
    ] {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("db"))?;
        let base = save(
            &r,
            "work",
            "seed",
            vec![put("x", 1), put("check", 2), put("unchanged/u", 5)],
        )?;
        publish(&r, &base, "initial")?;
        r.branch("peer", &base.head)?;
        let a = save(&r, "work", "a", vec![left])?;
        let b = save(&r, "peer", "b", vec![right])?;
        let a = r.rewrite(
            "work",
            &a,
            "fix",
            Edit::Amend {
                message: "fix".into(),
                draft: None,
            },
        )?;
        for (target, src) in [("work", &b), ("peer", &a)] {
            let before = r.tip(target)?;
            let fast = r.propose(target, &src.head);
            let control = r.propose_full(target, &src.head);
            assert_eq!(fast.is_ok(), ok, "{fast:?}");
            assert_eq!(control.is_ok(), ok, "{control:?}");
            if ok {
                assert_eq!(fast?, control?);
            }
            assert_eq!(r.tip(target)?, before);
        }
    }
    Ok(())
}
#[test]
fn destructive_changes_invalidate_historical_proofs_across_handles() -> Result<()> {
    for mutation in ["replace", "remove", "remove-and-reinsert"] {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("db");
        let r = Repo::init(&db)?;
        let old = save(&r, "work", "seed", vec![put("check", 1), put("secret", 2)])?;
        let id = r.index(&old.head)?["secret"].data.clone();
        let published = publish(&r, &old, "first")?;
        let next = save(&r, "work", "next", vec![Change::Delete("secret".into())])?;
        let c = r.propose("main", &next.head)?;
        let p = r.verify(&c, &["check".into()], &["/usr/bin/true".into()])?;
        let other = Repo::open(&db)?;
        if mutation != "replace" {
            assert!(other.db.remove_object(&id)?);
        }
        if mutation != "remove" {
            other.db.replace_object(&id, "blob", &[1])?;
        }
        assert!(r.adopt(&p, "must-not-publish").is_err());
        assert_eq!(r.tip("main")?, published);
        assert!(r.audit_full(&next.head).is_err());
        assert!(r.submit("main", &next.head, "broken", &[]).is_err());
        drop(other);
        drop(r);
        assert!(Repo::open(&db)?.adopt(&p, "retry").is_err());
    }
    Ok(())
}
#[test]
fn replacement_under_a_committed_certificate_chunk_is_not_trusted() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let initial = r.tip("main")?;
    let seed = save(
        &r,
        "work",
        "seed",
        (0..3500_u32)
            .map(|i| {
                Change::Put(
                    format!("files/{i:04}"),
                    File::plain(i.to_be_bytes().to_vec()),
                )
            })
            .collect(),
    )?;
    let c = r.propose("main", &seed.head)?;
    let p = r.verify(&c, &["files/0000".into()], &["/usr/bin/true".into()])?;
    r.db.fail_after("certified", 4096);
    assert!(r.submit("main", &seed.head, "entry", &[]).is_err());
    drop(r);
    let other = Repo::open(&db)?;
    let certificates = other
        .db
        .scan::<(String, i64, Option<String>)>("certified", &[])?;
    assert_eq!(certificates.len(), 4096);
    // Replace a unique blob whose containing leaf, but not the blob itself,
    // was in the first committed chunk.
    let mut child = None;
    for (key, (kind, _, _)) in certificates {
        if kind != "node" {
            continue;
        }
        let (_, bytes) = other.db.object(&key[0])?.unwrap();
        let node: serde_json::Value = serde_json::from_slice(&bytes)?;
        if let Some(id) = node["file"]["data"].as_str()
            && !other.db.contains("certified", &[id])?
        {
            assert_eq!(other.db.object(id)?.unwrap().0, "blob");
            child = Some(id.to_owned());
            break;
        }
    }
    other.db.replace_object(&child.unwrap(), "blob", &[1])?;
    drop(other);
    let reopened = Repo::open(&db)?;
    assert!(reopened.audit_full(&seed.head).is_err());
    assert!(reopened.submit("main", &seed.head, "entry", &[]).is_err());
    assert!(reopened.adopt(&p, "publish").is_err());
    assert!(reopened.status("main", "entry")?.is_none());
    assert_eq!(reopened.tip("main")?, initial);
    Ok(())
}

#[test]
fn replacement_invalidates_ancestor_proofs_once_across_reopens() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let seed = save(&r, "work", "seed", vec![put("input", 4)])?;
    r.submit("main", &seed.head, "before", &[])?;
    let before = r.db.required::<i64>("meta", &["epoch"])?;
    let blob = &r.index(&seed.head)?["input"].data;
    assert!(r.db.delete("certified", &[blob])?);
    r.db.replace_object(blob, "blob", &[0xff])?;
    assert_eq!(r.db.required::<i64>("meta", &["epoch"])?, before + 1);
    drop(r);
    assert!(
        Repo::open(&db)?
            .submit("main", &seed.head, "after", &[])
            .is_err()
    );
    let reopened = Repo::open(&db)?;
    assert_eq!(reopened.db.required::<i64>("meta", &["epoch"])?, before + 1);
    Ok(())
}

#[test]
fn sparse_equal_subtree_is_not_proof_and_metadata_is_not_content() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    let seed = save(
        &a,
        "work",
        "base",
        vec![put("x", 1), put("y", 2), put("z", 3)],
    )?;
    a.branch("right", &seed.head)?;
    let left = save(&a, "work", "one", vec![put("x", 4)])?;
    let right = save(&a, "right", "two", vec![put("y", 5)])?;
    for t in [&seed, &left, &right] {
        b.fetch_paths(&a, &t.head, &["x".into(), "y".into()])?;
    }
    b.branch("left", &left.head)?;
    assert!(b.propose("left", &right.head).is_err());
    assert!(b.propose_full("left", &right.head).is_err());
    b.fetch_index(&a, &seed.head)?;
    let c = b.propose("left", &right.head)?;
    assert_eq!(b.propose_full("left", &right.head)?, c);
    let merged = b.candidate(&c)?.head;
    assert!(b.submit("main", &merged, "publish", &[]).is_err());
    b.fetch_body(&a, &seed.head, "z")?;
    b.submit("main", &merged, "publish", &[])?;
    b.audit_full(&merged)?;
    Ok(())
}
#[test]
fn repeated_publication_reuses_common_nodes_and_prior_commits() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let mut initial = vec![put("check", 1)];
    initial.extend((0..500).map(|i| put(&format!("folder/{i}"), i as u8)));
    let seed = save(&r, "work", "seed", initial)?;
    r.take_stats();
    publish(&r, &seed, "first")?;
    let cold = r.take_stats();
    drop(r);
    let r = Repo::open(&db)?;
    let next = save(
        &r,
        "work",
        "edit",
        vec![Change::Put("check".into(), File::plain(vec![9, 9]))],
    )?;
    let c = r.propose("main", &next.head)?;
    let p = r.verify(&c, &["check".into()], &["/usr/bin/true".into()])?;
    r.take_stats();
    r.adopt(&p, "second")?;
    let warm = r.take_stats();
    r.audit_full(&next.head)?;
    let full = r.take_stats();
    assert!(cold.node_reads > 200 && full.node_reads > 200);
    assert!(
        warm.node_reads < 12 && warm.blob_bytes_read == 2 && warm.commit_reads < full.commit_reads,
        "warm={warm:?} full={full:?}"
    );
    Ok(())
}
