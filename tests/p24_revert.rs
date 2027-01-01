use anyhow::Result;
use tabula_rasa::{Change, Edit, ErrorCode, File, Repo, Tip, classify_error};

fn record(repo: &Repo, name: &str, path: &str, data: &[u8]) -> Result<Tip> {
    record_on(repo, "work", name, path, data)
}

fn record_on(repo: &Repo, branch: &str, name: &str, path: &str, data: &[u8]) -> Result<Tip> {
    let file = File {
        data: data.to_vec(),
        executable: path != "b",
    };
    repo.record_fast(
        branch,
        &repo.tip(branch)?,
        vec![Change::Put(path.into(), file.clone())],
        name,
        name,
        |_| Ok(file.clone()),
    )
}

fn adopt(repo: &Repo, candidate: &str, name: &str) -> Result<Tip> {
    let paths = repo
        .index(&repo.candidate(candidate)?.head)?
        .into_keys()
        .collect::<Vec<_>>();
    let proof = repo.verify(candidate, &paths, &["/usr/bin/true".into()])?;
    repo.adopt(&proof, &format!("publish-{name}"))
}

fn publish(repo: &Repo, expected: &[&str]) -> Result<Tip> {
    let batch = repo.ready_batch("main", 4)?;
    assert_eq!(batch.included, expected);
    adopt(repo, &batch.candidate.unwrap(), &expected.join("-"))
}

fn edit(repo: &Repo, name: &str, data: &[u8]) -> Result<Tip> {
    let tip = record(repo, name, "shared", data)?;
    repo.submit("main", &tip.head, name, &[])?;
    publish(repo, &[name])
}

fn seeded(path: &std::path::Path) -> Result<(Repo, Tip, Tip)> {
    let repo = Repo::init(path)?;
    repo.enable_cancellation()?;
    let base = edit(&repo, "seed", b"one\ntwo\n")?;
    let target = edit(&repo, "target", b"aaa\ntwo\n")?;
    Ok((repo, base, target))
}

#[test]
fn revert_either_batch_member_preserves_the_other() -> Result<()> {
    for (target, survivor) in [("a", "b"), ("b", "a")] {
        let tmp = tempfile::tempdir()?;
        let hub = Repo::init(tmp.path().join("hub"))?;
        hub.enable_cancellation()?;
        let mut sources = Vec::new();
        for name in ["a", "b"] {
            let author = Repo::init(tmp.path().join(name))?;
            let tip = record(&author, name, name, name.as_bytes())?;
            assert!(hub.sync_from(&author, &tip.head, name, None)?.complete);
            hub.submit("main", &tip.head, name, &[])?;
            sources.push(tip.head);
        }
        let both = publish(&hub, &["a", "b"])?;
        assert_eq!(hub.commit(&both.head)?.parents, sources);
        let queued = hub.revert("main", target, "undo")?;
        assert!(queued.adopted.is_none() && queued.retired.is_none());
        assert_eq!(
            hub.commit(&queued.submission.source)?.parents,
            std::slice::from_ref(&both.head)
        );
        assert_eq!(hub.tip("main")?, both);
        let result = publish(&hub, &["undo"])?;
        assert_eq!(result.generation, both.generation + 1);
        assert_eq!(hub.index(&result.head)?.len(), 1);
        assert_eq!(
            hub.read(&result.head, survivor)?,
            hub.read(&both.head, survivor)?
        );
        assert_eq!(hub.read(&both.head, target)?.data, target.as_bytes());
        for name in ["a", "b"] {
            assert_eq!(
                hub.status("main", name)?.unwrap().adopted.as_ref(),
                Some(&both)
            );
        }
    }
    Ok(())
}

