use super::Scope;
use crate::{Change, File, Repo};
use anyhow::Result;
use std::{fs, path::Path};

fn ordinary(root: &Path) -> Result<(Repo, String)> {
    let repo = Repo::init(root.join("source"))?;
    let f = File::plain(b"value".to_vec());
    let t = repo.record_fast(
        "work",
        &repo.tip("work")?,
        vec![Change::Put("x".into(), f.clone())],
        "req",
        "req",
        |_| Ok(f.clone()),
    )?;
    Ok((repo, t.head))
}

#[test]
fn ordinary_loss_without_a_ref_blocks_reclamation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = ordinary(root)?;
    let r = Repo::init_offline(root.join("device"))?;
    let base = r.tip("main")?.head;
    assert!(
        r.sync_since(&source, &base, &head, "received", None)?
            .complete
    );
    let blob = r.offline_inventory(&head, &Scope::Snapshot)?.files["x"]
        .data
        .clone();
    assert!(r.db.remove_object(&blob)?);
    r.pin_offline(&source, "dup", &head, &Scope::Snapshot)?;
    let archive = root.join("dump");
    let proof = root.join("proof");
    if let Ok(report) = r.backup(&archive) {
        Repo::restore_backup(&archive, &report.digest, &proof)?;
        assert!(r.reclaim_plan(&archive, &report.digest, &proof).is_err());
    }
    Ok(())
}

#[test]
fn cached_handles_must_not_hide_damaged_recovery_state() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let source = root.join("term");
    let r = Repo::init_offline(&source)?;
    let archive = root.join("archive");
    let proof = root.join("proof");
    let digest = r.backup(&archive)?.digest;
    Repo::restore_backup(&archive, &digest, &proof)?;
    let held = Repo::open(&proof)?;
    let pre = r.db.state_digest()?;
    let plan = || r.reclaim_plan(&archive, &digest, &proof);
    assert!(plan()?.candidates.is_empty());
    assert_eq!(r.db.state_digest()?, pre);
    for path in [
        proof.join("TABULA-ACK"),
        source.join("TABULA"),
        proof.join("TABULA"),
    ] {
        let original = fs::read(&path)?;
        fs::write(&path, b"broken")?;
        assert!(plan().is_err(), "{}", path.display());
        fs::write(path, original)?;
    }
    drop(held);
    let copy = root.join("checkpoint");
    r.checkpoint(&copy)?;
    assert!(r.reclaim_plan(&archive, &digest, &copy).is_err());
    assert!(r.reclaim_plan(&archive, &digest, &source).is_err());
    assert_eq!(pre, r.db.state_digest()?);
    Ok(())
}

#[test]
fn offline_source_cannot_export_an_ordinary_archive() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init_offline(tmp.path().join("device"))?;
    let dest = tmp.path().join("archive");
    assert!(r.archive_local(&r.tip("work")?.head, &dest).is_err());
    assert!(!dest.exists());
    Ok(())
}

#[test]
fn failure_scopes_survive_but_advisory_caches_do_not() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = ordinary(root)?;
    source.submit("main", &head, "offer", &[])?;
    let id = source.batch("main", 1)?.candidate.unwrap();
    for path in ["a", "b"] {
        let attempt = source.start_check(&id)?;
        source.note_failure(&id, attempt, &[path.into()], &[])?;
    }
    let archive = root.join("full");
    let proof = root.join("restored");
    let report = source.backup(&archive)?;
    Repo::restore_backup(&archive, &report.digest, &proof)?;
    let r = Repo::open(proof)?;
    assert_eq!(
        r.db.required::<Vec<String>>("failed_checks", &[&id])?,
        ["[\"a\"]", "[\"b\"]"]
    );
    Ok(())
}

#[test]
fn restore_rebuilds_retry_status_from_current_proof_not_cached_decisions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = ordinary(root)?;
    source.submit("main", &head, "offer", &[])?;
    let id = source.batch("main", 1)?.candidate.unwrap();
    let paths = ["x".into()];
    assert!(
        source
            .verify(&id, &paths, &["/usr/bin/false".into()])
            .is_err()
    );
    assert_eq!(source.batch("main", 1)?.deferred, ["offer"]);
    let proof = source.verify(&id, &paths, &["/usr/bin/true".into()])?;
    let attempt = source.verification(&proof)?.attempt;
    // An advisory miss must not override a committed proof in the archive.
    source
        .db
        .put("recheck_success", &[&id], &Option::<(i64, String)>::None)?;
    source
        .db
        .put("inverse_checked", &[&head], &"unusable hint")?;
    let archive = root.join("backup");
    let restored = root.join("restored");
    let report = source.backup(&archive)?;
    Repo::restore_backup(&archive, &report.digest, &restored)?;
    let repo = Repo::open(restored)?;
    assert!(!repo.db.contains("inverse_checked", &[&head])?);
    // Check the first published snapshot, before running a scheduler.
    assert_eq!(
        repo.db
            .required::<(i64, String)>("recheck_success", &[&id])?,
        (attempt, proof.clone())
    );
    assert!(repo.db.contains("failed_checks", &[&id])?);
    assert_eq!(repo.batch("main", 1)?.candidate.as_ref(), Some(&id));
    assert_eq!(repo.verify_backup(&archive, &report.digest)?, report);

    // On another restore lose an issued proof *before* the first selection.
    let damaged = root.join("damaged");
    Repo::restore_backup(&archive, &report.digest, &damaged)?;
    let repo = Repo::open(damaged)?;
    let (kind, bytes) = repo.db.object(&proof)?.unwrap();
    assert!(repo.db.remove_object(&proof)?);
    assert_eq!(repo.batch("main", 1)?.deferred, ["offer"]);
    assert!(repo.attempt_matches(&id, attempt + 1)?);
    repo.db.replace_object(&proof, &kind, &bytes)?;
    assert_eq!(repo.ready_batch("main", 1)?.deferred, ["offer"]);
    assert!(repo.adopt(&proof, "stale").is_err());
    assert!(repo.attempt_matches(&id, attempt + 1)?);
    Ok(())
}

