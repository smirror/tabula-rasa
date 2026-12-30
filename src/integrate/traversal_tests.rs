use super::*;
use crate::store::COMMIT;

fn add(repo: &Repo, name: &str, parents: &[&str], moves: Option<Vec<(Id, Id)>>) -> Result<Id> {
    let mut c = repo.commit(&repo.tip("main")?.head)?;
    c.parents = parents.iter().map(|p| (*p).to_owned()).collect();
    c.message = name.into();
    c.renames = moves;
    repo.put_json(COMMIT, &c)
}

fn compare(repo: &Repo, a: &str, b: &str) -> Result<()> {
    for (head, other) in [(a, b), (b, a)] {
        assert_eq!(
            repo.physical_contains(head, other, false)?,
            repo.physical_contains(head, other, true)?
        );
    }
    let result = |full| {
        repo.merge_base(a, b, full)
            .map(|r| r.map(|m| (m.base, m.left_moves, m.right_moves, m.parallel_amend)))
            .map_err(|e| format!("{e:#}"))
    };
    assert_eq!(result(false), result(true));
    Ok(())
}

#[test]
fn listener_cache_revalidates_bytes_even_with_matching_epoch() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("history");
    let repo = Repo::init(&path)?;
    let root = repo.tip("main")?.head;
    let edge = add(&repo, "intermediate", &[&root], Some(vec![]))?;
    let head = add(&repo, "leaf", &[&edge], Some(vec![]))?;
    let slot = HistorySlot::default();
    let warm = || {
        slot.with_verified(&repo, || {
            assert!(repo.physical_contains(&head, &root, false)?);
            Ok(())
        })
    };
    repo.require_complete(&head)?;
    assert!(repo.certified(repo.epoch()?, &head, COMMIT, "")?);
    let original = repo.get(COMMIT, &edge)?;
    for replacement in [
        None,
        Some((COMMIT, &[0][..])),
        Some((crate::store::BLOB, original.as_slice())),
    ] {
        warm()?;
        let fresh = Repo::open(&path)?;
        slot.with_verified(&fresh, || {
            assert!(fresh.ancestry.borrow().entries.contains_key(&edge));
            compare(&fresh, &root, &head)
        })?;
        // Synthesize an incomplete replacement DB with the same actor/epoch.
        let tmp_copy = tempfile::tempdir()?;
        let replica = tmp_copy.path().join("copy");
        repo.db.checkpoint(&replica)?;
        let copy = Repo::open(&replica)?;
        // Partial copies cannot import local proofs (tools/p19_resume.py).
        for (key, _) in copy
            .db
            .scan::<(String, i64, Option<String>)>("certified", &[])?
        {
            copy.db.delete("certified", &[&key[0]])?;
        }
        if let Some((kind, bytes)) = replacement {
            copy.db.replace_object(&edge, kind, bytes)?;
        } else {
            assert!(copy.db.remove_object(&edge)?);
        }
        copy.db.put("meta", &["epoch"], &repo.epoch()?)?;
        slot.with_verified(&copy, || {
            assert!(copy.ancestry.borrow().entries.is_empty());
            for full in [false, true] {
                assert!(copy.physical_contains(&head, &root, full).is_err());
            }
            Ok(())
        })?;
    }
    warm()?;
    let fresh = Repo::open(&path)?;
    slot.with_verified(&fresh, || {
        assert!(fresh.ancestry.borrow().entries.contains_key(&edge));
        Ok(())
    })?;
    repo.db.replace_object(&edge, COMMIT, &[0])?;
    slot.with_verified(&fresh, || {
        assert!(fresh.ancestry.borrow().entries.is_empty());
        assert!(fresh.physical_contains(&head, &root, false).is_err());
        Ok(())
    })?;
    Ok(())
}

