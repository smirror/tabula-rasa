use anyhow::Result;
use tabula_rasa::{Change::Put, Edit, File, Repo, Tip};

fn save(r: &Repo, task: &str, key: &str, edits: &[(&str, u8)]) -> Result<Tip> {
    let ops = edits
        .iter()
        .map(|(p, v)| Put((*p).into(), File::plain(vec![*v])))
        .collect();
    let plan = r.confirm(task, ops)?;
    r.record(&plan, &[], key, key, |p| {
        Ok(File::plain(vec![
            edits.iter().find(|(k, _)| *k == p).unwrap().1,
        ]))
    })
}
fn send(repo: &Repo, head: &str) -> Result<Vec<u8>> {
    let mut out = vec![];
    repo.send(head, &mut out)?;
    Ok(out)
}
fn verify(repo: &Repo, id: &str) -> Result<String> {
    let c = repo.propose("main", id)?;
    repo.verify(
        &c,
        &["x".into()],
        &["/bin/test".into(), "-s".into(), "x".into()],
    )
}

#[test]
fn a08_split_squash_amend_undo_preserve_other_tasks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("r"))?;
    let initial = r.tip("work")?;
    let base = save(&r, "work", "one", &[("x", 1), ("y", 2)])?;
    r.branch("other", &base.head)?;
    let independent = save(&r, "other", "other", &[("z", 3)])?;
    let op = Edit::Split {
        first: vec!["x".into()],
    };
    let split = r.rewrite("work", &base, "split", op.clone())?;
    assert_eq!(r.rewrite("work", &base, "split", op)?, split);
    let order = r.successors(&base.head)?;
    assert_eq!(order.len(), 1);
    assert_eq!(order[0].new.len(), 2);
    let first = &order[0].new[0];
    assert_eq!(r.index(first)?.len(), 1);
    assert_eq!(r.read(first, "x")?.data, [1]);
    assert_eq!(r.index(&split.head)?, r.index(&base.head)?);
    let squash = r.rewrite(
        "work",
        &split,
        "squash",
        Edit::Squash {
            message: "joined".into(),
        },
    )?;
    assert_eq!(r.commit(&squash.head)?.parents, [initial.head]);
    assert_eq!(r.successors(first)?[0].old.len(), 2);
    r.branch("draft", &squash.head)?;
    let draft = save(&r, "draft", "content", &[("x", 7)])?;
    let amended = r.rewrite(
        "work",
        &squash,
        "amend",
        Edit::Amend {
            draft: Some(draft.head),
            message: "fix".into(),
        },
    )?;
    assert_eq!(r.read(&amended.head, "x")?.data, [7]);
    let undo = Edit::Undo {
        request: "amend".into(),
    };
    assert!(
        r.rewrite("other", &independent, "bad", undo.clone())
            .is_err()
    );
    let restored = r.rewrite("work", &amended, "undo", undo.clone())?;
    assert_eq!(restored.head, squash.head);
    assert_ne!(restored.generation, squash.generation);
    assert!(r.rewrite("work", &squash, "stale", undo).is_err());
    assert_eq!(r.tip("other")?, independent);
    assert_eq!(r.read(&base.head, "x")?.data, [1]);
    Ok(())
}

#[test]
fn a08_two_offline_amends_are_distinct_operations() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    let base = save(&a, "work", "base", &[("x", 1)])?;
    b.receive(&send(&a, &base.head)?[..], "origin")?;
    let bt = b.branch("local", &base.head)?;
    let amend = |v: &str| Edit::Amend {
        message: v.into(),
        draft: None,
    };
    let a1 = a.rewrite("work", &base, "fix", amend("left"))?;
    let b1 = b.rewrite("local", &bt, "fix", amend("right"))?;
    let from_b = send(&b, &b1.head)?;
    let from_a = send(&a, &a1.head)?;
    a.receive(&from_b[..], "same")?;
    b.receive(&from_a[..], "same")?;
    for r in [&a, &b] {
        let alternatives = r.successors(&base.head)?;
        assert_eq!(alternatives.len(), 2);
        assert!(
            alternatives
                .iter()
                .all(|e| e.old.len() == 1 && e.new.len() == 1)
        );
        assert_eq!(r.commit(&b1.head)?.message, "right");
        assert_eq!(r.commit(&a1.head)?.message, "left");
    }
    assert_eq!(a.tip("work")?, a1);
    assert_eq!(b.tip("local")?, b1);
    Ok(())
}

fn reverse_frames(data: &[u8]) -> Vec<u8> {
    let n = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
    let header: serde_json::Value = serde_json::from_slice(&data[12..12 + n]).unwrap();
    let mut out = data[..12 + n].to_vec();
    let mut frames = vec![];
    let mut rest = &data[12 + n..];
    while !rest.is_empty() {
        let id = std::str::from_utf8(&rest[..64]).unwrap();
        let size = header["objects"][id][1].as_u64().unwrap() as usize;
        frames.push(&rest[..64 + size]);
        rest = &rest[64 + size..];
    }
    for frame in frames.into_iter().rev() {
        out.extend_from_slice(frame);
    }
    out
}

#[test]
fn a10_disconnect_reorder_retry_and_conditional_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("b");
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(&db)?;
    let base = save(&a, "work", "base", &[("x", 1), ("y", 2)])?;
    let empty = b.tip("main")?;
    b.receive(&send(&a, &base.head)?[..], "base")?;
    b.branch("local", &base.head)?;
    let left = save(&a, "work", "edit", &[("x", 3)])?;
    let right = save(&b, "local", "edit", &[("y", 4)])?;
    let bundle = send(&a, &left.head)?;
    assert!(b.receive(&bundle[..bundle.len() - 1], "new").is_err());
    assert_eq!(b.tip("main")?, empty);
    drop(b);
    let b = Repo::open(&db)?;
    let mut corrupt = bundle.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(b.receive(&corrupt[..], "new").is_err());
    assert_eq!(b.receive(&reverse_frames(&bundle)[..], "new")?, left.head);
    assert_eq!(b.receive(&bundle[..], "new")?, left.head);
    assert!(b.receive(&send(&a, &base.head)?[..], "new").is_err());
    assert_eq!(b.tip("local")?, right);
    assert_eq!(b.tip("main")?, empty);
    let obsolete = verify(&b, &left.head)?;
    b.adopt(&verify(&b, &right.head)?, "right")?;
    assert!(b.adopt(&obsolete, "stale").is_err());
    let t = b.adopt(&verify(&b, &left.head)?, "adopt")?;
    assert_eq!(b.read(&t.head, "x")?.data, [3]);
    assert_eq!(b.read(&t.head, "y")?.data, [4]);
    a.receive(&send(&b, &t.head)?[..], "back")?;
    assert_eq!(a.index(&t.head)?, b.index(&t.head)?);
    assert_eq!(a.tip("work")?, left);
    Ok(())
}

#[test]
fn a10_missing_history_and_missing_blobs_stop_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    let one = save(&a, "work", "one", &[("x", 1), ("y", 2)])?;
    let two = save(&a, "work", "two", &[("x", 3)])?;
    b.fetch_index(&a, &two.head)?;
    assert!(b.propose("main", &two.head).is_err());
    b.fetch_index(&a, &one.head)?;
    b.fetch_body(&a, &two.head, "x")?;
    let proof = verify(&b, &two.head)?;
    assert!(b.adopt(&proof, "pub").is_err());
    assert_eq!(b.tip("main")?.generation, 0);
    b.receive(&send(&a, &two.head)?[..], "complete")?;
    assert_eq!(b.adopt(&proof, "pub")?.head, two.head);
    Ok(())
}
