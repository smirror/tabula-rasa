use crate::{Change, File, Repo, Rule, Tip};
use anyhow::Result;

fn save(r: &Repo, key: &str, x: u8) -> Result<Tip> {
    let f = File::plain(vec![x]);
    let plan = r.confirm("work", vec![Change::Put("x".into(), f.clone())])?;
    r.record(&plan, &[], key, key, |_| Ok(f.clone()))
}

#[test]
fn unrelated_amend_preserves_only_ordinary_certificates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("db"))?;
    let old = save(&r, "first", 1)?;
    let original = save(&r, "second", 2)?;
    r.require_complete(&original.head)?;
    let amended = r.rewrite(
        "work",
        &original,
        "edit",
        crate::Edit::Amend {
            message: "side branch".into(),
            draft: None,
        },
    )?;
    r.take_stats();
    r.require_complete(&original.head)?;
    assert_eq!(r.take_stats().commit_reads, 0);
    r.require_complete(&amended.head)?;
    assert!(!r.certified(r.epoch()?, &amended.head, crate::store::COMMIT, "")?);
    let next = save(&r, "child", 3)?;
    r.require_complete(&next.head)?;
    assert!(!r.certified(r.epoch()?, &next.head, crate::store::COMMIT, "")?);
    assert!(r.db.remove_object(&old.head)?);
    assert!(r.require_complete(&original.head).is_err());
    assert!(r.require_complete(&next.head).is_err());
    Ok(())
}

#[test]
fn admission_checks_integrity_independently_of_the_inventory_limit() -> Result<()> {
    // Scale only the threshold. Use the real publication, export and
    // submission paths, with a previously certified parent in every case.
    for offset in [-1_i64, 0, 1] {
        for mutation in ["valid", "corrupt", "missing"] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("db");
            let mut r = Repo::init(&db)?;
            let first = save(&r, "first", 1)?;
            let old = r.index(&first.head)?["x"].data.clone();
            let c = r.propose("main", &first.head)?;
            let args = ["/usr/bin/true".into()];
            let paths = ["x".into()];
            let expected = r.adopt(&r.verify(&c, &paths, &args)?, "seed")?;
            let next = save(&r, "second", 2)?;
            let count = r.send(&next.head, std::io::sink())?;
            let c = r.propose("main", &next.head)?;
            let proof = r.verify(&c, &paths, &args)?;
            r.transfer_limit = (count as i64 + offset) as usize;
            assert!(r.audit_full(&first.head).is_ok());
            let other = Repo::open(&db)?;
            match mutation {
                "missing" => assert!(other.db.remove_object(&old)?),
                "corrupt" => other.db.replace_object(&old, "blob", &[0xfe])?,
                _ => {}
            }
            let ok = mutation == "valid";
            assert_eq!(r.audit_full(&next.head).is_ok(), ok);
            assert_eq!(
                r.send(&next.head, std::io::sink()).is_ok(),
                ok && offset >= 0
            );
            assert_eq!(
                r.submit("main", &next.head, "entry", &[]).is_ok(),
                ok,
                "{mutation} {offset}"
            );
            assert_eq!(r.status("main", "entry")?.is_some(), ok);
            assert_eq!(r.adopt(&proof, "next").is_ok(), ok, "{mutation} {offset}");
            if ok {
                assert_eq!(r.tip("main")?.head, next.head);
                r.audit_full(&next.head)?;
            } else {
                assert_eq!(r.tip("main")?, expected);
            }
        }
    }
    Ok(())
}

