//! Decisions belong to an inbox comparison. Neither a decision nor a failed
//! validation is evidence that the resulting candidate may be published.
use anyhow::Result;
use serde_json::Value;
use std::{fs, path::Path, process::Command};
use tabula_rasa::{Answer, Batch, Change, ConflictKind, Edit, File, Id, Repo, Tip};

fn file(s: &str) -> File<Vec<u8>> {
    File::plain(s.as_bytes().to_vec())
}
fn put(p: &str, s: &str) -> Change<Vec<u8>> {
    Change::Put(p.into(), file(s))
}
fn save(r: &Repo, task: &str, key: &str, changes: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    let plan = r.confirm(task, changes.clone())?;
    r.record(&plan, &[], key, key, |p| {
        Ok(changes
            .iter()
            .find_map(|op| match op {
                Change::Put(path, f) if path == p => Some(f.clone()),
                _ => None,
            })
            .unwrap())
    })
}
fn verify(r: &Repo, c: &str) -> Result<Id> {
    let paths = r
        .index(&r.candidate(c)?.head)?
        .into_keys()
        .collect::<Vec<_>>();
    r.verify(c, &paths, &["/usr/bin/true".into()])
}
fn publish(r: &Repo, head: &str, key: &str) -> Result<Tip> {
    let candidate = r.propose("main", head)?;
    r.adopt(&verify(r, &candidate)?, key)
}
fn cli(root: &Path, args: &[&str], success: bool) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .current_dir(root)
        .env("TMPDIR", root.canonicalize()?)
        .args(["--db", "hub"])
        .args(args)
        .output()?;
    assert_eq!(
        output.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if success {
        Ok(serde_json::from_slice(&output.stdout)?)
    } else {
        assert!(output.stdout.is_empty());
        Ok(Value::Null)
    }
}

#[test]
fn sparse_series_disjoint_lines_preserve_modes_history_and_original_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let executable = |s: &str| {
        Change::Put(
            "x".into(),
            File {
                executable: true,
                ..file(s)
            },
        )
    };
    let base = save(
        &hub,
        "work",
        "seed",
        vec![executable("a\nb\nc\n"), put("private", "unrelated")],
    )?;
    let peer = Repo::init(tmp.path().join("peer"))?;
    peer.fetch_paths(&hub, &base.head, &["x".into()])?;
    peer.branch("task", &base.head)?;
    let draft = save(&peer, "task", "draft", vec![executable("draft\nb\nc\n")])?;
    let a = save(&peer, "task", "done", vec![executable("A\nb\nc\n")])?;
    let b = save(&hub, "work", "other", vec![executable("a\nb\nC\n")])?;
    publish(&hub, &b.head, "first")?;
    assert!(
        hub.sync_since(&peer, &base.head, &a.head, "pull", None)?
            .complete
    );
    assert!(peer.index(&base.head).is_err());
    let receipt = hub.submit("main", &a.head, "a", &[])?;
    let batch = hub.batch("main", 1)?;
    assert!(batch.details.is_empty() && batch.reused.is_empty());
    assert_eq!(batch.included, ["a"]);
    let id = batch.candidate.unwrap();
    assert_eq!(hub.batch("main", 1)?.candidate.as_ref(), Some(&id));
    assert_eq!(
        hub.propose("main", &a.head)?,
        hub.propose_full("main", &a.head)?
    );
    let candidate = hub.candidate(&id)?;
    assert_eq!(candidate.submissions, [receipt.submission]);
    assert_eq!(candidate.base, base.head);
    let tip = hub.adopt(&verify(&hub, &id)?, "finish")?;
    assert_eq!(
        hub.submit("main", &a.head, "a", &[])?.adopted,
        Some(tip.clone())
    );
    assert!(hub.batch("main", 1)?.candidate.is_none());
    assert_eq!(
        hub.commit(&tip.head)?.parents,
        [b.head.clone(), a.head.clone()]
    );
    let fresh = Repo::init(tmp.path().join("fresh"))?;
    fresh.sync_from(&hub, &tip.head, "copy", None)?;
    fresh.audit_full(&tip.head)?;
    assert_eq!(
        fresh.commit(&a.head)?.parents,
        std::slice::from_ref(&draft.head)
    );
    assert_eq!(
        fresh.commit(&draft.head)?.parents,
        std::slice::from_ref(&base.head)
    );
    for (t, text) in [
        (&base, "a\nb\nc\n"),
        (&draft, "draft\nb\nc\n"),
        (&a, "A\nb\nc\n"),
        (&b, "a\nb\nC\n"),
        (&tip, "A\nb\nC\n"),
    ] {
        let f = fresh.read(&t.head, "x")?;
        assert!(f.executable);
        assert_eq!(f.data, text.as_bytes());
        assert_eq!(fresh.read(&t.head, "private")?, file("unrelated"));
    }
    Ok(())
}

