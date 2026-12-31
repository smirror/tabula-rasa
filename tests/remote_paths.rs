//! Exercise path selection without starting a service or using real credentials.
use anyhow::Result;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use tabula_rasa::Repo;

const CONNECT: &[&str] = &[
    "connect",
    "origin",
    "--addr",
    "127.0.0.1:1",
    "--ca",
    "missing",
    "--cert",
    "missing",
    "--key",
    "missing",
    "--peer",
    "missing",
];

fn failure(root: &Path, db: &str, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .current_dir(root)
        .args(["--db", db])
        .args(args)
        .output()
        .unwrap();
    assert!(!out.status.success());
    String::from_utf8(out.stderr).unwrap()
}

fn settings(dir: &Path, contents: &str) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    let path = dir.join("origin.json");
    fs::write(&path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[test]
fn trailing_slash_creates_only_the_sibling() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    Repo::init(root.join("local.rocks"))?;
    // The missing peer stops connect after directory creation, before transport.
    failure(root, "local.rocks///", CONNECT);
    let dir = root.join("local.rocks.connections");
    assert!(dir.is_dir());
    assert_eq!(dir.read_dir()?.count(), 0);
    assert!(!root.join("local.rocks/.connections").exists());
    Ok(())
}

#[test]
fn existing_settings_are_shared_across_spellings() -> Result<()> {
    for name in ["db.connections", "db/.connections", "db/..connections"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        Repo::init(root.join("db"))?;
        symlink(root, root.join("alias"))?;
        let dir = root.join(name);
        let peer = root.join("synthetic.pem");
        fs::write(&peer, "not a certificate")?;
        let profile = serde_json::json!({
            "endpoint": {"addr": "127.0.0.1:1", "name": "localhost",
                "keys": {"ca": peer, "cert": peer, "key": peer, "peer": peer}},
            "peer": "synthetic"
        })
        .to_string();
        settings(&dir, &profile)?;
        for db in ["db", "db/", "db/.", "alias/db"] {
            let err = failure(root, db, CONNECT);
            assert!(err.contains("connection exists"), "{err}");
            let err = failure(root, db, &["via", "origin", "hub", "tip"]);
            assert!(err.contains("missing peer certificate"), "{err}");
        }
        assert_eq!(fs::read_to_string(dir.join("origin.json"))?, profile);
        assert_eq!(
            root.join("db.connections").exists(),
            name == "db.connections"
        );
    }
    Ok(())
}

#[test]
fn conflicting_settings_stop_reads_and_writes_without_changes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    Repo::init(root.join("db"))?;
    let sibling = root.join("db.connections");
    let legacy = root.join("db/.connections");
    settings(&sibling, "first")?;
    settings(&legacy, "second")?;
    let update = [CONNECT, &["--update"]].concat();
    for db in ["db", "db/"] {
        for args in [
            CONNECT,
            &update,
            &["via", "origin", "hub", "tip"],
            &["pin", "origin", "task", "x"],
        ] {
            let err = failure(root, db, args);
            assert!(err.contains("conflicting connection directories"), "{err}");
        }
    }
    assert_eq!(fs::read_to_string(sibling.join("origin.json"))?, "first");
    assert_eq!(fs::read_to_string(legacy.join("origin.json"))?, "second");
    Ok(())
}
