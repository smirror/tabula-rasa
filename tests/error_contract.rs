use anyhow::Result;
use serde_json::json;
use std::process::Command;
use tabula_rasa::{Change, ErrorCode, File, Repo, RetryPolicy, classify_error};

#[test]
fn classification_survives_context_and_ignores_lookalike_messages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repo");
    let repo = Repo::init(&db)?;
    let err = repo.tip("absent").unwrap_err();
    assert_eq!(err.to_string(), "unknown ref: absent");
    assert_eq!(classify_error(&err.context("lookup")), ErrorCode::NotFound);
    let err = repo.commit(&"a".repeat(64)).unwrap_err();
    assert_eq!(classify_error(&err), ErrorCode::Missing);

    let head = repo.tip("main")?.head;
    repo.submit("main", &head, "entry", &[])?;
    let err = repo
        .submit("main", &head, "entry", &["dep".into()])
        .unwrap_err();
    assert_eq!(classify_error(&err), ErrorCode::Conflict);
    drop(repo);
    std::fs::write(db.join("TABULA"), b"Tabula Rasa 999\n")?;
    let err = Repo::open(&db).err().expect("unknown marker accepted");
    assert_eq!(classify_error(&err), ErrorCode::UnsupportedFormat);

    let code = classify_error(&anyhow::anyhow!("store busy"));
    assert_eq!(code, ErrorCode::Unknown);
    assert_eq!(code.retry(), RetryPolicy::Never);
    assert_eq!(ErrorCode::Busy.retry(), RetryPolicy::Backoff);
    Ok(())
}

#[test]
fn json_errors_are_opt_in_and_preserve_success_output() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repo");
    let repo = Repo::init(&db)?;
    let head = repo.tip("main")?.head;
    repo.submit("main", &head, "entry", &[])?;
    let candidate = repo.batch("main", 1)?.candidate.unwrap();
    drop(repo);
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
    };
    let plain = cli(&["tip", "main"])?;
    let machine = cli(&["--json-errors", "tip", "main"])?;
    assert!(plain.status.success() && machine.status.success());
    assert_eq!(plain.stdout, machine.stdout);
    assert!(machine.stderr.is_empty());
    let plain = cli(&["tip", "absent"])?;
    assert!(String::from_utf8(plain.stderr)?.contains("unknown ref: absent"));

    let failure = |args: &[&str], code: &str| -> Result<()> {
        let output = cli(&[&["--json-errors"][..], args].concat())?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stderr)?,
            json!({"code":code,"retry":"never"})
        );
        Ok(())
    };
    // A verifier is allowed to write diagnostics on either channel. Neither
    // should turn into a second machine-readable operation result.
    let ran = dir.path().join("checked");
    failure(
        &[
            "verify",
            &candidate,
            "--",
            "/bin/sh",
            "-c",
            r#"echo checker; echo diagnostic >&2; echo ran > "$1"; exit 1"#,
            "checker",
            ran.to_str().unwrap(),
        ],
        "unknown",
    )?;
    assert_eq!(std::fs::read_to_string(ran)?, "ran\n");
    failure(&["tip", "absent"], "not_found")?;
    failure(&["branch", "new", &"a".repeat(64)], "missing")?;
    failure(
        &["submit", "main", &head, "entry", "--after", "dep"],
        "conflict",
    )?;
    failure(
        &[
            "receive",
            dir.path().join("absent").to_str().unwrap(),
            "entry",
        ],
        "unknown",
    )?;
    // Invalid input is refused before any write, but has no code of its own.
    failure(
        &[
            "submit", "main", &head, "twice", "--after", "dep", "--after", "dep",
        ],
        "unknown",
    )?;
    let status = cli(&["status", "main", "twice"])?;
    assert_eq!(status.stdout.trim_ascii(), b"null");
    std::fs::write(db.join("TABULA"), b"Tabula Rasa 999\n")?;
    failure(&["tip", "main"], "unsupported_format")?;
    std::fs::remove_dir_all(&db)?;
    failure(&["tip", "main"], "not_found")?;
    assert!(!db.exists());
    // A legacy single-file store is recognized, never opened in place.
    std::fs::write(&db, b"SQLite format 3\0")?;
    failure(&["tip", "main"], "unsupported_format")
}

#[test]
fn adoption_conflicts_are_typed_and_leave_pending_work_usable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repo");
    let repo = Repo::init(&db)?;
    let base = repo.tip("main")?;
    let mut heads = vec![];
    for name in ["a", "b"] {
        repo.branch(name, &base.head)?;
        let file = File::plain(name.as_bytes().to_vec());
        let plan = repo.confirm(name, vec![Change::Put(name.into(), file.clone())])?;
        heads.push(
            repo.record(&plan, &[], name, name, |_| Ok(file.clone()))?
                .head,
        );
    }
    let prove = |paths: &[&str]| -> Result<String> {
        let candidate = repo.batch("main", 16)?.candidate.unwrap();
        let paths = paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        repo.verify(&candidate, &paths, &["/usr/bin/true".into()])
    };
    repo.submit("main", &heads[0], "a", &[])?;
    let first = prove(&["a"])?;
    repo.submit("main", &heads[1], "b", &["a".into()])?;
    let second = prove(&["a", "b"])?;
    let published = repo.adopt(&first, "publish")?;

    // The target moved, or the adoption request already names other evidence.
    let moved = repo.adopt(&second, "next").unwrap_err();
    assert_eq!(moved.to_string(), "stale tip: main");
    let reused = repo.adopt(&second, "publish").unwrap_err();
    for error in [moved, reused] {
        assert_eq!(classify_error(&error), ErrorCode::Conflict);
    }
    for request in ["next", "publish"] {
        let output = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .arg("--db")
            .arg(&db)
            .args(["--json-errors", "adopt", &second, request])
            .output()?;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stderr)?,
            json!({"code":"conflict","retry":"never"})
        );
    }
    assert_eq!(repo.tip("main")?, published);
    assert_eq!(repo.status("main", "b")?.unwrap().adopted, None);

    // Neither refusal consumed the request or the pending submission.
    assert_eq!(repo.adopt(&first, "publish")?, published);
    let next = repo.adopt(&prove(&["a", "b"])?, "next")?;
    assert_eq!(next.generation, published.generation + 1);
    assert_eq!(repo.status("main", "b")?.unwrap().adopted, Some(next));
    Ok(())
}
