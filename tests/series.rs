use anyhow::Result;
use rusqlite::Connection;
use tabula_rasa::{Change, Edit, File, Repo, Tip};
use tempfile::TempDir;

fn put(r: &Repo, task: &str, op: &str, files: &[(&str, u8)]) -> Result<Tip> {
    let changes = files
        .iter()
        .map(|&(p, v)| Change::Put(p.into(), File::plain(vec![v])))
        .collect();
    let plan = r.confirm(task, changes)?;
    r.record(&plan, &[], op, op, |p| {
        let &(_, value) = files.iter().find(|f| f.0 == p).unwrap();
        Ok(File::plain(vec![value]))
    })
}

fn setup() -> Result<(TempDir, Repo, Repo, Tip)> {
    std::fs::create_dir_all("target/p9")?;
    let tmp = tempfile::tempdir_in("target/p9")?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let a = Repo::init(tmp.path().join("a"))?;
    let base = put(&hub, "work", "base", &[("x", 1), ("y", 2), ("other", 3)])?;
    a.fetch_paths(&hub, &base.head, &["x".into(), "y".into()])?;
    a.branch("job", &base.head)?;
    assert!(a.index(&base.head).is_err());
    Ok((tmp, hub, a, base))
}

#[test]
fn diverged_backup_cannot_poison_prior_rewrite_origins() -> Result<()> {
    let (tmp, hub, _, base) = setup()?;
    let mut bundles = vec![];
    for name in ["first-copy", "second-copy"] {
        let path = tmp.path().join(name);
        hub.archive_local(&base.head, &path)?;
        // Simulate two independent restores of the same machine identity.
        Connection::open(&path)?.execute(
            "UPDATE identity SET actor='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
            [],
        )?;
        let source = Repo::open(path)?;
        let task = source.branch("job", &base.head)?;
        let head = source.rewrite(
            "job",
            &task,
            "same-key",
            Edit::Amend {
                message: name.into(),
                draft: None,
            },
        )?;
        let mut data = Vec::new();
        source.send(&head.head, &mut data)?;
        bundles.push(data);
    }
    let first = hub.receive(bundles[0].as_slice(), "first")?;
    let err = hub.receive(bundles[1].as_slice(), "second").unwrap_err();
    assert!(
        err.to_string().contains("ambiguous rewrite origin"),
        "{err:#}"
    );
    assert_eq!(hub.successors(&base.head)?.len(), 1);
    hub.audit_full(&first)?;
    hub.audit_full(&base.head)?;
    assert!(hub.submit("main", &first, "ok", &[])?.adopted.is_none());
    Ok(())
}

#[test]
fn superseded_verification_cannot_publish_even_after_reopen() -> Result<()> {
    let (tmp, hub, _, base) = setup()?;
    hub.submit("main", &base.head, "item", &[])?;
    let candidate = hub.batch("main", 1)?.candidate.unwrap();
    let check = |repo: &Repo, cmd: &str| repo.verify(&candidate, &["x".into()], &[cmd.into()]);
    let old = check(&hub, "/usr/bin/true")?;
    let prior = hub.tip("main")?;
    assert!(check(&hub, "/usr/bin/false").is_err());
    drop(hub);
    let hub = Repo::open(tmp.path().join("hub"))?;
    assert!(hub.adopt(&old, "publish").is_err());
    assert_eq!(hub.tip("main")?, prior);
    assert!(hub.status("main", "item")?.unwrap().adopted.is_none());
    let new = check(&hub, "/usr/bin/true")?;
    assert_ne!(old, new);
    assert!(hub.adopt(&old, "publish").is_err());
    let tip = hub.adopt(&new, "publish")?;
    assert!(check(&hub, "/usr/bin/false").is_err());
    assert_eq!(hub.adopt(&new, "publish")?, tip);
    Ok(())
}