#[test]
fn stale_ticket_and_proof_but_only_identical_conflict_inputs_reuse_a_decision() -> Result<()> {
    for related in [false, true] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("hub");
        let r = Repo::init(&path)?;
        let base = save(
            &r,
            "work",
            "seed",
            vec![put("x", "old\n"), put("hidden", "unchanged")],
        )?;
        r.branch("a", &base.head)?;
        let a = save(
            &r,
            "a",
            "edit-a",
            vec![put("x", "a\n"), put("extra", "a only")],
        )?;
        let b = save(&r, "work", "edit-b", vec![put("x", "b\n")])?;
        let before = publish(&r, &b.head, "publish-b")?;
        let receipt = r.submit("main", &a.head, "entry", &[])?;
        let batch = r.batch("main", 1)?;
        assert!(batch.candidate.is_none());
        let c = &batch.details["entry"];
        assert_eq!(c.paths.len(), 1);
        let x = &c.paths["x"];
        assert_eq!(x.kind, ConflictKind::Content);
        assert_eq!(x.base, Some(file("old\n")));
        assert_eq!(x.left, Some(file("b\n")));
        assert_eq!(x.right, Some(file("a\n")));
        assert_eq!(r.batch("main", 1)?.details["entry"].id, c.id);
        let answer = Answer::from([("x".into(), Some(file("both\n")))]);
        let mut outside = answer.clone();
        outside.insert("hidden".into(), None);
        assert!(r.resolve(&c.id, &outside).is_err());
        let id = r.resolve(&c.id, &answer)?;
        assert_eq!(r.resolve(&c.id, &answer)?, id);
        assert!(
            r.resolve(&c.id, &Answer::from([("x".into(), None)]))
                .is_err()
        );
        assert_eq!(r.batch("main", 1)?.candidate.as_ref(), Some(&id));
        assert_eq!(r.status("main", "entry")?, Some(receipt.clone()));
        assert_eq!(r.tip("main")?, before);
        let stale = verify(&r, &id)?;
        drop(r);
        let other = Repo::open(&path)?;
        let edit = if related {
            Change::Put(
                "x".into(),
                File {
                    executable: true,
                    ..file("b\n")
                },
            )
        } else {
            put("new", "preserve")
        };
        let step = save(&other, "work", "edit-next", vec![edit])?;
        let current = publish(&other, &step.head, "win")?;
        let r = Repo::open(&path)?;
        assert!(r.resolve(&c.id, &answer).is_err());
        assert!(r.adopt(&stale, "lose").is_err());
        assert_eq!(r.tip("main")?, current);
        assert_eq!(r.status("main", "entry")?, Some(receipt));
        let batch = r.batch("main", 1)?;
        let fresh = if related {
            assert!(batch.reused.is_empty() && batch.candidate.is_none());
            let next = &batch.details["entry"];
            assert_ne!(next.id, c.id);
            assert!(next.paths["x"].left.as_ref().unwrap().executable);
            r.resolve(&next.id, &answer)?
        } else {
            assert_eq!(batch.reused, ["entry"]);
            batch.candidate.unwrap()
        };
        assert_ne!(id, fresh);
        let proof = verify(&r, &fresh)?;
        assert_ne!(proof, stale);
        let tip = r.adopt(&proof, "done")?;
        assert_eq!(r.adopt(&proof, "done")?, tip);
        assert_eq!(r.commit(&tip.head)?.parents, [step.head, a.head]);
        assert_eq!(r.read(&tip.head, "x")?, file("both\n"));
        assert_eq!(r.read(&tip.head, "extra")?, file("a only"));
        if !related {
            assert_eq!(r.read(&tip.head, "new")?, file("preserve"));
        }
        assert_eq!(r.status("main", "entry")?.unwrap().adopted, Some(tip));
    }
    Ok(())
}

