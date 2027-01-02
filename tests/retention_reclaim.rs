use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet, fs, os::unix::fs::MetadataExt, path::Path, process::Command,
    time::Duration,
};

fn allocated_bytes(path: &Path) -> Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    let mut bytes = meta.blocks() * 512;
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            bytes += allocated_bytes(&entry?.path())?;
        }
    }
    Ok(bytes)
}

#[test]
fn reclaim_only_expired_exclusive_objects_with_verified_recovery() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let run = |db: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(root)
            .args(["--db", db])
            .args(args)
            .output()
    };
    let ok = |db: &str, args: &[&str]| -> Result<Vec<u8>> {
        let output = run(db, args)?;
        ensure!(
            output.status.success(),
            "{db} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    };
    let json =
        |db: &str, args: &[&str]| -> Result<Value> { Ok(serde_json::from_slice(&ok(db, args)?)?) };
    let reject = |args: &[&str]| -> Result<()> {
        let output = run("term", args)?;
        ensure!(
            output.status.code().is_some_and(|code| code != 0),
            "expected rejection: {args:?}"
        );
        Ok(())
    };

    ok("source", &["init"])?;
    ok("term", &["init", "--terminal", "--offline"])?;
    let payload = vec![0x5a_u8; 256 * 1024];
    fs::create_dir(root.join("input"))?;
    fs::write(root.join("input/a"), &payload)?;
    fs::write(root.join("input/b"), "active")?;
    fs::write(root.join("input/c"), "ordinary")?;
    let base = json("source", &["tip", "work"])?;
    ok(
        "source",
        &[
            "record-fast",
            "work",
            base["head"].as_str().context("base")?,
            &base["generation"].to_string(),
            "input",
            "seed",
            "seed",
            "a",
            "b",
            "c",
        ],
    )?;
    let tip = json("source", &["tip", "work"])?;
    let head = tip["head"].as_str().context("head")?;
    let full = json("term", &["retention", "pin", "source", "old", head])?;
    let blob = full["files"]["a"]["data"]
        .as_str()
        .context("released blob")?;
    // Promote part of the released snapshot to ordinary storage without a local ref.
    let ordinary = json(
        "term",
        &["retention", "fetch", "source", head, "--file", "c"],
    )?;
    let released = json(
        "term",
        &["retention", "release", "old", "--keep-seconds", "1"],
    )?;
    let deadline = released["pins"]["old"]["release"]["at"]
        .as_u64()
        .context("release time")?
        + 1;
    assert_eq!(released["deadlines"][blob], deadline);
    // Deadlines are inclusive, at integer Unix-second resolution.
    std::thread::sleep(Duration::from_millis(2200));

    let checkpoint = |archive: &str, proof: &str| -> Result<String> {
        let backup = json("term", &["retention", "backup", archive])?;
        let digest = backup["digest"].as_str().context("backup digest")?;
        ok(proof, &["restore-backup", archive, digest])?;
        Ok(digest.to_owned())
    };
    let old_digest = checkpoint("old.arc", "old-proof")?;
    let stale = json(
        "term",
        &["retention", "plan", "old.arc", &old_digest, "old-proof"],
    )?;
    let active = json(
        "term",
        &["retention", "pin", "source", "keep", head, "--file", "b"],
    )?;
    assert!(
        stale["candidates"]
            .as_array()
            .context("stale candidates")?
            .iter()
            .any(|obj| obj["id"] == active["files"]["b"]["data"])
    );
    fs::rename(root.join("source"), root.join("disconnected"))?;
    fs::remove_dir_all(root.join("input"))?;
    let holdings = || json("term", &["retention", "holdings"]);
    let before = holdings()?;
    reject(&[
        "retention",
        "apply",
        "old.arc",
        &old_digest,
        "old-proof",
        stale["token"].as_str().context("stale token")?,
    ])?;
    assert_eq!(holdings()?, before);

    let digest = checkpoint("backup.arc", "proof")?;
    let plan_args = ["retention", "plan", "backup.arc", &digest, "proof"];
    let plan = json("term", &plan_args)?;
    let token = plan["token"].as_str().context("plan token")?;
    let apply = ["retention", "apply", "backup.arc", &digest, "proof", token];
    // Restore rebuilds the WAL history; the receipt must bind the proof's
    // generation, not the source's, even though the logical backup matches.
    let source_ack = fs::read(root.join("term/TABULA-ACK"))?;
    let proof_ack_path = root.join("proof/TABULA-ACK");
    let proof_ack = fs::read(&proof_ack_path)?;
    let generation = |ack: &[u8]| u64::from_be_bytes(ack[..8].try_into().unwrap());
    assert_ne!(generation(&source_ack), generation(&proof_ack));
    let receipt = root.join("proof/TABULA-RESTORED");
    let restored = fs::read_to_string(&receipt)?;
    assert_eq!(restored, format!("{digest}:{}", generation(&proof_ack)));
    assert_eq!(json("proof", &["retention", "holdings"])?, before);

    reject(&["restore-backup", "backup.arc", &digest])?;
    reject(&[
        "retention",
        "export-ordinary",
        "backup.arc",
        &digest,
        "proof",
        "term",
    ])?;
    assert!(!root.join("term/TABULA-RESTORED").exists());
    assert_eq!(
        fs::read(root.join("term/TABULA"))?,
        fs::read(root.join("proof/TABULA"))?
    );

    fs::write(&receipt, format!("{digest}:{}", generation(&source_ack)))?;
    reject(&plan_args)?;
    reject(&apply)?;
    fs::write(&receipt, restored)?;
    fs::write(&proof_ack_path, &source_ack)?;
    reject(&plan_args)?;
    reject(&apply)?;
    fs::write(&proof_ack_path, proof_ack)?;
    assert_eq!(fs::read(root.join("term/TABULA-ACK"))?, source_ack);
    assert_eq!(holdings()?, before);
    ok(
        "term",
        &["retention", "verify-backup", "backup.arc", &digest],
    )?;

    // Keep all arguments identical, changing only the evidence on disk.
    let rename = |from: &str, to: &str| fs::rename(root.join(from), root.join(to));
    rename("backup.arc", "missing.arc")?;
    reject(&plan_args)?;
    reject(&apply)?;
    rename("missing.arc", "backup.arc")?;
    rename("proof", "saved-proof")?;
    rename("old-proof", "proof")?;
    reject(&plan_args)?;
    reject(&apply)?;
    rename("proof", "old-proof")?;
    rename("saved-proof", "proof")?;
    assert_eq!(holdings()?, before);

    let mut expected: BTreeSet<String> = serde_json::from_value(full["objects"].clone())?;
    for inventory in [&active, &ordinary] {
        for id in inventory["objects"]
            .as_array()
            .context("protected objects")?
        {
            expected.remove(id.as_str().context("protected ID")?);
        }
    }
    assert!(expected.contains(blob));
    let candidates = plan["candidates"].as_array().context("candidates")?;
    let mut bytes = 0_u64;
    for obj in candidates {
        let id = obj["id"].as_str().context("candidate ID")?;
        assert!(expected.remove(id), "unexpected or duplicate ID {id}");
        if id == blob {
            assert_eq!(obj["kind"], "blob");
            assert_eq!(obj["bytes"], payload.len());
        }
        bytes += obj["bytes"].as_u64().context("candidate bytes")?;
    }
    assert!(expected.is_empty());
    assert_eq!(plan["bytes"], bytes);
    let mut remaining = before["deadlines"].as_object().context("held IDs")?.clone();
    assert_eq!(plan["objects_before"], remaining.len());
    for obj in candidates {
        assert_eq!(
            remaining.remove(obj["id"].as_str().unwrap()),
            Some(json!(deadline))
        );
    }

    let physical_before = allocated_bytes(&root.join("term"))?;
    let result = json("term", &apply)?;
    let physical_after = allocated_bytes(&root.join("term"))?;
    eprintln!("RETENTION_RECLAIM_LOGICAL {result}");
    eprintln!(
        "RETENTION_RECLAIM_ALLOCATED_BYTES {}",
        json!({"before": physical_before, "after": physical_after})
    );
    assert_eq!(result["replay"], false);
    for key in ["token", "bytes", "objects_before", "bytes_before"] {
        assert_eq!(result[key], plan[key]);
    }
    assert_eq!(result["removed"], plan["candidates"]);
    assert_eq!(result["objects_after"], remaining.len());
    assert_eq!(
        result["bytes_after"],
        plan["bytes_before"].as_u64().context("bytes before")? - bytes
    );
    let after = holdings()?;
    assert_eq!(after["deadlines"], Value::Object(remaining));
    let replay = json("term", &apply)?;
    assert_eq!(replay["token"], token);
    assert_eq!(replay["replay"], true);
    assert_eq!(holdings()?, after);

    reject(&["retention", "restore-pin", "old", "gone"])?;
    ok("term", &["retention", "restore-pin", "keep", "kept"])?;
    assert_eq!(fs::read(root.join("kept/b"))?, b"active");
    ok(
        "term",
        &["retention", "restore", head, "normal", "--file", "c"],
    )?;
    assert_eq!(fs::read(root.join("normal/c"))?, b"ordinary");
    ok("fresh", &["restore-backup", "backup.arc", &digest])?;
    for (db, out) in [("proof", "verified"), ("fresh", "recovered")] {
        ok(db, &["retention", "restore-pin", "old", out])?;
        assert_eq!(fs::read(root.join(out).join("a"))?, payload);
    }
    Ok(())
}
