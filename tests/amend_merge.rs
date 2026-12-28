//! History editing preserves a logical common predecessor even if it does not
//! appear on the physical parent chain. Test both directions and replica layouts.
use anyhow::Result;
use tabula_rasa::{Change, Edit, File, Repo, Tip};

#[derive(Clone, Copy, Debug)]
enum Action {
    Move,
    OtherMove,
    Delete,
    Edit,
    Independent,
}

fn record(r: &Repo, task: &str, key: &str, op: Change<Vec<u8>>) -> Result<Tip> {
    let value = match &op {
        Change::Put(_, f) => Some(f.clone()),
        _ => None,
    };
    let plan = r.confirm(task, vec![op])?;
    r.record(&plan, &[], key, key, |_| Ok(value.clone().unwrap()))
}
fn put(path: &str, v: u8) -> Change<Vec<u8>> {
    Change::Put(path.into(), File::plain(vec![v]))
}
fn copy(from: &Repo, to: &Repo, t: &Tip, key: &str) -> Result<()> {
    let mut bytes = vec![];
    from.send(&t.head, &mut bytes)?;
    assert_eq!(to.receive(&bytes[..], key)?, t.head);
    Ok(())
}
fn correction(r: &Repo, task: &str, base: &Tip, action: Action) -> Result<Tip> {
    let target = r.branch(task, &base.head)?;
    let draft = format!("draft-{task}");
    r.branch(&draft, &base.head)?;
    let op = match action {
        Action::Move => Change::Rename("x".into(), "y".into()),
        Action::OtherMove => Change::Rename("x".into(), "z".into()),
        Action::Edit => put("x", 2),
        Action::Delete => Change::Delete("x".into()),
        Action::Independent => put("extra", 3),
    };
    let child = record(r, &draft, &draft, op)?;
    r.rewrite(
        task,
        &target,
        &format!("fix-{task}"),
        Edit::Amend {
            message: task.into(),
            draft: Some(child.head),
        },
    )
}

fn compare(r: &Repo, old: &Tip, one: &Tip, two: &Tip, success: bool) -> Result<()> {
    let before_main = r.tip("main")?;
    let one_index = r.index(&one.head)?;
    let two_index = r.index(&two.head)?;
    for (name, here, there) in [("forward", one, two), ("reverse", two, one)] {
        let initial = r.branch(name, &here.head)?;
        let candidate = r.propose(name, &there.head);
        assert_eq!(r.tip(name)?, initial);
        if success {
            let id = candidate?;
            let c = r.candidate(&id)?;
            assert_eq!(
                c.base, old.head,
                "compare at the pre-amend version, not its parent"
            );
            // The successful cases are identical operations or the second
            // branch adding an independent file. A deletion must stay deleted.
            let mut expected = one_index.clone();
            if let Some(file) = two_index.get("extra") {
                expected.insert("extra".into(), file.clone());
            }
            assert_eq!(r.index(&c.head)?, expected);
            let present = expected.keys().cloned().collect::<Vec<_>>();
            let absent = ["x", "y"]
                .into_iter()
                .filter(|p| !expected.contains_key(*p))
                .map(String::from)
                .collect::<Vec<_>>();
            let check = if expected.contains_key("x") {
                "test -s x"
            } else {
                "test ! -e x"
            };
            let proof = r.verify_inputs(
                &id,
                &present,
                &absent,
                &["/bin/sh".into(), "-ec".into(), check.into()],
            )?;
            let tip = r.adopt(&proof, name)?;
            assert_eq!(r.index(&tip.head)?, expected);
            assert_eq!(
                r.commit(&tip.head)?.parents,
                [here.head.clone(), there.head.clone()]
            );
        } else {
            let err = candidate.expect_err("incompatible edits must not produce a candidate");
            assert!(err.to_string().contains("conflict"), "{err:#}");
            assert_eq!(r.tip(name)?, initial);
        }
        assert_eq!(r.index(&one.head)?, one_index);
        assert_eq!(r.index(&two.head)?, two_index);
        assert_eq!(r.tip("main")?, before_main);
        assert_eq!(r.read(&old.head, "x")?.data, [1]);
    }
    Ok(())
}
fn run_case(left: Action, right: Action, success: bool) -> Result<()> {
    for distributed in [false, true] {
        let dir = tempfile::tempdir()?;
        let a = Repo::init(dir.path().join("a"))?;
        let b = Repo::init(dir.path().join("b"))?;
        let base = record(&a, "work", "base", put("x", 1))?;
        let other = if distributed {
            copy(&a, &b, &base, "seed")?;
            &b
        } else {
            &a
        };
        let one = correction(&a, "a", &base, left)?;
        let two = correction(other, "b", &base, right)?;
        if distributed {
            copy(&a, &b, &one, "from-a")?;
            copy(&b, &a, &two, "from-b")?;
            compare(&b, &base, &one, &two, success)?;
        }
        compare(&a, &base, &one, &two, success)?;
        assert_eq!(a.tip("a")?, one);
        assert_eq!(other.tip("b")?, two);
        let alternatives = a.successors(&base.head)?;
        assert_eq!(alternatives.len(), 2);
        for tip in [&one, &two] {
            assert!(alternatives.iter().any(|edit| edit.result == *tip));
        }
    }
    Ok(())
}
#[test]
fn parallel_move_delete() -> Result<()> {
    run_case(Action::Move, Action::Delete, false)
}
#[test]
fn parallel_edit_delete() -> Result<()> {
    run_case(Action::Edit, Action::Delete, false)
}
#[test]
fn parallel_divergent_moves_and_edits() -> Result<()> {
    for right in [Action::OtherMove, Action::Edit] {
        run_case(Action::Move, right, false)?;
    }
    Ok(())
}
#[test]
fn parallel_matching_and_independent() -> Result<()> {
    for left in [Action::Move, Action::Edit, Action::Delete] {
        for right in [left, Action::Independent] {
            run_case(left, right, true)?;
        }
    }
    Ok(())
}
#[test]
fn unknown_producer_no_candidate_then_conflict_even_below_followups() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = Repo::init(dir.path().join("a"))?;
    let b = Repo::init(dir.path().join("b"))?;
    let base = record(&a, "work", "base", put("x", 1))?;
    let one = correction(&a, "a", &base, Action::Edit)?;
    let two = correction(&a, "b", &base, Action::Delete)?;
    // Entire trees are available; what is missing is the operation relation.
    b.fetch_paths(&a, &one.head, &["x".into()])?;
    b.fetch_index(&a, &two.head)?;
    let left = b.branch("left", &one.head)?;
    let right = b.branch("right", &two.head)?;
    for stage in 0..=2 {
        let reason = match stage {
            0 => "missing rewrite",
            1 => {
                copy(&a, &b, &one, "first")?;
                "missing rewrite"
            }
            _ => {
                copy(&a, &b, &two, "second")?;
                "conflict"
            }
        };
        for (task, source) in [("left", &two), ("right", &one)] {
            let err = b.propose(task, &source.head).unwrap_err();
            assert!(format!("{err:#}").contains(reason), "{err:#}");
            assert_eq!(b.tip("left")?, left);
            assert_eq!(b.tip("right")?, right);
        }
    }
    let t1 = record(&a, "a", "later-a", put("p", 8))?;
    let t2 = record(&a, "b", "later-b", put("q", 9))?;
    copy(&a, &b, &t1, "first-child")?;
    copy(&a, &b, &t2, "second-child")?;
    compare(&b, &base, &t1, &t2, false)
}

