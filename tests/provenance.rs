//! A matching snapshot is not sufficient evidence of the operations that led to it.
use anyhow::Result;
use tabula_rasa::{
    Change,
    Change::{Delete, Put, Rename},
    Edit, File, Repo, Tip,
};

fn put(p: &str, byte: u8) -> Change<Vec<u8>> {
    Put(p.into(), File::plain(vec![byte]))
}
fn mv(a: &str, b: &str) -> Change<Vec<u8>> {
    Rename(a.into(), b.into())
}
fn save(r: &Repo, task: &str, key: &str, edits: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    let files = edits
        .iter()
        .filter_map(|op| match op {
            Put(path, f) => Some((path.clone(), f.clone())),
            _ => None,
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let p = r.confirm(task, edits)?;
    r.record(&p, &[], key, "", |path| Ok(files[path].clone()))
}
fn bundle(r: &Repo, t: &Tip) -> Result<Vec<u8>> {
    let mut data = vec![];
    r.send(&t.head, &mut data)?;
    Ok(data)
}
fn amend(r: &Repo, task: &str, t: &Tip, key: &str) -> Result<Tip> {
    r.rewrite(
        task,
        t,
        key,
        Edit::Amend {
            message: key.into(),
            draft: None,
        },
    )
}

#[test]
fn partial_relay_requires_exact_rewrite_dependencies() -> Result<()> {
    // R04/R07: fetch all bytes through either partial protocol. Receiving one
    // competing correction must not satisfy the other's provenance requirement.
    for fetch_by_path in [false, true] {
        let tmp = tempfile::tempdir()?;
        let source = Repo::init(tmp.path().join("source"))?;
        let relay = Repo::init(tmp.path().join("relay"))?;
        let peer = Repo::init(tmp.path().join("peer"))?;
        let seed = save(&source, "work", "seed", vec![put("x", 1)])?;
        let other = source.branch("other", &seed.head)?;
        let a = amend(&source, "work", &seed, "a")?;
        let b = amend(&source, "other", &other, "b")?;
        for t in [&seed, &a, &b] {
            if fetch_by_path {
                relay.fetch_paths(&source, &t.head, &["x".into()])?;
            } else {
                relay.fetch_index(&source, &t.head)?;
                relay.fetch_body(&source, &t.head, "x")?;
            }
            assert_eq!(relay.read(&t.head, "x")?, File::plain(vec![1]));
        }
        assert!(bundle(&relay, &seed).is_ok());
        let initial = relay.tip("main")?;
        let c = relay.propose("main", &a.head)?;
        let proof = relay.verify(
            &c,
            &["x".into()],
            &["/bin/test".into(), "-s".into(), "x".into()],
        )?;
        assert!(
            bundle(&relay, &a).is_err(),
            "all bytes but no rewrite relation"
        );
        assert!(relay.adopt(&proof, "publish").is_err());
        assert_eq!(relay.tip("main")?, initial);
        relay.receive(&bundle(&source, &b)?[..], "b")?;
        assert!(bundle(&relay, &a).is_err(), "wrong alternative");
        relay.receive(&bundle(&source, &a)?[..], "a")?;
        assert_eq!(relay.adopt(&proof, "publish")?.head, a.head);
        for (key, t) in [("a", &a), ("b", &b)] {
            let bytes = bundle(&relay, t)?;
            assert_eq!(peer.receive(&bytes[..], key)?, t.head);
            assert_eq!(peer.receive(&bytes[..], key)?, t.head);
        }
        let successors = peer.successors(&seed.head)?;
        assert_eq!(successors.len(), 2);
        for t in [&a, &b] {
            assert!(successors.iter().any(|e| e.result == *t));
        }
        assert_eq!(peer.read(&seed.head, "x")?, File::plain(vec![1]));
        assert_eq!(peer.tip("main")?, initial);
    }
    Ok(())
}

#[test]
fn incomplete_rewrite_in_parent_stops_export_of_descendants() -> Result<()> {
    for split in [false, true] {
        let tmp = tempfile::tempdir()?;
        let a = Repo::init(tmp.path().join("a"))?;
        let b = Repo::init(tmp.path().join("b"))?;
        let first = save(&a, "work", "seed", vec![put("x", 1), put("y", 2)])?;
        let edit = if split {
            Edit::Split {
                first: vec!["x".into()],
            }
        } else {
            Edit::Amend {
                draft: None,
                message: "edit".into(),
            }
        };
        let changed = a.rewrite("work", &first, "rewrite", edit)?;
        let tip = save(&a, "work", "child", vec![put("x", 3)])?;
        for id in &a.successors(&first.head)?[0].new {
            b.fetch_paths(&a, id, &["x".into(), "y".into()])?;
        }
        b.fetch_paths(&a, &tip.head, &["x".into(), "y".into()])?;
        assert!(bundle(&b, &tip).is_err());
        b.receive(&bundle(&a, &changed)?[..], "complete")?;
        let c = Repo::init(tmp.path().join("c"))?;
        c.receive(&bundle(&b, &tip)?[..], "again")?;
        assert_eq!(c.successors(&first.head)?[0].result, changed);
        assert_eq!(c.read(&tip.head, "x")?.data, [3]);
    }
    Ok(())
}

#[test]
fn relay_content_amend_split_and_squash_with_required_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    let c = Repo::init(tmp.path().join("c"))?;
    let seed = save(&a, "work", "seed", vec![put("x", 1), put("y", 2)])?;
    a.branch("draft", &seed.head)?;
    let draft = save(&a, "draft", "fix", vec![put("x", 9)])?;
    let changed = a.rewrite(
        "work",
        &seed,
        "amend",
        Edit::Amend {
            message: "correct".into(),
            draft: Some(draft.head.clone()),
        },
    )?;
    let split = a.rewrite(
        "work",
        &changed,
        "split",
        Edit::Split {
            first: vec!["x".into()],
        },
    )?;
    let joined = a.rewrite(
        "work",
        &split,
        "squash",
        Edit::Squash {
            message: "combined".into(),
        },
    )?;
    let first = a.commit(&split.head)?.parents[0].clone();
    assert!(
        a.send(&first, vec![]).is_err(),
        "do not implicitly publish the rest of the split"
    );
    b.receive(&bundle(&a, &joined)?[..], "first")?;
    c.receive(&bundle(&b, &joined)?[..], "second")?;
    for t in [&seed, &draft, &changed, &split, &joined] {
        assert_eq!(a.index(&t.head)?, c.index(&t.head)?);
    }
    for (old, next) in [(&seed, &changed), (&changed, &split), (&split, &joined)] {
        assert_eq!(c.successors(&old.head)?[0].result, *next);
    }
    Ok(())
}

#[test]
fn rename_merge_matrix_in_both_directions() -> Result<()> {
    let cases = [
        ("same", mv("x", "y"), true),
        ("divergent", mv("x", "z"), false),
        ("delete", Delete("x".into()), false),
        ("edit", put("x", 8), false),
        ("add same bytes", put("y", 1), false),
        ("two sources same bytes", mv("same", "y"), false),
        ("independent", put("unrelated", 9), true),
    ];
    for (case, right, ok) in cases {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("db"))?;
        let base = save(&r, "work", "seed", vec![put("x", 1), put("same", 1)])?;
        r.branch("other", &base.head)?;
        let a = save(&r, "work", "left", vec![mv("x", "y")])?;
        let b = save(&r, "other", "right", vec![right])?;
        for (task, from, source) in [("work", &a, &b), ("other", &b, &a)] {
            let attempt = r.propose(task, &source.head);
            assert_eq!(attempt.is_ok(), ok, "{case} target={task}: {attempt:?}");
            assert_eq!(r.tip(task)?, *from);
            if ok {
                let target = format!("adopt-{task}");
                r.branch(&target, &from.head)?;
                let c = r.propose(&target, &source.head)?;
                let proof = r.verify_inputs(
                    &c,
                    &["y".into()],
                    &["x".into()],
                    &["/bin/test".into(), "-s".into(), "y".into()],
                )?;
                let result = r.adopt(&proof, &format!("publish-{task}"))?;
                assert_eq!(r.read(&result.head, "y")?.data, [1]);
                if case == "independent" {
                    assert_eq!(r.read(&result.head, "unrelated")?.data, [9]);
                }
            } else {
                assert!(attempt.unwrap_err().to_string().contains("conflict"));
            }
        }
        assert_eq!(r.tip("work")?, a);
        assert_eq!(r.tip("other")?, b);
        assert_eq!(r.read(&base.head, "x")?.data, [1]);
        assert_eq!(r.read(&a.head, "y")?.data, [1]);
        r.index(&b.head)?;
    }
    Ok(())
}