#[test]
fn revert_middle_of_three_independent_line_edits() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("hub"))?;
    repo.enable_cancellation()?;
    let seed = edit(&repo, "seed", b"one\ntwo\nthree\n")?;
    for (name, data) in [
        ("a", "A\ntwo\nthree\n"),
        ("b", "one\nB\nthree\n"),
        ("c", "one\ntwo\nC\n"),
    ] {
        repo.branch(name, &seed.head)?;
        let tip = record_on(&repo, name, name, "shared", data.as_bytes())?;
        repo.submit("main", &tip.head, name, &[])?;
    }
    let combined = publish(&repo, &["a", "b", "c"])?;
    assert_eq!(repo.read(&combined.head, "shared")?.data, b"A\nB\nC\n");
    repo.revert("main", "b", "undo")?;
    let result = publish(&repo, &["undo"])?;
    assert_eq!(repo.read(&result.head, "shared")?.data, b"A\ntwo\nC\n");
    Ok(())
}

#[test]
fn revert_preserves_later_lines_and_replays_only_the_same_intent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("hub");
    let (repo, _, target) = seeded(&path)?;
    let later = edit(&repo, "later", b"aaa\nbbb\n")?;
    let queued = repo.revert("main", "target", "undo")?;
    assert_eq!(
        repo.commit(&queued.submission.source)?.parents,
        std::slice::from_ref(&later.head)
    );
    drop(repo);
    let repo = Repo::open(path)?;
    assert_eq!(repo.revert("main", "target", "undo")?, queued);
    assert!(repo.revert("main", "later", "undo").is_err());
    assert_eq!(repo.tip("main")?, later);
    let result = publish(&repo, &["undo"])?;
    assert_eq!(
        repo.read(&result.head, "shared")?,
        File {
            data: b"one\nbbb\n".to_vec(),
            executable: true
        }
    );
    assert_eq!(repo.revert("main", "target", "undo")?.adopted, Some(result));
    assert_eq!(
        repo.status("main", "target")?.unwrap().adopted,
        Some(target)
    );
    assert_eq!(repo.read(&later.head, "shared")?.data, b"aaa\nbbb\n");
    Ok(())
}

#[test]
fn revert_overlap_reports_path_and_three_versions_without_queueing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, base, target) = seeded(&tmp.path().join("hub"))?;
    let later = edit(&repo, "later", b"another\ntwo\n")?;
    let err = repo.revert("main", "target", "undo").unwrap_err();
    assert_eq!(classify_error(&err), ErrorCode::Conflict);
    let message = err.to_string();
    for part in ["shared", &base.head, &target.head, &later.head] {
        assert!(message.contains(part), "{message}");
    }
    assert_eq!(repo.tip("main")?, later);
    assert!(repo.status("main", "undo")?.is_none());
    assert!(repo.ready_batch("main", 4)?.candidate.is_none());
    Ok(())
}

#[test]
fn retry_does_not_recompose_a_guarded_inverse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, _, _) = seeded(&tmp.path().join("hub"))?;
    repo.revert("main", "target", "undo")?;
    let candidate = repo.batch("main", 1)?.candidate.unwrap();
    let proof = repo.verify(&candidate, &["shared".into()], &["/usr/bin/true".into()])?;
    let tip = record(&repo, "other", "other", b"disjoint")?;
    let other = repo.propose("main", &tip.head)?;
    let verified = repo.verify(&other, &["other".into()], &["/usr/bin/true".into()])?;
    let current = repo.adopt(&verified, "publish-other")?;
    assert!(repo.retry_batch(&proof)?.is_none());
    let (fallback, hit) = repo.retry_or_batch(&proof)?;
    assert!(!hit && fallback.candidate.is_none());
    assert!(repo.adopt(&proof, "retry").is_err());
    assert_eq!(repo.tip("main")?, current);
    Ok(())
}

