use anyhow::Result;
use serde_json::json;
use std::process::Command;
use tabula_rasa::{ErrorCode, Repo, RetryPolicy, classify_error};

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
    std::fs::write(db.join("TABULA"), b"Tabula Rasa 999\n")?;
    failure(&["tip", "main"], "unsupported_format")
}
