//! Exercise the documented commands across separate process lifetimes and stores.
use anyhow::Result;
use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn offline_edit_review_and_publication() -> Result<()> {
    offline_workflow(&["init"])
}

#[test]
fn terminal_offline_edit_review_and_publication() -> Result<()> {
    offline_workflow(&["init", "--terminal"])
}

fn offline_workflow(init: &[&str]) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let cli = |db: &str, args: &[&str]| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(root)
            .args(["--db", db])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if out.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&out.stdout).unwrap()
        }
    };
    let a = |args: &[&str]| cli("a.db", args);
    let b = |args: &[&str]| cli("b.db", args);
    a(init);
    let main = b(&["init"]);
    fs::create_dir(root.join("input"))?;
    fs::write(root.join("input/x"), b"one")?;
    fs::write(root.join("input/y"), b"two")?;
    let plan = a(&["check", "work", "input", "x", "y"]);
    assert_eq!(plan["outside_checked"], false);
    fs::write(root.join("checked"), serde_json::to_vec(&plan)?)?;
    let tip = a(&["record", "checked", "input", "r1", "one"]);
    let base = tip["head"].as_str().unwrap();
    let edited = a(&["rewrite", "work", base, "1", "r2", "amend", "edited"]);
    let head = edited["head"].as_str().unwrap();
    b(&["fetch-paths", "a.db", head, "x"]);
    b(&["branch", "task", head]);
    b(&["view", "task", "local", "x"]);
    assert!(!root.join("local/y").exists());
    fs::write(root.join("local/x"), b"uncommitted")?;
    a(&["send", head, "transfer"]);
    assert_eq!(b(&["receive", "transfer", "import"]), head);
    assert_eq!(b(&["successors", base])[0]["result"], edited);
    assert_eq!(b(&["tip", "main"]), main);
    let candidate = b(&["propose", "main", head]);
    let c = candidate.as_str().unwrap();
    assert_eq!(b(&["candidate", c])["head"], head);
    let proof = b(&[
        "verify",
        c,
        "x",
        "y",
        "--",
        "/bin/sh",
        "-ec",
        r#"test "$(cat x y)" = onetwo"#,
    ]);
    let proof = proof.as_str().unwrap();
    assert_eq!(b(&["proof", proof])["candidate"], c);
    let published = b(&["adopt", proof, "publish"]);
    assert_eq!(published["head"], head);
    assert_eq!(b(&["adopt", proof, "publish"]), published);
    assert_eq!(fs::read(root.join("local/x"))?, b"uncommitted");
    Ok(())
}
