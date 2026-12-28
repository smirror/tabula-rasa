use anyhow::Result;
use sha2::{Digest, Sha256};
use tabula_rasa::{Change, Edit, File, Repo, Tip};

fn birth(commit: &str, path: &str) -> String {
    // Independent encoding for the portable ASCII names in this model.
    let msg = format!("file-id-v1\0[\"{commit}\",\"{path}\"]");
    format!("{:x}", Sha256::digest(msg.as_bytes()))
}
fn put(p: &str, data: &str) -> Change<Vec<u8>> {
    Change::Put(p.into(), File::plain(data.as_bytes().to_vec()))
}
fn record(r: &Repo, task: &str, key: &str, edits: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    r.record_fast(task, &r.tip(task)?, edits.clone(), key, key, |p| {
        Ok(edits
            .iter()
            .find_map(|e| match e {
                Change::Put(path, f) if path == p => Some(f.clone()),
                _ => None,
            })
            .unwrap())
    })
}

#[test]
fn moves_copy_recreation_and_sparse_rewrite_witness_survive_gc_and_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let old = record(
        &hub,
        "work",
        "create",
        vec![put("a", "same"), put("other", "same")],
    )?;
    let original = birth(&old.head, "a");
    assert_eq!(hub.file_identity(&old.head, "a")?.file_id, original);
    assert_ne!(hub.file_identity(&old.head, "other")?.file_id, original);
    let copy = record(&hub, "work", "copy", vec![put("copy", "same")])?;
    assert_eq!(
        hub.file_identity(&copy.head, "copy")?.file_id,
        birth(&copy.head, "copy")
    );
    let moved = record(
        &hub,
        "work",
        "move1",
        vec![Change::Rename("a".into(), "b".into())],
    )?;
    let moved_again = record(
        &hub,
        "work",
        "move2",
        vec![Change::Rename("b".into(), "c".into())],
    )?;
    assert!(hub.file_identity(&moved.head, "a").is_err());
    let squashed = hub.rewrite(
        "work",
        &moved_again,
        "squash",
        Edit::Squash {
            message: "direct".into(),
        },
    )?;
    let expected = hub.file_identity(&squashed.head, "c")?;
    assert_eq!(expected.file_id, original);
    assert_eq!(
        expected
            .lineage
            .iter()
            .filter(|s| s.relation == "move")
            .count(),
        2
    );
    let sparse = Repo::init(tmp.path().join("sparse"))?;
    assert_eq!(sparse.fetch_identity(&hub, &squashed.head, "c")?, expected);
    assert!(sparse.successors(&moved_again.head)?.is_empty());
    assert_eq!(sparse.take_stats().blob_bytes_written, 0);
    assert!(sparse.read(&old.head, "a").is_err());
    assert!(sparse.index(&old.head).is_err());
    sparse.gc_apply(&sparse.gc_plan()?.token)?;
    assert_eq!(sparse.file_identity(&squashed.head, "c")?, expected);
    let removed = record(&hub, "work", "remove", vec![Change::Delete("c".into())])?;
    let new = record(&hub, "work", "new", vec![put("c", "same")])?;
    let new_id = birth(&new.head, "c");
    assert_ne!(new_id, original);
    assert!(hub.file_identity(&removed.head, "c").is_err());
    let second = hub.rewrite(
        "work",
        &new,
        "replace",
        Edit::Squash {
            message: "new incarnation".into(),
        },
    )?;
    assert_eq!(hub.file_identity(&second.head, "c")?.file_id, new_id);
    let mut bundle = vec![];
    hub.send(&second.head, &mut bundle)?;
    drop(hub);
    let restored = Repo::init(tmp.path().join("restored"))?;
    restored.receive(&bundle[..], "restore")?;
    restored.audit_full(&second.head)?;
    assert_eq!(restored.file_identity(&second.head, "c")?.file_id, new_id);
    assert_eq!(restored.file_identity(&squashed.head, "c")?, expected);
    Ok(())
}

#[test]
fn split_and_content_amend_map_to_the_actual_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("r"))?;
    let initial = record(&r, "work", "initial", vec![put("old", "1")])?;
    let both = record(&r, "work", "both", vec![put("new", "2"), put("old", "3")])?;
    let split = r.rewrite(
        "work",
        &both,
        "split",
        Edit::Split {
            first: vec!["new".into()],
        },
    )?;
    let first = &r.commit(&split.head)?.parents[0];
    for version in [first, &split.head] {
        assert_eq!(
            r.file_identity(version, "new")?.file_id,
            birth(&both.head, "new")
        );
        assert_eq!(
            r.file_identity(version, "old")?.file_id,
            birth(&initial.head, "old")
        );
    }
    r.branch("draft", &split.head)?;
    let draft = record(
        &r,
        "draft",
        "draft-edit",
        vec![
            Change::Rename("new".into(), "moved".into()),
            put("extra", "1"),
        ],
    )?;
    let amended = r.rewrite(
        "work",
        &split,
        "amend",
        Edit::Amend {
            message: "fix".into(),
            draft: Some(draft.head.clone()),
        },
    )?;
    assert_eq!(
        r.file_identity(&amended.head, "moved")?.file_id,
        birth(&both.head, "new")
    );
    assert_eq!(
        r.file_identity(&amended.head, "extra")?.file_id,
        birth(&draft.head, "extra")
    );
    Ok(())
}

