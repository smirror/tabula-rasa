use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tabula_rasa::{Change, File, Repo};

fn seed(root: &Path) -> Result<(String, String)> {
    let repo = Repo::init(root.join("hub"))?;
    let base = repo.tip("work")?;
    let files = BTreeMap::from([
        ("docs/a.md", File::plain(b"hello".to_vec())),
        (
            "docs/deps.list",
            File::plain(b"# common\n  # more\n\nrun\n".to_vec()),
        ),
        (
            "docs/run",
            File {
                data: b"run".to_vec(),
                executable: true,
            },
        ),
        ("other", File::plain(vec![1])),
    ]);
    let edits = files
        .iter()
        .map(|(p, f)| Change::Put((*p).into(), f.clone()))
        .collect();
    let plan = repo.confirm("work", edits)?;
    let tip = repo.record(&plan, &[], "seed", "seed", |p| Ok(files[p].clone()))?;
    Ok((base.head, tip.head))
}

fn cli(root: &Path, db: &str, args: &[&str], error: Option<&str>) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .current_dir(root)
        .env("TMPDIR", root)
        .args(["--db", db])
        .args(args)
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.success(),
        error.is_none(),
        "{args:?}: {stderr}"
    );
    if let Some(msg) = error {
        assert!(stderr.contains(msg), "{stderr}");
        assert!(output.stdout.is_empty());
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn explicit_diff_distinguishes_directories_absence_and_sparse_gaps() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (base, head) = seed(root)?;
    let diff = |a: &str, b: &str, p: &str, e| cli(root, "hub", &["diff", a, b, p], e);
    diff(&base, &head, "docs", Some("specify individual files"))?;
    diff(&head, &base, "docs", Some("directory:"))?;
    diff(&base, &head, "typo", Some("absent in both versions: typo"))?;
    assert_eq!(diff(&head, &head, "other", None)?, json!({}));
    let added = diff(&base, &head, "other", None)?;
    let deleted = diff(&head, &base, "other", None)?;
    assert!(added["other"]["after"].is_object());
    assert_eq!(added["other"]["after"], deleted["other"]["before"]);
    let local = Repo::init(root.join("local"))?;
    let hub = Repo::open(root.join("hub"))?;
    local.fetch_paths(&hub, &head, &["other".into()])?;
    drop(local);
    cli(
        root,
        "local",
        &["diff", &head, &head, "docs/a.md"],
        Some("need index"),
    )?;
    Ok(())
}

#[test]
fn discovery_skips_comment_lines_and_expansion_sets_exact_file_modes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (_, head) = seed(root)?;
    Repo::init(root.join("local"))?;
    let found = cli(
        root,
        "local",
        &["discover", "hub", &head, "docs", "docs/a.md"],
        None,
    )?;
    assert_eq!(
        found["paths"],
        json!(["docs/a.md", "docs/deps.list", "docs/run"])
    );
    cli(
        root,
        "hub",
        &["view", "work", "view", "docs/a.md", "docs/run"],
        None,
    )?;
    fs::create_dir_all(root.join("out/docs"))?;
    for (path, mode) in [("docs/a.md", 0o600), ("docs/run", 0o700)] {
        // Keep the restrictive umask confined to a child, not the test runner.
        let status = Command::new("sh")
            .current_dir(root)
            .env("TMPDIR", root)
            .args([
                "-c",
                "umask 0200; exec \"$@\"",
                "sh",
                env!("CARGO_BIN_EXE_tabula-rasa"),
                "--db",
                "local",
                "restore",
                &head,
                "out",
                path,
            ])
            .status()?;
        assert!(status.success());
        for dir in ["view", "out"] {
            assert_eq!(
                fs::metadata(root.join(dir).join(path))?
                    .permissions()
                    .mode()
                    & 0o777,
                mode
            );
        }
    }
    Ok(())
}
