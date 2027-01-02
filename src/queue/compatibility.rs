use super::*;
use crate::{Change, File, Rule};

fn record_check(r: &Repo, value: &str) -> Result<Id> {
    let file = File::plain(value.as_bytes().to_vec());
    let edits = vec![Change::Put("check".into(), file.clone())];
    Ok(
        r.record_fast("work", &r.tip("work")?, edits, value, value, |_| {
            Ok(file.clone())
        })?
        .head,
    )
}

#[test]
fn reformatted_receipt_survives_reopen_replay_and_adoption() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    let other = r.tip("work")?.head;
    let source = record_check(&r, "one")?;
    let pending = r.submit("main", &source, "entry", &[])?;
    let key = ["main", "entry"];
    let (original, published, sequence) = r.db.required::<Receipt>("submissions", &key)?;
    let payload = format!(r#"{{ "after": [], "source": "{source}", "request": "entry" }}"#);
    assert_ne!(original, payload);
    let receipt = (payload, published, sequence);
    r.db.put("submissions", &key, &receipt)?;
    drop(r);

    let r = Repo::open(path)?;
    assert_eq!(r.submit("main", &source, "entry", &[])?, pending);
    assert!(r.submit("main", &other, "entry", &[]).is_err());
    assert!(r.submit("main", &source, "entry", &["dep".into()]).is_err());
    assert_eq!(r.db.required::<Receipt>("submissions", &key)?, receipt);
    let batch = r.batch("main", 2)?;
    assert_eq!(batch.included, ["entry"]);
    let checked = r.verify_rule(&batch.candidate.unwrap(), &Rule::nonempty("check"), None)?;
    let tip = r.adopt(&checked.proof, "publish")?;
    assert_eq!(r.tip("main")?, tip);
    let (stored, marker, seq) = r.db.required::<Receipt>("submissions", &key)?;
    assert_eq!(marker, Some(serde_json::to_string(&tip)?));
    assert_eq!(r.submit("main", &source, "entry", &[])?.adopted, Some(tip));
    assert_eq!((stored, seq), (receipt.0, sequence));
    assert_eq!(r.db.scan::<Receipt>("submissions", &["main"])?.len(), 1);
    assert!(r.pending("main")?.is_empty());
    Ok(())
}