#[test]
fn inherited_rename_is_not_a_new_move_and_logical_edges_are_not_fast_forwards() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    record(&r, "work", "first", put("src", 1))?;
    let old = record(&r, "work", "move", Change::Rename("src".into(), "x".into()))?;
    let one = correction(&r, "one", &old, Action::Edit)?;
    let two = correction(&r, "two", &old, Action::Independent)?;
    compare(&r, &old, &one, &two, true)?;
    let candidate = r.candidate(&r.propose("work", &one.head)?)?;
    assert_eq!(candidate.base, old.head);
    assert_eq!(r.read(&candidate.head, "x")?.data, [2]);
    assert_eq!(r.commit(&candidate.head)?.parents, [old.head, one.head]);
    Ok(())
}

#[test]
fn merged_and_published_move_still_conflicts_with_a_remote_deletion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = Repo::init(dir.path().join("a"))?;
    let b = Repo::init(dir.path().join("b"))?;
    let old = record(&a, "work", "base", put("x", 1))?;
    copy(&a, &b, &old, "seed")?;
    let moved = correction(&a, "move", &old, Action::Move)?;
    let deleted = correction(&b, "delete", &old, Action::Delete)?;
    let other = record(&a, "work", "more", put("extra", 3))?;
    let check = |task, source: &Tip| -> Result<Tip> {
        let id = a.propose(task, &source.head)?;
        let proof = a.verify_inputs(
            &id,
            &["y".into(), "extra".into()],
            &["x".into()],
            &["/bin/test".into(), "-s".into(), "y".into()],
        )?;
        a.adopt(&proof, &format!("adopt-{task}"))
    };
    let merged = check("move", &other)?;
    let published = check("main", &merged)?;
    copy(&a, &b, &published, "published")?;
    copy(&b, &a, &deleted, "deleted")?;
    for (r, name, current, source) in [
        (&a, "main", &published, &deleted),
        (&b, "delete", &deleted, &published),
    ] {
        assert!(
            r.propose(name, &source.head)
                .unwrap_err()
                .to_string()
                .contains("conflict")
        );
        assert_eq!(r.tip(name)?, *current);
        assert_eq!(r.read(&published.head, "y")?.data, [1]);
        assert_eq!(r.read(&published.head, "extra")?.data, [3]);
        assert_eq!(r.read(&moved.head, "y")?.data, [1]);
        assert!(r.index(&deleted.head)?.is_empty());
        assert_eq!(r.successors(&old.head)?.len(), 2);
    }
    Ok(())
}

#[test]
fn follow_full_split_and_squash_but_never_infer_an_input_for_half_a_split() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = Repo::init(dir.path().join("a"))?;
    let b = Repo::init(dir.path().join("b"))?;
    let old = record(&a, "work", "base", put("x", 1))?;
    let deleted = correction(&a, "drop", &old, Action::Delete)?;
    correction(&a, "move", &old, Action::Move)?;
    let more = record(&a, "move", "more", put("extra", 3))?;
    let joined = a.rewrite(
        "move",
        &more,
        "join",
        Edit::Squash {
            message: "join".into(),
        },
    )?;
    let full = a.rewrite(
        "move",
        &joined,
        "split",
        Edit::Split {
            first: vec!["extra".into()],
        },
    )?;
    copy(&a, &b, &full, "split")?;
    copy(&a, &b, &deleted, "delete")?;
    compare(&b, &old, &full, &deleted, false)?;
    let first = b.commit(&full.head)?.parents.remove(0);
    for (name, target, source) in [
        ("half", &first, &deleted.head),
        ("drop", &deleted.head, &first),
    ] {
        let before = b.branch(name, target)?;
        assert!(
            b.propose(name, source)
                .unwrap_err()
                .to_string()
                .contains("incomplete split")
        );
        assert_eq!(b.tip(name)?, before);
    }
    Ok(())
}