#[test]
fn one_sided_move_over_old_name_and_recreation_survive_merge_and_transport() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("source"))?;
    let base = record(
        &r,
        "work",
        "seed",
        vec![
            put("a", "moved"),
            put("b", "retired"),
            put("c", "same"),
            put("d", "old"),
            put("unrelated", "0"),
        ],
    )?;
    r.branch("other", &base.head)?;
    let untouched = record(&r, "other", "orthogonal", vec![put("unrelated", "1")])?;
    record(
        &r,
        "work",
        "retire",
        ["b", "c", "d"].map(|p| Change::Delete(p.into())).to_vec(),
    )?;
    let changes = record(
        &r,
        "work",
        "replace",
        vec![
            Change::Rename("a".into(), "b".into()),
            put("c", "same"),
            put("d", "different"),
        ],
    )?;
    let amended = r.rewrite(
        "work",
        &changes,
        "reword",
        Edit::Amend {
            message: "updated".into(),
            draft: None,
        },
    )?;
    for (i, (target, source)) in [("work", &untouched.head), ("other", &amended.head)]
        .into_iter()
        .enumerate()
    {
        let merged = r.candidate(&r.propose(target, source)?)?.head;
        assert_eq!(r.commit(&merged)?.parents.len(), 2);
        let sparse = Repo::init(dir.path().join(format!("sparse-{i}")))?;
        let replica = Repo::init(dir.path().join(format!("replica-{i}")))?;
        assert!(replica.sync_from(&r, &merged, "pull", None)?.complete);
        replica.gc_apply(&replica.gc_plan()?.token)?;
        let mut bundle = vec![];
        replica.send(&merged, &mut bundle)?;
        let restored = Repo::init(dir.path().join(format!("restored-{i}")))?;
        restored.receive(&bundle[..], "restore")?;
        restored.audit_full(&merged)?;
        for (name, expected, body) in [
            ("b", birth(&base.head, "a"), "moved"),
            ("c", birth(&changes.head, "c"), "same"),
            ("d", birth(&changes.head, "d"), "different"),
        ] {
            assert_eq!(r.file_identity(&amended.head, name)?.file_id, expected);
            let trace = r.file_identity(&merged, name)?;
            assert_eq!(trace.file_id, expected, "identity lost on {target}:{name}");
            assert_ne!(trace.file_id, birth(&base.head, name));
            assert_eq!(sparse.fetch_identity(&r, &merged, name)?, trace);
            assert_eq!(sparse.file_identity(&merged, name)?, trace);
            assert_eq!(replica.file_identity(&merged, name)?, trace);
            assert_eq!(restored.file_identity(&merged, name)?, trace);
            assert_eq!(restored.read(&merged, name)?.data, body.as_bytes());
        }
        assert_eq!(sparse.take_stats().blob_bytes_written, 0);
    }
    Ok(())
}

#[test]
fn two_independent_recreations_do_not_inherit_the_retired_base_id() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("source"))?;
    let base = record(&r, "work", "seed", vec![put("c", "same")])?;
    r.branch("other", &base.head)?;
    for task in ["work", "other"] {
        record(
            &r,
            task,
            &format!("remove-{task}"),
            vec![Change::Delete("c".into())],
        )?;
        record(
            &r,
            task,
            &format!("replace-{task}"),
            vec![put("c", "same"), put(task, "1")],
        )?;
    }
    let merged = r
        .candidate(&r.propose("work", &r.tip("other")?.head)?)?
        .head;
    let trace = r.file_identity(&merged, "c")?;
    assert_eq!(trace.file_id, birth(&merged, "c"));
    let step = trace.lineage.last().unwrap();
    assert_eq!(step.relation, "join");
    assert_eq!(step.compared_to.as_ref().unwrap().id, base.head);
    let copy = Repo::init(dir.path().join("copy"))?;
    assert_eq!(copy.fetch_identity(&r, &merged, "c")?, trace);
    Ok(())
}

#[test]
fn merge_uses_both_parents_and_does_not_equate_independent_additions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("r"))?;
    let base = record(&r, "work", "seed", vec![put("x", "a\nb\nc\n")])?;
    r.branch("right", &base.head)?;
    let left = record(
        &r,
        "work",
        "left",
        vec![put("x", "A\nb\nc\n"), put("y", "same")],
    )?;
    let right = record(
        &r,
        "right",
        "right",
        vec![put("x", "a\nb\nC\n"), put("y", "same")],
    )?;
    let merged = r.candidate(&r.propose("work", &right.head)?)?.head;
    let same = r.file_identity(&merged, "x")?;
    assert_eq!(same.file_id, birth(&base.head, "x"));
    assert_eq!(same.lineage.len(), 4);
    let joined = r.file_identity(&merged, "y")?;
    assert_eq!(joined.file_id, birth(&merged, "y"));
    assert_eq!(joined.lineage[0].file_id, birth(&left.head, "y"));
    assert_eq!(joined.lineage[1].file_id, birth(&right.head, "y"));
    assert_eq!(joined.lineage[2].relation, "join");
    let copy = Repo::init(tmp.path().join("copy"))?;
    assert_eq!(copy.fetch_identity(&r, &merged, "y")?, joined);
    Ok(())
}
