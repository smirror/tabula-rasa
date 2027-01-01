use super::*;
use crate::{Change, File, Rule, queue::Receipt};

fn source(r: &Repo) -> Result<String> {
    let file = File::plain(b"ok".to_vec());
    let edits = vec![Change::Put("check".into(), file.clone())];
    Ok(
        r.record_fast("work", &r.tip("work")?, edits, "test", "test", |_| {
            Ok(file.clone())
        })?
        .head,
    )
}

#[test]
fn replacement_replays_exact_payload_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    let head = source(&r)?;
    let old = r.submit("main", &head, "old", &[])?;
    let key = ["main", "old"];
    let (_, marker, seq) = r.db.required::<Receipt>("submissions", &key)?;
    let raw = serde_json::to_string_pretty(&old.submission)?;
    r.db.put("submissions", &key, &(&raw, marker, seq))?;
    assert!(r.withdraw("main", "old").is_err());
    r.enable_cancellation()?;
    let mut next = Submission {
        request: "new".into(),
        source: head.clone(),
        after: vec!["z".into(), "a".into()],
    };
    let retired = r.replace("main", "old", &next)?;
    assert_eq!(
        retired.retired,
        Some(Retirement::Replaced {
            request: "new".into()
        })
    );
    assert_eq!(
        r.db.required::<Receipt>("submissions", &key)?,
        (
            raw,
            Some(r#"{"retired":{"replaced":{"request":"new"}}}"#.into()),
            seq
        )
    );
    assert_eq!(r.db.get::<i64>("pending_submissions", &key)?, None);
    drop(r);

    let r = Repo::open(path)?;
    assert_eq!(
        r.withdraw("main", "new")?.retired,
        Some(Retirement::Withdrawn)
    );
    assert!(r.db.remove_object(&head)?);
    next.after.reverse();
    assert_eq!(r.replace("main", "old", &next)?, retired);
    next.after.clear();
    assert!(r.replace("main", "old", &next).is_err());
    assert!(r.withdraw("main", "old").is_err());
    assert_eq!(r.submit("main", &head, "old", &[])?, retired);
    Ok(())
}

#[test]
fn retirement_invalidates_proof_and_never_satisfies_dependencies() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    r.enable_cancellation()?;
    let head = source(&r)?;
    let tip = r.tip("main")?;
    r.submit("main", &head, "old", &[])?;
    let candidate = r.batch("main", 1)?.candidate.unwrap();
    let checked = r.verify_rule(&candidate, &Rule::nonempty("check"), None)?;
    r.submit("main", &head, "child", &["old".into()])?;
    let next = Submission::new(&head, "new", &[])?;
    r.replace("main", "old", &next)?;
    assert!(r.adopt(&checked.proof, "stale").is_err());
    assert_eq!(r.tip("main")?, tip);
    let batch = r.batch("main", 2)?;
    assert_eq!(batch.included, ["new"]);
    assert_eq!(batch.waiting["child"], ["old"]);
    let checked = r.verify_rule(&batch.candidate.unwrap(), &Rule::nonempty("check"), None)?;
    r.adopt(&checked.proof, "publish")?;
    assert!(r.withdraw("main", "new").is_err());
    assert_eq!(r.batch("main", 2)?.waiting["child"], ["old"]);
    Ok(())
}

#[test]
fn used_keys_missing_sources_and_cycles_leave_old_pending() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    r.enable_cancellation()?;
    let head = r.tip("work")?.head;
    let old = r.submit("main", &head, "old", &[])?;
    let used = r.submit("main", &head, "used", &[])?.submission;
    r.submit("main", &head, "child", &["new".into()])?;
    for next in [&old.submission, &used] {
        assert!(r.replace("main", "old", next).is_err());
    }
    r.withdraw("main", "used")?;
    assert!(r.replace("main", "old", &used).is_err());
    let missing = Submission::new(&"0".repeat(head.len()), "new", &[])?;
    assert!(r.replace("main", "old", &missing).is_err());
    let cycle = Submission::new(&head, "new", &["child".into()])?;
    assert!(r.replace("main", "old", &cycle).is_err());
    assert_eq!(r.status("main", "new")?, None);
    assert_eq!(r.status("main", "old")?, Some(old));
    let withdrawn = r.withdraw("main", "old")?;
    assert_eq!(r.withdraw("main", "old")?, withdrawn);
    Ok(())
}