#[test]
fn restore_does_not_retire_an_attempt_still_waiting_for_a_proof() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = ordinary(root)?;
    source.submit("main", &head, "offer", &[])?;
    let id = source.batch("main", 1)?.candidate.unwrap();
    let failed = source.start_check(&id)?;
    source.note_failure(&id, failed, &["x".into()], &[])?;
    let old = source
        .verify_rule(&id, &crate::Rule::nonempty("x"), None)?
        .proof;
    let next = source.start_check(&id)?;
    let archive = root.join("full");
    let report = source.backup(&archive)?;
    let dest = root.join("restored");
    Repo::restore_backup(&archive, &report.digest, &dest)?;
    let r = Repo::open(dest)?;
    // The start fences the older success, but no binding exists to retire.
    assert_eq!(r.ready_batch("main", 1)?.deferred, ["offer"]);
    assert_eq!(r.batch("main", 1)?.deferred, ["offer"]);
    assert!(r.adopt(&old, "stale").is_err());
    assert!(r.attempt_matches(&id, next)?);
    assert_eq!(r.verify_backup(&archive, &report.digest)?, report);
    // A bogus hint cannot turn an unissued proof into a lost one.
    r.db.put("recheck_success", &[&id], &(next, "f".repeat(64)))?;
    assert_eq!(r.batch("main", 1)?.deferred, ["offer"]);
    assert!(r.attempt_matches(&id, next)?);
    let fresh = r.verify_rule(&id, &crate::Rule::nonempty("x"), None)?.proof;
    assert_eq!(r.verification(&fresh)?.attempt, next + 1);
    assert_eq!(r.batch("main", 1)?.candidate, Some(id));
    Ok(())
}

#[test]
fn backup_rejects_malformed_proof_bindings_before_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (source, _) = ordinary(tmp.path())?;
    let archive = tmp.path().join("malformed");
    for binding in [serde_json::json!("invalid"), serde_json::json!([null, 2])] {
        source
            .db
            .put("proof_attempts", &[&"a".repeat(64)], &binding)?;
        assert!(source.backup(&archive).is_err());
        assert!(!archive.exists());
    }
    Ok(())
}

#[test]
fn corrupt_fetched_intent_cannot_become_restore_evidence() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, _) = ordinary(root)?;
    let moved = source.record_fast(
        "work",
        &source.tip("work")?,
        vec![Change::Rename("x".into(), "other".into())],
        "rename",
        "rename",
        |_| unreachable!(),
    )?;
    let rewritten = source.rewrite(
        "work",
        &moved,
        "rewrite",
        crate::Edit::Amend {
            message: "new".into(),
            draft: None,
        },
    )?;
    let device = Repo::init_offline(root.join("device"))?;
    device.fetch_identity(&source, &rewritten.head, "other")?;
    let archive = root.join("valid");
    let digest = device.backup(&archive)?.digest;
    let proof = root.join("proof");
    Repo::restore_backup(&archive, &digest, &proof)?;
    Repo::open(&proof)?.file_identity(&rewritten.head, "other")?;
    let rows = device.db.scan::<String>("identity_intents", &[])?;
    assert!(!rows.is_empty());
    // The inner JSON still decodes, but no longer matches its key.
    let (key, raw) = &rows[0];
    device
        .db
        .put("identity_intents", &[&key[0]], &format!("{raw} "))?;
    assert!(device.file_identity(&rewritten.head, "other").is_err());
    assert!(device.backup(&root.join("invalid")).is_err());
    assert!(!root.join("invalid").exists());
    Ok(())
}

#[test]
fn repeated_blob_sizes_are_charged_per_restored_path() -> Result<()> {
    let mut inv = super::Inventory {
        head: "a".repeat(64),
        scope: Scope::Snapshot,
        objects: Default::default(),
        missing: vec![],
        files: Default::default(),
    };
    let file = File::plain("b".repeat(64));
    for i in 0..128 {
        inv.files.insert(format!("f{i}"), file.clone());
    }
    let mut reads = 0;
    super::materialize::check_expansion(&inv, |_| {
        reads += 1;
        Ok(16 * 1024 * 1024)
    })?;
    assert_eq!(reads, 1);
    inv.files.insert("excess".into(), file);
    assert!(super::materialize::check_expansion(&inv, |_| Ok(16 * 1024 * 1024)).is_err());
    Ok(())
}

#[test]
fn caches_are_never_authoritative() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = ordinary(root)?;
    for table in ["decision_file_v2", "queue_blocked"] {
        source.db.put(table, &[&head, "a"], &"unusable hint")?;
    }
    let archive = root.join("full");
    let proof = root.join("restored");
    let report = source.backup(&archive)?;
    Repo::restore_backup(&archive, &report.digest, &proof)?;
    let r = Repo::open(proof)?;
    for table in ["decision_file_v2", "queue_blocked"] {
        assert!(!r.db.contains(table, &[&head, "a"])?);
    }
    Ok(())
}