#[test]
fn inverse_guard_keeps_pending_index_until_withdrawal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    r.enable_cancellation()?;
    let source = record_check(&r, "one")?;
    r.submit("main", &source, "entry", &[])?;
    let candidate = r.batch("main", 1)?.candidate.unwrap();
    let checked = r.verify_rule(&candidate, &Rule::nonempty("check"), None)?;
    r.adopt(&checked.proof, "publish")?;
    let undo = r.revert("main", "entry", "undo")?;
    let key = ["main", "undo"];
    let (payload, marker, seq) = r.db.required::<Receipt>("submissions", &key)?;
    assert_eq!(payload, serde_json::to_string(&undo.submission)?);
    let Some(Publication::Guarded { inverse }) = publication(marker.as_deref())? else {
        panic!("missing inverse guard");
    };
    assert_eq!(marker, Some(format!(r#"{{"inverse":"{inverse}"}}"#)));
    assert_eq!(r.db.required::<i64>("pending_submissions", &key)?, seq);
    assert_eq!(r.status("main", "undo")?, Some(undo));

    r.withdraw("main", "undo")?;
    assert_eq!(
        r.db.required::<Receipt>("submissions", &key)?,
        (payload, Some(r#"{"retired":"withdrawn"}"#.into()), seq)
    );
    assert!(!r.db.contains("pending_submissions", &key)?);
    Ok(())
}

#[test]
fn invalid_markers_cannot_be_overwritten_through_a_pending_index() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    r.enable_cancellation()?;
    let source = record_check(&r, "one")?;
    let entry = r.submit("main", &source, "entry", &[])?;
    let key = ["main", "entry"];
    let mut row = r.db.required::<Receipt>("submissions", &key)?;
    assert_eq!(row.1, None);
    for bad in [
        r#"{"retired":"withdrawn","inverse":"unknown"}"#,
        r#"{"retired":{"replaced":{"request":"entry"}}}"#,
        r#"{"inverse":"unbound"}"#,
        r#"{"head":"invalid","generation":-1}"#,
        r#"{"future":true}"#,
    ] {
        row.1 = Some(bad.into());
        r.db.put("submissions", &key, &row)?;
        assert!(r.status("main", "entry").is_err());
        assert!(r.pending_receipt("main", &entry.submission).is_err());
        assert!(r.withdraw("main", "entry").is_err());
        assert_eq!(r.db.required::<Receipt>("submissions", &key)?, row);
        assert_eq!(r.db.required::<i64>("pending_submissions", &key)?, row.2);
    }
    Ok(())
}

#[test]
fn malformed_receipts_never_replay_or_publish() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    let initial = r.tip("main")?;
    let source = record_check(&r, "one")?;
    r.submit("main", &source, "entry", &[])?;
    let candidate = r.batch("main", 1)?.candidate.unwrap();
    let checked = r.verify_rule(&candidate, &Rule::nonempty("check"), None)?;
    let key = ["main", "entry"];
    let (original, _, seq) = r.db.required::<Receipt>("submissions", &key)?;
    for bad in [
        original.replacen('{', r#"{"future":1,"#, 1),
        original.replacen('{', r#"{"request":"entry","#, 1),
        original.replace("entry", "renamed"),
        original.replace("[]", r#"["entry"]"#),
        original.replace("[]", r#"["x","x"]"#),
        original.replace("[]", r#"["z","a"]"#),
        format!(r#"["entry","{source}",[]]"#),
    ] {
        let row: Receipt = (bad, None, seq);
        r.db.put("submissions", &key, &row)?;
        let error = r.status("main", "entry").unwrap_err();
        assert_eq!(crate::classify_error(&error), crate::ErrorCode::InvalidData);
        assert!(r.submit("main", &source, "entry", &[]).is_err());
        assert!(r.batch("main", 1).is_err());
        assert!(r.adopt(&checked.proof, "publish").is_err());
        assert_eq!(r.db.required::<Receipt>("submissions", &key)?, row);
        assert_eq!(r.pending("main")?.len(), 1);
        assert_eq!(r.tip("main")?, initial);
    }
    Ok(())
}

#[test]
fn unknown_terminal_state_does_not_revive_work_or_release_dependents() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    let initial = r.tip("main")?;
    let source = record_check(&r, "one")?;
    r.submit("main", &source, "first", &[])?;
    let candidate = r.batch("main", 1)?.candidate.unwrap();
    let checked = r.verify_rule(&candidate, &Rule::nonempty("check"), None)?;
    r.submit("main", &source, "child", &["first".into()])?;
    let key = ["main", "first"];
    let mut row = r.db.required::<Receipt>("submissions", &key)?;
    row.1 = Some(r#"{"unknown_terminal":true}"#.into());
    let tx = r.write()?;
    tx.put("submissions", &key, &row)?;
    assert!(tx.delete("pending_submissions", &key)?);
    tx.commit()?;
    drop(r);

    let r = Repo::open(path)?;
    assert!(r.status("main", "first").is_err());
    assert!(r.submit("main", &source, "first", &[]).is_err());
    assert!(r.batch("main", 2).is_err());
    assert!(r.ready_batch("main", 2).is_err());
    assert!(r.adopt(&checked.proof, "publish").is_err());
    assert_eq!(r.tip("main")?, initial);
    assert_eq!(r.db.required::<Receipt>("submissions", &key)?, row);
    assert!(!r.db.contains("pending_submissions", &key)?);
    assert!(r.status("main", "child")?.unwrap().adopted.is_none());
    Ok(())
}

#[test]
fn changed_second_receipt_after_proof_rolls_back_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    let before = r.tip("main")?;
    let one = record_check(&r, "one")?;
    let two = record_check(&r, "two")?;
    let first = r.submit("main", &one, "first", &[])?;
    let mut second = r.submit("main", &two, "second", &["first".into()])?;
    let batch = r.batch("main", 2)?;
    assert_eq!(batch.included, ["first", "second"]);
    let checked = r.verify_rule(&batch.candidate.unwrap(), &Rule::nonempty("check"), None)?;

    second.submission.source = one;
    let key = ["main", "second"];
    let mut receipt = r.db.required::<Receipt>("submissions", &key)?;
    receipt.0 = serde_json::to_string(&second.submission)?;
    r.db.put("submissions", &key, &receipt)?;
    let rows = r.db.scan::<Receipt>("submissions", &["main"])?;
    let error = r.adopt(&checked.proof, "publish").unwrap_err();
    assert_eq!(crate::classify_error(&error), crate::ErrorCode::Conflict);
    assert_eq!(r.tip("main")?, before);
    assert_eq!(r.status("main", "first")?, Some(first));
    assert_eq!(r.status("main", "second")?, Some(second));
    assert_eq!(r.db.scan::<Receipt>("submissions", &["main"])?, rows);
    assert_eq!(r.pending("main")?.len(), 2);
    Ok(())
}

#[test]
fn embedded_submissions_must_be_named_records() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("repo"))?;
    let before = r.tip("main")?;
    let source = record_check(&r, "one")?;
    let pending = r.submit("main", &source, "entry", &[])?;
    let id = r.batch("main", 1)?.candidate.unwrap();
    let stored = r.get("candidate", &id)?;

    // The encoding of existing candidates still reads and keeps its ID.
    let current = r.candidate(&id)?;
    assert_eq!(
        current.submissions,
        std::slice::from_ref(&pending.submission)
    );
    assert_eq!(serde_json::to_vec(&current)?, stored);
    assert_eq!(r.put("candidate", &stored)?, id);

    let named = serde_json::to_string(&pending.submission)?;
    let text = String::from_utf8(stored)?;
    assert_eq!(text.matches(&named).count(), 1);
    let spaced = format!(r#"{{ "after": [], "source": "{source}", "request": "entry" }}"#);
    let same = r.put("candidate", text.replace(&named, &spaced).as_bytes())?;
    assert_eq!(r.candidate(&same)?.submissions, current.submissions);

    for bad in [
        format!(r#"["entry","{source}",[]]"#),
        format!(r#"{{"request":"entry","source":"{source}","after":[],"future":1}}"#),
        format!(r#"{{"request":"entry","request":"entry","source":"{source}","after":[]}}"#),
    ] {
        let id = r.put("candidate", text.replace(&named, &bad).as_bytes())?;
        for error in [
            r.candidate(&id).map(drop).unwrap_err(),
            r.verify_rule(&id, &Rule::nonempty("check"), None)
                .map(drop)
                .unwrap_err(),
        ] {
            assert_eq!(
                crate::classify_error(&error),
                crate::ErrorCode::InvalidData,
                "{bad}: {error:#}"
            );
        }
    }
    // Conflict tickets embed the same type.
    let array = format!(r#"["entry","{source}",[]]"#);
    assert_eq!(
        serde_json::from_str::<Submission>(&named)?,
        pending.submission
    );
    assert!(serde_json::from_str::<Submission>(&array).is_err());
    assert!(serde_json::from_str::<Vec<Submission>>(&format!("[{array}]")).is_err());
    assert_eq!(r.tip("main")?, before);
    assert_eq!(r.status("main", "entry")?, Some(pending));
    Ok(())
}