#[test]
fn segmented_history_can_cross_the_inventory_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut src = Repo::init(dir.path().join("src"))?;
    let path = dir.path().join("dst");
    let mut dst = Repo::init(&path)?;
    let initial = dst.tip("main")?;
    let one = save(&src, "one", 1)?;
    let two = save(&src, "two", 2)?;
    let three = save(&src, "three", 3)?;
    let four = save(&src, "four", 4)?;
    let mut bundle = vec![];
    let n = src.send(&one.head, &mut bundle)?;
    assert!(src.send(&four.head, std::io::sink())? > n);
    dst.transfer_limit = n - 1;
    assert!(dst.receive(bundle.as_slice(), "seed").is_err());
    assert!(dst.sync_from(&src, &one.head, "seed", None).is_err());
    assert!(dst.commit(&one.head).is_err());
    src.transfer_limit = n;
    dst.transfer_limit = n;
    // The source already contains more than n objects, but this exact
    // inventory still fits. Larger full manifests stay unavailable.
    assert!(dst.sync_from(&src, &one.head, "seed", None)?.complete);
    assert!(src.send(&two.head, std::io::sink()).is_err());
    assert!(dst.sync_from(&src, &two.head, "full", Some(1)).is_err());
    let part = dst.sync_since(&src, &one.head, &three.head, "segment", Some(1))?;
    assert!(!part.complete && part.remaining == 1);
    assert!(dst.commit(&two.head).is_err());
    assert!(dst.submit("main", &three.head, "entry", &[]).is_err());
    assert_eq!(dst.status("main", "entry")?, None);
    drop(dst);

    let mut dst = Repo::open(&path)?;
    dst.transfer_limit = n;
    // The certified base fits one step. Final admission needs more and
    // must roll back both commits, not just leave the receipt unfinished.
    dst.walk_limits.steps = 1;
    let resume = |r: &Repo| r.sync_since(&src, &one.head, &three.head, "segment", None);
    assert!(resume(&dst).unwrap_err().to_string().contains("work limit"));
    assert!(dst.commit(&two.head).is_err());
    assert!(dst.commit(&three.head).is_err());
    assert_eq!(dst.tip("main")?, initial);
    dst.walk_limits = Default::default();
    let done = resume(&dst)?;
    assert!(done.complete && !done.replay && done.blobs == 0);
    assert!(resume(&dst)?.replay);
    // Here even the *base* exceeds the full inventory limit.
    assert!(
        dst.sync_since(&src, &three.head, &four.head, "last", None)?
            .complete
    );
    dst.audit_full(&four.head)?;
    assert!(dst.send(&four.head, std::io::sink()).is_err());
    let old_blob = src.index(&one.head)?["x"].data.clone();
    let mut parent = initial.head.clone();
    for (i, tip) in [one, two, three, four].into_iter().enumerate() {
        assert_eq!(dst.commit(&tip.head)?.parents, [parent]);
        assert_eq!(dst.read(&tip.head, "x")?, File::plain(vec![(i + 1) as u8]));
        parent = tip.head;
    }
    let pending = dst.submit("main", &parent, "entry", &[])?;
    assert_eq!(dst.submit("main", &parent, "entry", &[])?, pending);
    let candidate = dst.batch("main", 1)?.candidate.unwrap();
    let proof = dst
        .verify_rule(&candidate, &Rule::nonempty("x"), None)?
        .proof;
    dst.walk_limits.time = std::time::Duration::ZERO;
    assert!(
        dst.adopt(&proof, "publish")
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    assert_eq!(dst.tip("main")?, initial);
    dst.walk_limits = Default::default();
    // Losing an ancestor after verification invalidates the cached head,
    // even though the current file is still readable. Preserve the receipt.
    assert!(dst.db.remove_object(&old_blob)?);
    assert!(dst.adopt(&proof, "publish").is_err());
    dst.db.replace_object(&old_blob, "blob", &[0xfe])?;
    assert!(dst.adopt(&proof, "publish").is_err());
    assert_eq!(dst.tip("main")?, initial);
    assert_eq!(dst.status("main", "entry")?, Some(pending));
    dst.db.replace_object(&old_blob, "blob", &[1])?;
    dst.audit_full(&parent)?;
    let tip = dst.adopt(&proof, "publish")?;
    assert_eq!(tip.head, parent);
    assert_eq!(tip.generation, initial.generation + 1);
    assert_eq!(dst.adopt(&proof, "publish")?, tip);
    assert_eq!(dst.status("main", "entry")?.unwrap().adopted, Some(tip));
    Ok(())
}

#[test]
fn cold_base_can_be_rechecked_in_segments() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = Repo::init(dir.path().join("src"))?;
    let mut dst = Repo::init(dir.path().join("dst"))?;
    let root = src.tip("work")?;
    let one = save(&src, "one", 1)?;
    let two = save(&src, "two", 2)?;
    let three = save(&src, "three", 3)?;
    // Enough space for the first commit with its ancestors, or for
    // one new commit with an already certified parent, but not two.
    dst.walk_limits.states = src.send(&one.head, std::io::sink())?;
    let deliver =
        |base: &Tip, next: &Tip, key: &str| dst.sync_since(&src, &base.head, &next.head, key, None);
    assert!(deliver(&root, &one, "first")?.complete);
    assert!(deliver(&one, &two, "second")?.complete);
    dst.gc_apply(&dst.gc_plan()?.token)?;
    let error = deliver(&two, &three, "third").unwrap_err();
    assert!(format!("{error:#}").contains("state limit"));
    assert!(dst.commit(&three.head).is_err());
    // Replaying the second segment checks its base and rebuilds the
    // certificate for 'one'. No missing body needs to be fetched.
    let replay = deliver(&one, &two, "second")?;
    assert!(replay.complete && replay.replay && replay.blobs == 0);
    let resumed = deliver(&two, &three, "third")?;
    assert!(resumed.complete && !resumed.replay);
    assert_eq!(dst.tip("main")?, root);
    Ok(())
}

#[test]
fn state_budget_counts_aliases_and_never_certifies_a_partial_walk() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut repo = Repo::init(dir.path().join("db"))?;
    // Equal leaves share one node and blob, but each path must be validated.
    let f = File::plain(vec![1]);
    let changes = ["x", "y"].map(|path| Change::Put(path.into(), f.clone()));
    let plan = repo.confirm("work", changes.into())?;
    let head = repo
        .record(&plan, &[], "one", "one", |_| Ok(f.clone()))?
        .head;
    let count = repo.send(&head, std::io::sink())?;
    // At peak the second path is tracked as an alias and its already
    // visited blob is queued again. Neither adds a distinct object.
    repo.walk_limits.states = count + 1;
    let err = repo.submit("main", &head, "entry", &[]).unwrap_err();
    assert!(err.to_string().contains("state limit"));
    assert_eq!(repo.status("main", "entry")?, None);
    assert!(!repo.certified(repo.epoch()?, &head, crate::store::COMMIT, "")?);
    repo.walk_limits.states = count + 2;
    repo.submit("main", &head, "entry", &[])?;
    // Adding unrelated objects must not force a recount. A full audit
    // bypasses the certificate and cannot fit the same work budget.
    repo.transfer_limit = 1;
    save(&repo, "unrelated", 2)?;
    repo.walk_limits.steps = 1;
    repo.require_complete(&head)?;
    assert!(repo.audit_full(&head).is_err());
    Ok(())
}