#[test]
fn squashed_file_directory_transitions_replay_as_one_tree_change() -> Result<()> {
    for (initial, next) in [("x", "x/y"), ("x/y", "x")] {
        let tmp = tempfile::tempdir()?;
        let hub = Repo::init(tmp.path().join("hub"))?;
        let a = Repo::init(tmp.path().join("a"))?;
        let base = put(&hub, "work", "base", &[(initial, 1), ("private", 2)])?;
        a.fetch_paths(&hub, &base.head, &[initial.into()])?;
        a.branch("job", &base.head)?;
        let remove = a.confirm("job", vec![Change::Delete(initial.into())])?;
        a.record(&remove, &[], "remove", "remove", |_| unreachable!())?;
        let add = put(&a, "job", "replace", &[(next, 3)])?;
        let head = a.rewrite(
            "job",
            &add,
            "squash",
            Edit::Squash {
                message: "replace".into(),
            },
        )?;
        assert!(
            hub.sync_since(&a, &base.head, &head.head, "pull", None)?
                .complete
        );
        assert_eq!(hub.read(&head.head, next)?.data, [3]);
        assert_eq!(hub.read(&head.head, "private")?.data, [2]);
        assert_eq!(hub.read(&base.head, initial)?.data, [1]);
        hub.audit_full(&head.head)?;
    }
    Ok(())
}

#[test]
fn resume_binds_sender_and_request_to_the_original_series() -> Result<()> {
    let (tmp, hub, a, base) = setup()?;
    let first = put(&a, "job", "first", &[("x", 4)])?;
    let head = put(&a, "job", "second", &[("x", 5)])?;
    let part = hub.sync_since(&a, &base.head, &head.head, "pull", Some(1))?;
    assert!(!part.complete && !part.replay);
    assert_eq!(part.blob_bytes, 1);
    drop(hub);
    let hub = Repo::open(tmp.path().join("hub"))?;
    assert!(hub.submit("main", &head.head, "pull", &[]).is_err());
    assert!(hub.status("main", "pull")?.is_none());
    assert!(
        hub.sync_since(&a, &base.head, &first.head, "pull", None)
            .is_err()
    );

    let b = Repo::init(tmp.path().join("b"))?;
    b.fetch_paths(&hub, &base.head, &["y".into()])?;
    b.branch("job", &base.head)?;
    let peer = put(&b, "job", "first", &[("y", 6)])?;
    let other = hub.sync_since(&b, &base.head, &peer.head, "pull", None)?;
    assert!(other.complete && !other.replay);

    let done = hub.sync_since(&a, &base.head, &head.head, "pull", None)?;
    assert!(done.complete && !done.replay && done.manifest_bytes > 0);
    assert_eq!((done.commits, done.blob_bytes), (2, 1));
    assert!(
        hub.sync_since(&a, &first.head, &head.head, "pull", None)
            .is_err()
    );
    let replay = hub.sync_since(&a, &base.head, &head.head, "pull", None)?;
    assert!(replay.complete && replay.replay);
    assert_eq!(replay.blob_bytes, 0);
    for t in [&first, &head] {
        assert_eq!(hub.commit(&t.head)?, a.commit(&t.head)?);
        assert_eq!(hub.read(&t.head, "x")?, a.read(&t.head, "x")?);
    }
    hub.audit_full(&head.head)?;
    assert!(a.index(&head.head).is_err());
    assert_eq!(hub.tip("work")?, base);
    Ok(())
}