#[test]
fn rename_below_merge_and_unknown_paths_never_look_like_deletions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let base = save(&r, "work", "seed", vec![put("x", 1), put("keep", 1)])?;
    for task in ["a", "b", "c"] {
        r.branch(task, &base.head)?;
    }
    save(&r, "a", "move-a", vec![mv("x", "y")])?;
    let a = save(&r, "a", "again", vec![mv("y", "z")])?;
    let b = save(&r, "b", "delete", vec![Delete("x".into())])?;
    let c = save(&r, "c", "write", vec![put("other", 2)])?;
    let merge = r.propose("a", &c.head)?;
    let proof = r.verify(
        &merge,
        &["z".into()],
        &["/bin/test".into(), "-s".into(), "z".into()],
    )?;
    let merged = r.adopt(&proof, "merge")?;
    assert!(r.propose("a", &b.head).is_err());
    assert_eq!(r.tip("a")?, merged);
    let p = Repo::init(tmp.path().join("partial"))?;
    for id in [&base.head, &b.head, &a.head, &r.commit(&a.head)?.parents[0]] {
        p.fetch_paths(&r, id, &["keep".into()])?;
    }
    let t = p.branch("target", &a.head)?;
    assert!(p.propose("target", &b.head).is_err());
    assert_eq!(p.tip("target")?, t);
    Ok(())
}
