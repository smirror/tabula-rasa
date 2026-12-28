//! No library shortcuts: each step opens its own process and DB connection.
use anyhow::Result;
use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn scoped_work_to_restored_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let run = |db: &str, args: &[&str], ok: bool| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(root)
            .args(["--db", db])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{db} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if out.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&out.stdout).unwrap()
        }
    };
    let hub = |args: &[&str]| run("hub", args, true);
    let dev = |args: &[&str]| run("dev", args, true);
    let save = |name: &str, v: Value| fs::write(root.join(name), serde_json::to_vec(&v).unwrap());
    let initial = hub(&["init"]);
    dev(&["init"]);
    fs::create_dir_all(root.join("start/docs"))?;
    for (p, data) in [
        ("docs/a.md", "![pic](pic)"),
        ("docs/b.md", "old"),
        ("docs/pic", "binary"),
        ("other", "unrelated"),
    ] {
        fs::write(root.join("start").join(p), data)?;
    }
    save(
        "plan",
        hub(&[
            "check",
            "work",
            "start",
            "docs/a.md",
            "docs/b.md",
            "docs/pic",
            "other",
        ]),
    )?;
    let base = hub(&["record", "plan", "start", "seed", "initial"]);
    let id = base["head"].as_str().unwrap();
    let set = dev(&["discover", "hub", id, "docs", "docs/a.md", "docs/b.md"]);
    assert_eq!(set["paths"].as_array().unwrap().len(), 3);
    dev(&["branch", "task", id]);
    dev(&[
        "view",
        "task",
        "local",
        "docs/a.md",
        "docs/b.md",
        "docs/pic",
    ]);
    assert!(!root.join("local/other").exists());
    fs::write(root.join("local/docs/a.md"), "new ![pic](pic)")?;
    fs::write(root.join("local/docs/b.md"), "changed")?;
    save(
        "edit",
        dev(&[
            "check",
            "task",
            "local",
            "--at",
            "0",
            "docs/a.md",
            "docs/b.md",
        ]),
    )?;
    let updated = dev(&["record", "edit", "local", "pair", "two-docs"]);
    let head = updated["head"].as_str().unwrap();
    run("hub", &["sync", "dev", head, "pull"], false); // source still missing the other subtree
    assert!(
        dev(&["sync", "hub", id, "fill"])["complete"]
            .as_bool()
            .unwrap()
    );
    let paused = run(
        "hub",
        &["sync", "dev", head, "pull", "--max-objects", "1"],
        false,
    );
    assert_eq!(paused["complete"], false);
    assert_eq!(paused["transferred"], 1);
    run("hub", &["submit", "main", head, "entry"], false);
    assert_eq!(hub(&["sync", "dev", head, "pull"])["complete"], true);
    assert_eq!(hub(&["sync", "dev", head, "pull"])["payload_bytes"], 0);
    assert!(hub(&["status", "main", "entry"]).is_null());
    let received = hub(&["submit", "main", head, "entry"]);
    assert!(received["adopted"].is_null());
    assert_eq!(hub(&["status", "main", "entry"]), received);
    let batch = hub(&["batch", "main"]);
    let candidate = batch["candidate"].as_str().unwrap();
    run(
        "hub",
        &["verify", candidate, "docs/a.md", "--", "/usr/bin/false"],
        false,
    );
    assert_eq!(hub(&["tip", "main"]), initial);
    let proof = hub(&[
        "verify",
        candidate,
        "docs/a.md",
        "docs/b.md",
        "docs/pic",
        "--",
        "/bin/sh",
        "-ec",
        r#"grep -q '^new ' docs/a.md && grep -qx changed docs/b.md && test -s docs/pic"#,
    ]);
    let publish = ["adopt", proof.as_str().unwrap(), "release-pair"];
    let result = hub(&publish);
    assert_eq!(result["head"], head);
    assert_eq!(hub(&publish), result);
    assert_eq!(hub(&["status", "main", "entry"])["adopted"], result);
    run("clean", &["init"], true);
    run("clean", &["sync", "hub", head, "copy"], true);
    run("clean", &["audit", head], true);
    run("clean", &["restore-all", head, "restored"], true);
    run("clean", &["restore-all", id, "restored"], false);
    run("clean", &["restore-all", id, "original"], true);
    for p in ["docs/a.md", "docs/b.md", "docs/pic", "other"] {
        let expected = if p == "other" { "start" } else { "local" };
        assert_eq!(
            fs::read(root.join(expected).join(p))?,
            fs::read(root.join("restored").join(p))?
        );
        assert_eq!(
            fs::read(root.join("start").join(p))?,
            fs::read(root.join("original").join(p))?
        );
    }
    assert_eq!(run("clean", &["tip", "main"], true), initial);
    Ok(())
}