#[test]
fn receiving_is_not_submission_or_verified_adoption() -> Result<()> {
    let (_tmp, hub, a, base) = setup()?;
    let before = hub.tip("main")?;
    let head = put(&a, "job", "change", &[("x", 4)])?;
    let received = hub.sync_since(&a, &base.head, &head.head, "pull", None)?;
    assert!(received.complete);
    assert!(hub.status("main", "pull")?.is_none());
    assert_eq!(hub.tip("main")?, before);
    let receipt = hub.submit("main", &head.head, "pull", &[])?;
    assert!(receipt.adopted.is_none());
    let candidate = hub.batch("main", 1)?.candidate.unwrap();
    let inputs = ["x".into(), "other".into()];
    assert!(
        hub.verify(&candidate, &inputs, &["/usr/bin/false".into()])
            .is_err()
    );
    assert_eq!(hub.status("main", "pull")?, Some(receipt));
    let proof = hub.verify(&candidate, &inputs, &["/usr/bin/true".into()])?;
    assert_eq!(hub.tip("main")?, before);
    let published = hub.adopt(&proof, "publish")?;
    assert_eq!(published.head, head.head);
    assert_eq!(hub.tip("main")?, published);
    assert_eq!(
        hub.status("main", "pull")?.unwrap().adopted,
        Some(published)
    );
    Ok(())
}

#[test]
fn missing_change_or_damaged_base_requires_repair_before_retry() -> Result<()> {
    for (store, corrupt) in [("a", false), ("hub", false), ("hub", true)] {
        let (tmp, hub, a, base) = setup()?;
        let first = put(&a, "job", "first", &[("x", 4)])?;
        let head = put(&a, "job", "second", &[("x", 5)])?;
        // Neither the overwritten body nor the untouched sibling is in the final patch.
        let (repo, version, path) = if store == "a" {
            (&a, &first.head, "x")
        } else {
            (&hub, &base.head, "other")
        };
        let backup = Repo::init(tmp.path().join("backup"))?;
        backup.fetch_paths(repo, version, &[path.into()])?;
        let data = repo.read(version, path)?.data;
        let db = Connection::open(tmp.path().join(store))?;
        let damage = if corrupt {
            "UPDATE objects SET data=x'ff' WHERE kind='blob' AND data=?"
        } else {
            "DELETE FROM objects WHERE kind='blob' AND data=?"
        };
        let pull = || hub.sync_since(&a, &base.head, &head.head, "pull", None);
        assert_eq!(db.execute(damage, [&data])?, 1);
        assert!(pull().is_err());
        assert!(hub.submit("main", &head.head, "pull", &[]).is_err());
        assert!(hub.status("main", "pull")?.is_none());
        if corrupt {
            assert_eq!(
                db.execute("DELETE FROM objects WHERE kind='blob' AND data=x'ff'", [])?,
                1
            );
        }
        repo.fetch_body(&backup, version, path)?;
        let retry = pull()?;
        assert!(retry.complete && !retry.replay);
        hub.audit_full(&head.head)?;
        if store == "hub" {
            assert_eq!(db.execute(damage, [&data])?, 1);
            assert!(pull().is_err());
        }
    }
    Ok(())
}

#[test]
fn explicit_rename_and_delete_need_no_old_bodies() -> Result<()> {
    let (tmp, hub, a, base) = setup()?;
    let db = Connection::open(tmp.path().join("a"))?;
    assert_eq!(db.execute("DELETE FROM objects WHERE kind='blob'", [])?, 2);
    let plan = a.confirm(
        "job",
        vec![
            Change::Rename("x".into(), "z".into()),
            Change::Delete("y".into()),
        ],
    )?;
    let head = a.record(&plan, &[], "move", "move", |_| panic!("unexpected read"))?;
    let done = hub.sync_since(&a, &base.head, &head.head, "pull", None)?;
    assert!(done.complete);
    assert_eq!(done.blob_bytes, 0);
    assert_eq!(
        hub.commit(&head.head)?.renames,
        Some(vec![("x".into(), "z".into())])
    );
    let mut expected = hub.index(&base.head)?;
    let moved = expected.remove("x").unwrap();
    expected.remove("y");
    expected.insert("z".into(), moved);
    assert_eq!(hub.index(&head.head)?, expected);
    assert_eq!(hub.read(&head.head, "z")?, hub.read(&base.head, "x")?);
    assert!(a.read(&head.head, "z").is_err());
    Ok(())
}

