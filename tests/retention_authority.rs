use anyhow::Result;
use tabula_rasa::{Answer, Change, Edit, File, Repo, Tip, retention::Root};

fn record(repo: &Repo, task: &str, request: &str, text: &str) -> Result<Tip> {
    let file = File::plain(text.as_bytes().to_vec());
    repo.record_fast(
        task,
        &repo.tip(task)?,
        vec![Change::Put("shared".into(), file.clone())],
        request,
        request,
        |_| Ok(file.clone()),
    )
}

#[test]
fn inspection_preserves_replay_of_an_undone_amendment() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("repo");
    let repo = Repo::init(&db)?;
    let original = record(&repo, "work", "original", "first\n")?;
    repo.branch("draft", &original.head)?;
    let draft = record(&repo, "draft", "revision", "second\n")?;
    let edit = Edit::Amend {
        draft: Some(draft.head),
        message: "revise".into(),
    };
    let amended = repo.rewrite("work", &original, "amend", edit.clone())?;
    let restored = repo.rewrite(
        "work",
        &amended,
        "undo",
        Edit::Undo {
            request: "amend".into(),
        },
    )?;
    assert_eq!(restored.head, original.head);
    assert_ne!(restored.generation, original.generation);
    let counts = repo.inspect_objects()?;
    assert_eq!(counts["rewrite"], 2);
    let evidence = repo.retention_evidence()?;
    assert!(
        evidence
            .roots
            .iter()
            .any(|r| matches!(r, Root::Task { name, tip } if name == "work" && tip == &restored))
    );
    for (key, expected) in [
        ("original", &original),
        ("amend", &amended),
        ("undo", &restored),
    ] {
        assert!(evidence.roots.iter().any(|r| matches!(r, Root::Replay { request, result, .. } if request == key && result == expected)));
    }
    let archive = tmp.path().join("undo.dump");
    let report = repo.backup(&archive)?;
    assert_eq!(report.rewrites, 2);
    drop(repo);
    let dest = tmp.path().join("recovered");
    assert_eq!(
        Repo::restore_backup(&archive, &report.digest, &dest)?,
        report
    );
    let repo = Repo::open(dest)?;
    assert_eq!(repo.rewrite("work", &original, "amend", edit)?, amended);
    assert_eq!(repo.tip("work")?, restored);
    assert_eq!(repo.read(&original.head, "shared")?.data, b"first\n");
    assert_eq!(repo.read(&amended.head, "shared")?.data, b"second\n");
    assert_eq!(repo.inspect_objects()?, counts);
    assert_eq!(
        serde_json::to_value(repo.retention_evidence()?)?,
        serde_json::to_value(evidence)?
    );
    Ok(())
}

#[test]
fn inspection_keeps_resolved_candidate_distinct_from_pending_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("repo");
    let repo = Repo::init(&db)?;
    let base = record(&repo, "work", "base", "old\n")?;
    repo.branch("topic", &base.head)?;
    let left = record(&repo, "work", "left", "left\n")?;
    let right = record(&repo, "topic", "right", "right\n")?;
    let receipt = repo.submit("work", &right.head, "offer", &[])?;
    let batch = repo.batch("work", 1)?;
    assert!(batch.candidate.is_none());
    let ticket = &batch.details["offer"];
    assert_eq!(repo.inspect_objects()?["conflict"], 1);
    let answer = Answer::from([("shared".into(), Some(File::plain(b"both\n".to_vec())))]);
    let candidate = repo.resolve(&ticket.id, &answer)?;
    let merged = repo.candidate(&candidate)?.head;
    let counts = repo.inspect_objects()?;
    assert_eq!(counts["decision"], 1);
    assert_eq!(counts["candidate"], 1);
    let evidence = repo.retention_evidence()?;
    assert!(evidence.roots.iter().any(|r| matches!(r, Root::Submission { target, request, source, pending: true, adopted: None } if target == "work" && request == "offer" && source == &right.head)));
    assert!(
        evidence
            .roots
            .iter()
            .any(|r| matches!(r, Root::Resolution { managed: false, .. }))
    );
    let archive = tmp.path().join("pending.dump");
    let report = repo.backup(&archive)?;
    assert_eq!(report.pending, 1);
    drop(repo);
    let dest = tmp.path().join("recovered");
    assert_eq!(
        Repo::restore_backup(&archive, &report.digest, &dest)?,
        report
    );
    let repo = Repo::open(dest)?;
    assert_eq!(repo.inspect_objects()?, counts);
    assert_eq!(
        serde_json::to_value(repo.retention_evidence()?)?,
        serde_json::to_value(evidence)?
    );
    assert_eq!(repo.batch("work", 1)?.candidate, Some(candidate));
    assert_eq!(repo.status("work", "offer")?, Some(receipt));
    assert_eq!(repo.tip("work")?, left);
    for (head, text) in [
        (&base.head, "old\n"),
        (&left.head, "left\n"),
        (&right.head, "right\n"),
        (&merged, "both\n"),
    ] {
        assert_eq!(repo.read(head, "shared")?.data, text.as_bytes());
    }
    Ok(())
}