#[test]
fn cli_rename_delete_requires_both_endpoints_and_does_not_block_unrelated() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let r = Repo::init(root.join("hub"))?;
    let base = save(
        &r,
        "work",
        "seed",
        vec![put("x", "original"), put("other", "private")],
    )?;
    for name in ["remove", "separate", "child"] {
        r.branch(name, &base.head)?;
    }
    let moved = save(
        &r,
        "work",
        "move",
        vec![Change::Rename("x".into(), "y".into())],
    )?;
    publish(&r, &moved.head, "first")?;
    let deleted = save(&r, "remove", "drop", vec![Change::Delete("x".into())])?;
    let other = save(&r, "separate", "extra", vec![put("z", "free")])?;
    let child = save(&r, "child", "later", vec![put("late", "wait")])?;
    let receipt = r.submit("main", &deleted.head, "drop", &[])?;
    r.submit("main", &child.head, "child", &["drop".into()])?;
    r.submit("main", &other.head, "other", &[])?;
    let batch: Batch = serde_json::from_value(cli(root, &["batch", "main"], true)?)?;
    assert_eq!(batch.included, ["other"]);
    assert_eq!(batch.waiting["child"], ["drop"]);
    let c = &batch.details["drop"];
    assert_eq!(c.paths.len(), 2);
    assert_eq!(c.paths["x"].kind, ConflictKind::Rename);
    assert_eq!(c.paths["x"].base, Some(file("original")));
    assert_eq!(c.paths["y"].left, Some(file("original")));
    assert!(
        c.paths["x"].left.is_none() && c.paths["x"].right.is_none() && c.paths["y"].right.is_none()
    );
    assert!(c.left_moves.contains(&("x".into(), "y".into())));
    let free = batch.candidate.unwrap();
    r.adopt(&verify(&r, &free)?, "unblocked")?;
    assert_eq!(r.status("main", "drop")?, Some(receipt));
    fs::create_dir(root.join("edit"))?;
    fs::write(root.join("edit/y"), "keep moved")?;
    cli(
        root,
        &["resolve", &c.id, "edit", "y", "--delete", "x"],
        false,
    )?;
    let batch: Batch = serde_json::from_value(cli(root, &["batch", "main"], true)?)?;
    let id = &batch.details["drop"].id;
    cli(root, &["resolve", id, "edit", "y"], false)?;
    cli(root, &["resolve", id, "edit", "y", "--delete", "y"], false)?;
    let args = ["resolve", id, "edit", "y", "--delete", "x"];
    let candidate = cli(root, &args, true)?;
    assert_eq!(cli(root, &args, true)?, candidate);
    let proof = cli(
        root,
        &[
            "verify",
            candidate.as_str().unwrap(),
            "y",
            "z",
            "--absent",
            "x",
            "--",
            "/bin/sh",
            "-ec",
            "test \"$(cat y)\" = 'keep moved' && test ! -e x && test -s z",
        ],
        true,
    )?;
    cli(root, &["adopt", proof.as_str().unwrap(), "finish"], true)?;
    let tip = r.tip("main")?;
    assert_eq!(
        r.status("main", "drop")?.unwrap().adopted,
        Some(tip.clone())
    );
    assert_eq!(r.batch("main", 1)?.included, ["child"]);
    assert_eq!(r.read(&tip.head, "y")?, file("keep moved"));
    assert_eq!(r.read(&moved.head, "y")?, file("original"));
    assert!(!r.index(&deleted.head)?.contains_key("x"));
    r.audit_full(&tip.head)
}