#[test]
fn resumed_amend_and_split_restore_the_draft_and_both_outputs() -> Result<()> {
    let (tmp, hub, a, base) = setup()?;
    let old = put(&a, "job", "original", &[("x", 4)])?;
    a.branch("draft", &old.head)?;
    let draft = put(&a, "draft", "draft", &[("y", 5)])?;
    let edit = Edit::Amend {
        message: "pair".into(),
        draft: Some(draft.head.clone()),
    };
    let amended = a.rewrite("job", &old, "amend", edit.clone())?;
    let head = a.rewrite(
        "job",
        &amended,
        "split",
        Edit::Split {
            first: vec!["y".into()],
        },
    )?;
    let first = a.commit(&head.head)?.parents[0].clone();
    let part = hub.sync_since(&a, &base.head, &head.head, "pull", Some(1))?;
    assert!(!part.complete);
    assert!(hub.successors(&old.head)?.is_empty());
    assert!(hub.successors(&amended.head)?.is_empty());
    drop(hub);
    let hub = Repo::open(tmp.path().join("hub"))?;
    let done = hub.sync_since(&a, &base.head, &head.head, "pull", None)?;
    assert!(done.complete && !done.replay);
    assert_eq!(done.blob_bytes, 1);

    let fresh = Repo::init(tmp.path().join("fresh"))?;
    assert!(fresh.sync_from(&hub, &head.head, "restore", None)?.complete);
    fresh.audit_full(&head.head)?;
    for id in [&old.head, &draft.head, &amended.head, &first, &head.head] {
        assert_eq!(fresh.commit(id)?, a.commit(id)?);
    }
    let archive = tmp.path().join("archive");
    assert!(hub.archive_local(&head.head, &archive)? > 0);
    assert!(hub.archive_local(&head.head, &archive).is_err());
    let restored = Repo::open(&archive)?;
    assert_eq!(restored.tip("main")?.generation, 0);
    for id in [&old.head, &amended.head] {
        assert_eq!(
            serde_json::to_value(restored.successors(id)?)?,
            serde_json::to_value(fresh.successors(id)?)?
        );
    }
    restored.audit_full(&head.head)?;
    let amendments = fresh.successors(&old.head)?;
    let splits = fresh.successors(&amended.head)?;
    assert_eq!((amendments.len(), splits.len()), (1, 1));
    assert_eq!(amendments[0].edit, edit);
    assert_eq!(amendments[0].new, [amended.head]);
    assert_eq!(splits[0].new, [first.clone(), head.head]);
    assert_eq!(fresh.read(&first, "x")?.data, [1]);
    assert_eq!(fresh.read(&first, "y")?.data, [5]);
    assert!(a.index(&first).is_err());
    Ok(())
}

#[test]
fn reject_wrong_base_even_with_identical_tree_and_squash_across_base() -> Result<()> {
    let (_tmp, hub, a, base) = setup()?;
    let wrong = put(&hub, "work", "other-base", &[("x", 1)])?;
    a.fetch_paths(&hub, &wrong.head, &["x".into()])?;
    assert_eq!(
        a.commit(&wrong.head)?.snapshot,
        a.commit(&base.head)?.snapshot
    );
    let head = put(&a, "job", "change", &[("x", 4)])?;
    assert!(
        hub.sync_since(&a, &wrong.head, &head.head, "wrong", None)
            .is_err()
    );
    let crossed = a.rewrite(
        "job",
        &head,
        "cross",
        Edit::Squash {
            message: "both".into(),
        },
    )?;
    assert!(
        hub.sync_since(&a, &base.head, &crossed.head, "cross", None)
            .is_err()
    );
    assert!(hub.successors(&base.head)?.is_empty());
    assert_eq!(hub.tip("work")?, wrong);
    Ok(())
}