#[test]
fn ordinary_rows_match_walks_across_words_merges_and_legacy_moves() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("dag"))?;
    let root = repo.tip("main")?.head;
    let legacy = add(&repo, "legacy", &[&root], None)?;
    let moved = |name: &str, parent: &str| {
        add(
            &repo,
            name,
            &[parent],
            Some(vec![("old".into(), name.into())]),
        )
    };
    let a = moved("a", &legacy)?;
    let mut b = moved("b", &legacy)?;
    for _ in 0..130 {
        b = add(&repo, "linear", &[&b], Some(vec![]))?;
    }
    let left = add(&repo, "left", &[&a, &b], None)?;
    let right = add(&repo, "right", &[&b, &a], None)?;
    let side = moved("side", &legacy)?;
    let separate = add(&repo, "other", &[], None)?;
    for (l, r) in [
        (&a, &b),
        (&left, &right),
        (&left, &side),
        (&right, &b),
        (&a, &separate),
        (&root, &left),
        (&left, &left),
    ] {
        compare(&repo, l, r)?;
    }
    // Exercise the indexed branch, not just two identical fallback walks.
    let cache = repo.ancestry.borrow();
    let result = cache.ordinary_base(&left, &side, &[])?.unwrap().unwrap();
    assert_eq!(result.base, legacy);
    assert_eq!(result.left_moves.len(), 2);
    assert_eq!(result.right_moves.len(), 1);
    assert!(matches!(
        cache.ordinary_base(&left, &right, &[])?,
        Some(Err(BaseIssue::Multiple))
    ));
    drop(cache);
    let sibling = moved("sibling", &root)?;
    compare(&repo, &a, &sibling)?;
    assert!(repo.merge_base(&a, &sibling, false).is_err());
    Ok(())
}

#[test]
fn warm_rows_still_consult_related_and_unrelated_rewrites() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("events"))?;
    let root = repo.tip("main")?.head;
    let a = add(&repo, "a", &[&root], Some(vec![]))?;
    let b = add(&repo, "b", &[&root], Some(vec![]))?;
    compare(&repo, &a, &b)?;
    let amend = |name: &str| {
        let tip = repo.branch(name, &a)?;
        repo.rewrite(
            name,
            &tip,
            name,
            Edit::Amend {
                message: name.into(),
                draft: None,
            },
        )
    };
    let x = amend("first")?;
    let y = amend("second")?;
    compare(&repo, &a, &b)?;
    compare(&repo, &x.head, &y.head)?;
    let amended = repo.merge_base(&x.head, &y.head, false)?.unwrap();
    assert_eq!(amended.base, a);
    assert!(amended.parallel_amend);
    // An unrelated new producer with a duplicate request must still fail.
    let mut event = repo.relations()?.remove(0).1;
    event.task = "duplicate".into();
    repo.put_json(crate::history::REWRITE, &event)?;
    compare(&repo, &a, &b)?;
    assert!(repo.merge_base(&a, &b, false).is_err());
    Ok(())
}

#[test]
fn warm_fast_forward_checks_deep_missing_or_corrupt_parents_after_epoch_change() -> Result<()> {
    for missing in [true, false] {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("epoch"))?;
        let root = repo.tip("main")?.head;
        let a = add(&repo, "a", &[&root], Some(vec![]))?;
        let b = add(&repo, "b", &[&a], Some(vec![]))?;
        repo.combine("main", &a, &b, false)?;
        if missing {
            assert!(repo.db.remove_object(&root)?);
        } else {
            repo.db.replace_object(&root, COMMIT, &[1])?;
        }
        let failure = |full| {
            let Err(error) = repo.combine("main", &a, &b, full) else {
                panic!("accepted a missing or corrupt deep parent");
            };
            error
        };
        let fast = failure(false);
        let control = failure(true);
        assert_eq!(format!("{fast:#}"), format!("{control:#}"));
        assert_eq!(
            fast.downcast_ref::<crate::gap::Missing>().is_some(),
            missing
        );
    }
    Ok(())
}