#[test]
fn cli_combined_failure_corrects_only_checked_inputs_before_adopting_both() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let r = Repo::init(root.join("hub"))?;
    let base = save(
        &r,
        "work",
        "seed",
        vec![
            put("limit", "9"),
            put("usage", "2"),
            put("private", "untouched"),
        ],
    )?;
    let before = publish(&r, &base.head, "seed-main")?;
    let check = |id: &str, ok| {
        cli(
            root,
            &[
                "verify",
                id,
                "usage",
                "limit",
                "--",
                "/bin/sh",
                "-ec",
                r#"test "$(cat usage)" -le "$(cat limit)""#,
            ],
            ok,
        )
    };
    for (path, s) in [("limit", "4"), ("usage", "7")] {
        r.branch(path, &base.head)?;
        let t = save(&r, path, path, vec![put(path, s)])?;
        check(&r.propose("main", &t.head)?, true)?;
        r.submit("main", &t.head, path, &[])?;
    }
    let id = r.batch("main", 2)?.candidate.unwrap();
    let failed = r.candidate(&id)?;
    fs::create_dir(root.join("edit"))?;
    fs::write(root.join("edit/usage"), "3")?;
    let args = ["correct", &id, "edit", "usage"];
    cli(root, &args, false)?;
    check(&id, false)?;
    cli(
        root,
        &["correct", &id, "edit", "--delete", "private"],
        false,
    )?;
    let corrected = cli(root, &args, true)?;
    assert_eq!(cli(root, &args, true)?, corrected);
    let next = r.candidate(corrected.as_str().unwrap())?;
    assert_eq!(next.submissions, failed.submissions);
    assert_eq!(
        r.commit(&next.head)?.parents,
        std::slice::from_ref(&failed.head)
    );
    assert_eq!(r.read(&failed.head, "usage")?, file("7"));
    assert_eq!(r.tip("main")?, before);
    for item in &failed.submissions {
        assert!(r.status("main", &item.request)?.unwrap().adopted.is_none());
    }
    let proof = check(corrected.as_str().unwrap(), true)?;
    cli(root, &["adopt", proof.as_str().unwrap(), "publish"], true)?;
    cli(root, &args, false)?;
    let tip = r.tip("main")?;
    assert_eq!(tip.head, next.head);
    assert_eq!(r.read(&tip.head, "usage")?, file("3"));
    assert_eq!(r.read(&tip.head, "limit")?, file("4"));
    assert_eq!(r.read(&tip.head, "private")?, file("untouched"));
    for item in &failed.submissions {
        assert_eq!(
            r.status("main", &item.request)?.unwrap().adopted,
            Some(tip.clone())
        );
    }
    r.audit_full(&tip.head)
}