#[test]
fn retirement_between_admission_and_publication_rolls_back_the_whole_batch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    let second = Repo::open(&path)?;
    r.enable_cancellation()?;
    let head = source(&r)?;
    let tip = r.tip("main")?;
    let other = r.submit("main", &head, "independent", &[])?;
    r.submit("main", &head, "retire", &[])?;
    let rule = Rule::nonempty("check");
    let candidate = r.batch("main", 2)?.candidate.unwrap();
    let proof = r.verify_rule(&candidate, &rule, None)?.proof;
    let err = r
        .adopt_impl(&proof, "publish", None, false, || {
            second.withdraw("main", "retire").unwrap();
        })
        .unwrap_err();
    assert_eq!(crate::classify_error(&err), ErrorCode::Conflict);
    assert_eq!(r.status("main", "independent")?, Some(other));
    assert_eq!(r.tip("main")?, tip);
    assert!(r.adopt(&proof, "publish").is_err());
    let batch = r.ready_batch("main", 2)?;
    assert_eq!(batch.included, ["independent"]);
    let checked = r.verify_rule(&batch.candidate.unwrap(), &rule, None)?;
    let published = r.adopt(&checked.proof, "publish")?;
    assert_eq!(published.generation, tip.generation + 1);
    assert!(second.withdraw("main", "independent").is_err());
    assert_eq!(r.tip("main")?, published);
    Ok(())
}

#[test]
fn replacement_while_check_is_running_cannot_publish_the_old_proof() -> Result<()> {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    r.enable_cancellation()?;
    let head = source(&r)?;
    let tip = r.tip("main")?;
    r.submit("main", &head, "old", &[])?;
    let candidate = r.batch("main", 1)?.candidate.unwrap();
    let gate = dir.path().to_string_lossy().into_owned();
    let worker = thread::spawn(move || {
        Repo::open(&path)?.verify(&candidate, &["check".into()], &[
        "/bin/sh".into(), "-ec".into(),
        r#"touch "$1/started"; for i in $(seq 1 200); do test ! -f "$1/go" || exit 0; sleep 0.05; done; exit 1"#.into(),
        "check".into(), gate,
    ])
    });
    let start = Instant::now();
    while !dir.path().join("started").exists()
        && !worker.is_finished()
        && start.elapsed() < Duration::from_secs(10)
    {
        thread::sleep(Duration::from_millis(10));
    }
    let running = dir.path().join("started").exists() && !worker.is_finished();
    let replaced = r.replace("main", "old", &Submission::new(&head, "next", &[])?);
    fs::write(dir.path().join("go"), b"go")?;
    let proof = worker.join().unwrap()?;
    assert!(running);
    replaced?;
    assert!(r.adopt(&proof, "publish").is_err());
    assert_eq!(r.tip("main")?, tip);
    assert_eq!(r.batch("main", 2)?.included, ["next"]);
    Ok(())
}

#[test]
fn pinned_ownership_is_positive_and_bound_before_enablement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    let head = r.tip("work")?.head;
    let actor = Authority::Pinned("peer");
    let item = Submission::new(&head, "peer/owned", &[])?;
    let tx = r.write()?;
    r.insert_submission(&tx, "main", &item, actor)?;
    tx.commit()?;
    r.submit("main", &head, "peer/local", &[])?;
    r.enable_cancellation()?;
    assert!(r.retire(actor, "main", "peer/local", None).is_err());
    assert!(
        r.retire(Authority::Pinned("pee"), "main", &item.request, None)
            .is_err()
    );
    let wrong = Submission::new(&head, "peer2/new", &[])?;
    assert!(
        r.retire(actor, "main", &item.request, Some(&wrong))
            .is_err()
    );
    let next = Submission::new(&head, "peer/new", &[])?;
    r.retire(actor, "main", &item.request, Some(&next))?;
    r.retire(actor, "main", &next.request, None)?;
    Ok(())
}
