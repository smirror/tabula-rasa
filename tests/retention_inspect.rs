use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn inspect_sparse_snapshot_without_moving_refs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let run = |db: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(tmp.path())
            .args(["--db", db])
            .args(args)
            .output()
    };
    let ok = |db: &str, args: &[&str]| -> Result<Vec<u8>> {
        let output = run(db, args)?;
        ensure!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    };
    let json =
        |db: &str, args: &[&str]| -> Result<Value> { Ok(serde_json::from_slice(&ok(db, args)?)?) };

    let (hub, dev) = ("hub.rocks", "dev.rocks");
    ok(hub, &["init"])?;
    let source = tmp.path().join("source");
    fs::create_dir_all(source.join("d/sub"))?;
    fs::create_dir_all(source.join("d-alt"))?;
    fs::write(source.join("d/a"), "first")?;
    fs::write(source.join("d/sub/x"), "second")?;
    fs::set_permissions(source.join("d/sub/x"), fs::Permissions::from_mode(0o755))?;
    fs::write(source.join("d-alt/x"), "outside")?;
    let base = json(hub, &["tip", "work"])?;
    ok(
        hub,
        &[
            "record-fast",
            "work",
            base["head"].as_str().context("base head")?,
            &base["generation"].to_string(),
            "source",
            "seed",
            "seed",
            "d/a",
            "d/sub/x",
            "d-alt/x",
        ],
    )?;
    let seed = json(hub, &["tip", "work"])?;
    let head = seed["head"].as_str().context("seed head")?;
    ok(dev, &["init", "--terminal"])?;
    ok(dev, &["fetch-paths", hub, head, "d/a"])?;
    ok(dev, &["branch", "revise", head])?;
    let before = json(dev, &["tip", "revise"])?;

    ok(
        dev,
        &[
            "workspace",
            "create",
            "ws",
            "revise",
            head,
            &before["generation"].to_string(),
            "d/a",
        ],
    )?;
    fs::write(tmp.path().join("ws/d/a"), "local")?;
    fs::write(tmp.path().join("ws/extra"), "not recorded")?;
    let binding = json(dev, &["retention", "workspace", "ws"])?;
    assert_eq!(binding["workspace"]["base"], before);
    assert_eq!(binding["workspace"]["paths"], json!(["d/a"]));
    assert_eq!(binding["receipts"], json!({}));
    assert_eq!(binding["pending"], Value::Null);
    assert!(
        !run(hub, &["retention", "workspace", "ws"])?
            .status
            .success()
    );
    assert_eq!(fs::read(tmp.path().join("ws/d/a"))?, b"local");
    assert_eq!(fs::read(tmp.path().join("ws/extra"))?, b"not recorded");
    let snapshot = ["retention", "inspect", head];
    let directory = ["retention", "inspect", head, "--directory", "d"];
    let file = ["retention", "inspect", head, "--file", "d/sub/x"];
    let sparse = json(dev, &file)?;
    assert_eq!(sparse["ready"], false);
    assert_eq!(sparse["scope"], json!({"file": "d/sub/x"}));
    assert_eq!(sparse["missing"][0]["kind"], "node");
    assert_eq!(sparse["missing"][0]["path"], "d/s");
    assert_eq!(json(dev, &directory)?["ready"], false);

    let incomplete = run(
        dev,
        &["retention", "restore", head, "out", "--directory", "d"],
    )?;
    assert!(!incomplete.status.success());
    assert!(!tmp.path().join("out").exists());
    let sink = "sink.rocks";
    ok(sink, &["init", "--terminal"])?;
    let before_failure = json(sink, &["gc"])?;
    assert!(
        !run(sink, &["retention", "fetch", dev, head, "--directory", "d"])?
            .status
            .success()
    );
    assert_eq!(json(sink, &["gc"])?, before_failure);
    assert_eq!(
        json(dev, &["retention", "fetch", hub, head, "--directory", "d"])?["ready"],
        true
    );
    assert_eq!(json(dev, &file)?["ready"], true);
    let dir = json(dev, &directory)?;
    assert_eq!(dir["scope"], json!({"directory": "d"}));
    assert_eq!(dir["ready"], true);
    assert_eq!(dir["missing"], json!([]));
    assert_eq!(
        dir["files"].as_object().context("directory files")?.len(),
        2
    );
    assert_eq!(dir["files"]["d/a"]["executable"], false);
    assert_eq!(dir["files"]["d/sub/x"]["executable"], true);
    assert_eq!(json(dev, &snapshot)?["ready"], false);

    ok(dev, &["fetch-paths", hub, head, "d-alt/x"])?;
    let full = json(dev, &snapshot)?;
    assert_eq!(full["head"], head);
    assert_eq!(full["scope"], "snapshot");
    assert_eq!(full["ready"], true);
    assert_eq!(full["missing"], json!([]));
    assert_eq!(full, json(hub, &snapshot)?);
    assert_eq!(dir, json(dev, &directory)?);
    assert_eq!(
        json(
            dev,
            &["retention", "restore", head, "out", "--directory", "d"]
        )?,
        dir
    );
    let restored = tmp.path().join("out/d/sub/x");
    assert_eq!(fs::read(&restored)?, b"second");
    assert_ne!(restored.metadata()?.permissions().mode() & 0o111, 0);
    assert!(!tmp.path().join("out/d-alt").exists());
    std::os::unix::fs::symlink(tmp.path().join("out"), tmp.path().join("alias"))?;
    for dest in [
        "out",
        "alias/escape",
        "hub.rocks/nested",
        "ws/nested",
        "missing/../out",
    ] {
        assert!(
            !run(dev, &["retention", "restore", head, dest])?
                .status
                .success()
        );
    }
    assert!(!tmp.path().join("out/escape").exists());
    assert_eq!(fs::read(&restored)?, b"second");

    for args in [
        vec!["retention", "inspect", head, "--file", "d/missing"],
        vec!["retention", "inspect", head, "--directory", "d/a"],
        vec!["retention", "inspect", head, "--file", "../a"],
        vec![
            "retention",
            "inspect",
            head,
            "--file",
            "d/a",
            "--directory",
            "d",
        ],
        vec!["retention", "inspect", "invalid"],
    ] {
        let output = run(dev, &args)?;
        ensure!(!output.status.success(), "unexpected success: {args:?}");
        ensure!(output.stdout.is_empty(), "stdout on failure: {args:?}");
    }
    assert_eq!(json(dev, &["tip", "revise"])?, before);
    assert_eq!(json(hub, &["tip", "work"])?, seed);
    // All CLI processes have exited. Make the source unavailable, then prove
    // that neither the source path nor a live source handle is needed.
    fs::rename(tmp.path().join(hub), tmp.path().join("disconnected"))?;
    let local = json(
        dev,
        &["retention", "restore", head, "offline", "--file", "d/sub/x"],
    )?;
    assert_eq!(local["ready"], true);
    assert_eq!(fs::read(tmp.path().join("offline/d/sub/x"))?, b"second");
    assert!(!tmp.path().join("offline/d/a").exists());
    assert!(!tmp.path().join(hub).exists());
    Ok(())
}
