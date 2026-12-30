//! Exercise the installed CLI paths; large fixture is opt-in for release testing.
use anyhow::{Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path, process::Command, time::Instant};
use tabula_rasa::{Change, File, Repo};

fn cli(root: &Path, db: &str, args: &[&str], success: bool) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .current_dir(root)
        .args(["--db", db])
        .args(args)
        .output()?;
    ensure!(
        output.status.success() == success,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn input(name: &str, changed: bool) -> File<Vec<u8>> {
    let changed = changed && name == "files/000001";
    File {
        data: if changed {
            b"new".to_vec()
        } else {
            name.as_bytes().to_vec()
        },
        executable: changed || name.ends_with('7'),
    }
}

fn run(n: usize, magic: &[u8; 8]) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let sender = Repo::init(root.join("src"))?;
    let seed = (0..n)
        .map(|i| {
            let path = format!("files/{i:06}");
            let file = input(&path, false);
            Change::Put(path, file)
        })
        .collect();
    let plan = sender.confirm("work", seed)?;
    let old = sender.record(&plan, &[], "seed", "seed", |p| Ok(input(p, false)))?;
    drop(plan);
    let path = "files/000001";
    let latest = sender.record_fast(
        "work",
        &old,
        vec![Change::Put(path.into(), input(path, true))],
        "change",
        "change",
        |p| Ok(input(p, true)),
    )?;
    drop(sender);
    let start = Instant::now();
    let count = cli(root, "src", &["send", &latest.head, "bundle"], true)?;
    let sent = start.elapsed();
    let mut header = [0; 8];
    fs::File::open(root.join("bundle"))?.read_exact(&mut header)?;
    assert_eq!(&header, magic);
    let start = Instant::now();
    drop(Repo::init(root.join("bundle-db"))?);
    assert_eq!(
        cli(root, "bundle-db", &["receive", "bundle", "pull"], true)?,
        latest.head
    );
    let received = start.elapsed();
    let start = Instant::now();
    drop(Repo::init(root.join("delta-db"))?);
    let part = cli(
        root,
        "delta-db",
        &["sync", "src", &latest.head, "pull", "--max-objects", "513"],
        false,
    )?;
    assert_eq!(part["complete"], false);
    assert_eq!(part["transferred"], 513);
    assert_eq!(part["objects"], count);
    let done = cli(
        root,
        "delta-db",
        &["sync", "src", &latest.head, "pull"],
        true,
    )?;
    let resumed = start.elapsed();
    assert_eq!(done["complete"], true);
    assert_eq!(done["replay"], false);
    assert_eq!(done["reused"], part["reused"].as_u64().unwrap() + 513);
    assert_eq!(done["manifest_bytes"], part["manifest_bytes"]);
    assert_eq!(done["head"], latest.head);
    eprintln!(
        "files={n}, objects={count}, manifest_bytes={}, bundle_bytes={}, send={sent:?}, receive={received:?}, sync_pause_and_resume={resumed:?}",
        done["manifest_bytes"],
        fs::metadata(root.join("bundle"))?.len()
    );
    fs::remove_dir_all(root.join("src"))?;
    fs::remove_file(root.join("bundle"))?;
    for name in ["bundle-db", "delta-db"] {
        let dest = Repo::open(root.join(name))?;
        assert_eq!(dest.tip("main")?.generation, 0);
        assert_eq!(dest.tip("work")?.generation, 0);
        assert_eq!(dest.commit(&latest.head)?.parents, [old.head.as_str()]);
        dest.audit_full(&latest.head)?;
        for (id, changed) in [(&old.head, false), (&latest.head, true)] {
            let index = dest.index(id)?;
            assert_eq!(index.len(), n);
            for (i, (path, entry)) in index.iter().enumerate() {
                assert_eq!(path, &format!("files/{i:06}"));
                let file = input(path, changed);
                let hash = Sha256::new()
                    .chain_update(b"blob\0")
                    .chain_update(file.data)
                    .finalize();
                assert_eq!(entry.data, format!("{hash:x}"));
                assert_eq!(entry.executable, file.executable);
            }
        }
    }
    Ok(())
}

#[test]
fn legacy_bundle_and_batched_delta_resume() -> Result<()> {
    run(1000, b"TABULA02")
}

#[test]
#[ignore = "large release fixture: 400k paths, two independent full transfers"]
fn large_bundle_and_batched_delta_resume() -> Result<()> {
    run(400000, b"TABULA03")
}