#[test]
fn parallel_amend_uses_logical_base_and_keeps_both_successors() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("hub"))?;
    let base = save(&r, "work", "seed", vec![put("x", "old")])?;
    let amend = |name: &str| -> Result<Tip> {
        let t = r.branch(name, &base.head)?;
        let draft = format!("draft-{name}");
        r.branch(&draft, &base.head)?;
        let content = save(&r, &draft, &draft, vec![put("x", name)])?;
        r.rewrite(
            name,
            &t,
            name,
            Edit::Amend {
                message: name.into(),
                draft: Some(content.head),
            },
        )
    };
    let a = amend("a")?;
    let b = amend("b")?;
    r.submit("main", &a.head, "first", &[])?;
    r.submit("main", &b.head, "second", &["first".into()])?;
    let batch = r.batch("main", 2)?;
    assert_eq!(batch.included, ["first"]);
    let conflict = &batch.details["second"];
    assert_eq!(conflict.base, base.head);
    assert_eq!(conflict.paths["x"].kind, ConflictKind::ParallelAmend);
    let id = r.resolve(
        &conflict.id,
        &Answer::from([("x".into(), Some(file("a+b")))]),
    )?;
    let tip = r.adopt(&verify(&r, &id)?, "publish")?;
    assert_eq!(
        r.commit(&tip.head)?.parents,
        [a.head.clone(), b.head.clone()]
    );
    assert!(r.batch("main", 2)?.candidate.is_none());
    let fresh = Repo::init(tmp.path().join("fresh"))?;
    fresh.sync_from(&r, &tip.head, "copy", None)?;
    assert_eq!(fresh.successors(&base.head)?.len(), 2);
    for (t, s) in [(&base, "old"), (&a, "a"), (&b, "b"), (&tip, "a+b")] {
        assert_eq!(fresh.read(&t.head, "x")?, file(s));
    }
    fresh.audit_full(&tip.head)
}

#[test]
fn namespace_collision_involving_a_move_keeps_its_source_in_scope() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("hub"))?;
    let old = save(&r, "work", "seed", vec![put("x", "original")])?;
    r.branch("remote", &old.head)?;
    let local = save(&r, "work", "local", vec![put("dir/y", "added")])?;
    publish(&r, &local.head, "first")?;
    let moved = save(
        &r,
        "remote",
        "move",
        vec![Change::Rename("x".into(), "dir".into())],
    )?;
    r.submit("main", &moved.head, "entry", &[])?;
    let batch = r.batch("main", 1)?;
    let c = &batch.details["entry"];
    assert_eq!(c.paths["dir/y"].kind, ConflictKind::Namespace);
    assert!(c.paths.contains_key("x"), "never apply only one endpoint");
    let mut answer = Answer::from([
        ("dir".into(), Some(file("move"))),
        ("dir/y".into(), Some(file("child"))),
        ("x".into(), None),
    ]);
    assert!(r.resolve(&c.id, &answer).is_err());
    answer.insert("dir/y".into(), None);
    let id = r.resolve(&c.id, &answer)?;
    let t = r.adopt(&verify(&r, &id)?, "done")?;
    assert_eq!(r.index(&t.head)?.len(), 1);
    assert_eq!(r.read(&t.head, "dir")?, file("move"));
    Ok(())
}

#[test]
fn do_not_infer_line_alignment_or_merge_ambiguous_bytes_and_modes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("hub"))?;
    let mut base = vec![];
    let mut left = vec![];
    let mut right = vec![];
    for (path, original, a, b) in [
        ("insert", "a\nb\n", "a\nnew\nb\n", "a\nB\n"),
        ("binary", "a\0\nb\n", "A\0\nb\n", "a\0\nB\n"),
        ("move", "a\nb\nc\n", "b\na\nc\n", "a\nb\nC\n"),
        ("newline", "a\nb\n", "a\nb", "A\nb\n"),
        ("mode", "a\nb\n", "A\nb\n", "a\nB\n"),
    ] {
        base.push(put(path, original));
        left.push(Change::Put(
            path.into(),
            File {
                executable: path == "mode",
                ..file(a)
            },
        ));
        right.push(put(path, b));
    }
    let old = save(&r, "work", "seed", base)?;
    r.branch("peer", &old.head)?;
    let a = save(&r, "work", "left", left)?;
    let b = save(&r, "peer", "right", right)?;
    publish(&r, &a.head, "first")?;
    r.submit("main", &b.head, "entry", &[])?;
    let batch = r.batch("main", 1)?;
    assert!(batch.candidate.is_none());
    assert_eq!(batch.details["entry"].paths.len(), 5);
    Ok(())
}