#[test]
fn stale_inverse_stays_blocked_after_same_line_edit_and_reset() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, _, target) = seeded(&tmp.path().join("hub"))?;
    let undo = repo.revert("main", "target", "undo")?;
    // Bypass the queue so the inverse remains pending across both publications.
    for (name, data) in [("change", b"zzz\ntwo\n"), ("reset", b"aaa\ntwo\n")] {
        let tip = record(&repo, name, "shared", data)?;
        adopt(&repo, &repo.propose("main", &tip.head)?, name)?;
    }
    let current = repo.tip("main")?;
    assert_ne!(current.head, target.head);
    assert_eq!(
        repo.read(&current.head, "shared")?,
        repo.read(&target.head, "shared")?
    );
    let batch = repo.ready_batch("main", 4)?;
    assert!(batch.included.is_empty() && batch.candidate.is_none());
    let mut alias = undo.submission.clone();
    alias.request = "alias".into();
    assert!(repo.replace("main", "undo", &alias).is_err());
    assert_eq!(repo.status("main", "undo")?, Some(undo));
    assert!(repo.withdraw("main", "undo")?.retired.is_some());
    assert!(repo.submit("main", &alias.source, "alias", &[]).is_err());
    assert!(repo.propose("main", &alias.source).is_err());
    assert!(repo.status("main", "alias")?.is_none());

    let stale = repo.branch("rewrite", &alias.source)?;
    let amended = repo.rewrite(
        "rewrite",
        &stale,
        "amend",
        Edit::Amend {
            message: "new message".into(),
            draft: None,
        },
    )?;
    repo.branch("child", &alias.source)?;
    let child = record_on(&repo, "child", "extend", "extra", b"extra")?;
    for (name, tip) in [("amended", amended), ("child", child)] {
        assert_ne!(tip.head, alias.source);
        assert!(repo.submit("main", &tip.head, name, &[]).is_err());
        assert!(repo.propose("main", &tip.head).is_err());
        assert!(repo.status("main", name)?.is_none());
    }
    assert_eq!(repo.tip("main")?, current);
    Ok(())
}

#[test]
fn identical_reverts_are_independent_across_targets() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("hub"))?;
    repo.enable_cancellation()?;
    let base = repo.tip("main")?;
    repo.branch("second", &base.head)?;
    let source = record(&repo, "original", "file", b"original")?;
    repo.branch("third", &source.head)?;
    let targets = ["main", "second"];
    for target in targets {
        repo.submit(target, &source.head, "original", &[])?;
        let batch = repo.batch(target, 1)?;
        assert_eq!(batch.included, ["original"]);
        adopt(&repo, &batch.candidate.unwrap(), target)?;
    }
    for target in targets {
        repo.revert(target, "original", "undo")?;
    }
    for target in targets {
        let batch = repo.batch(target, 1)?;
        assert_eq!(batch.included, ["undo"]);
        let result = adopt(&repo, &batch.candidate.unwrap(), &format!("undo-{target}"))?;
        assert_eq!(repo.index(&result.head)?, repo.index(&base.head)?);
        let replay = repo.revert(target, "original", "undo")?;
        assert_eq!(replay.adopted, Some(result));
        repo.propose("third", &replay.submission.source)?;
    }
    Ok(())
}

#[test]
fn revert_single_item_after_disjoint_batch_retry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("hub"))?;
    repo.enable_cancellation()?;
    repo.branch("advance", &repo.tip("main")?.head)?;
    let source = record(&repo, "item", "item", b"queued")?;
    repo.submit("main", &source.head, "item", &[])?;
    let candidate = repo.batch("main", 1)?.candidate.unwrap();
    let proof = repo.verify(&candidate, &["item".into()], &["/usr/bin/true".into()])?;
    let other = record_on(&repo, "advance", "other", "other", b"keep")?;
    let current = adopt(&repo, &repo.propose("main", &other.head)?, "other")?;
    assert!(repo.adopt(&proof, "stale").is_err());
    let retry = repo.retry_batch(&proof)?.expect("disjoint retry hit");
    assert_eq!(retry.included, ["item"]);
    let both = adopt(&repo, &retry.candidate.unwrap(), "retry")?;
    assert_eq!(repo.read(&both.head, "item")?.data, b"queued");
    repo.revert("main", "item", "undo")?;
    let result = publish(&repo, &["undo"])?;
    assert_eq!(repo.index(&result.head)?, repo.index(&current.head)?);
    Ok(())
}
