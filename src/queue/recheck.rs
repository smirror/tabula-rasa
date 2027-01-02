use crate::{Change, File, Repo, Rule};
use anyhow::Result;

#[test]
fn only_a_current_intact_success_unblocks_the_exact_candidate() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    let data = File::plain(b"ok".to_vec());
    let plan = r.confirm("work", vec![Change::Put("check".into(), data.clone())])?;
    let tip = r.record(&plan, &[], "record", "edit", |_| Ok(data.clone()))?;
    r.submit("main", &tip.head, "job", &[])?;
    let id = r.batch("main", 1)?.candidate.unwrap();
    let paths = ["check".into()];
    let fail = ["/usr/bin/false".into()];
    let pass = ["/usr/bin/true".into()];
    assert!(r.verify(&id, &paths, &fail).is_err());
    let other = r.propose("main", &tip.head)?;
    assert_ne!(other, id);
    r.verify(&other, &paths, &pass)?;
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    let proof = r.verify(&id, &paths, &pass)?;
    assert!(r.db.contains("failed_checks", &[&id])?);
    assert_eq!(r.ready_batch("main", 1)?.candidate.as_ref(), Some(&id));
    // Simulate upgrade after a completed retry, then a lost proof.
    assert!(r.db.delete("recheck_success", &[&id])?);
    drop(r);
    let r = Repo::open(&path)?;
    assert_eq!(r.batch("main", 1)?.candidate.as_ref(), Some(&id));
    let (kind, bytes) = r.db.object(&proof)?.unwrap();
    assert!(r.db.remove_object(&proof)?);
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    r.db.replace_object(&proof, &kind, &bytes)?;
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    assert!(r.adopt(&proof, "publish").is_err());
    r.verify_rule(&id, &Rule::nonempty("check"), None)?;
    assert_eq!(r.batch("main", 1)?.candidate.as_ref(), Some(&id));
    assert!(r.verify(&id, &paths, &fail).is_err());
    assert_eq!(r.ready_batch("main", 1)?.deferred, ["job"]);
    r.verify(&id, &paths, &pass)?;
    r.start_check(&id)?;
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    Ok(())
}

fn queued_pair(r: &Repo) -> Result<String> {
    let data = File::plain(b"ok".to_vec());
    let plan = r.confirm(
        "work",
        vec![
            Change::Put("a".into(), data.clone()),
            Change::Put("b".into(), data.clone()),
        ],
    )?;
    let tip = r.record(&plan, &[], "record", "edit", |_| Ok(data.clone()))?;
    r.submit("main", &tip.head, "job", &[])?;
    Ok(r.batch("main", 1)?.candidate.unwrap())
}

#[test]
fn legacy_proof_backfill_repairs_a_cached_miss_only_for_the_latest_success() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let id = queued_pair(&r)?;
    let paths = ["a".into()];
    let pass = ["/usr/bin/true".into()];
    assert!(r.verify(&id, &paths, &["/usr/bin/false".into()]).is_err());
    let old = r.verify(&id, &paths, &pass)?;
    let current = r.verify(&id, &paths, &pass)?;
    assert!(r.db.delete("recheck_success", &[&id])?);
    for proof in [&old, &current] {
        assert!(r.db.delete("proof_attempts", &[proof])?);
    }
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    assert!(r.db.contains("recheck_success", &[&id])?);
    r.verification(&current)?;
    r.verification(&old)?;
    assert_eq!(r.ready_batch("main", 1)?.candidate.as_ref(), Some(&id));
    assert_eq!(r.batch("main", 1)?.candidate.as_ref(), Some(&id));
    Ok(())
}

#[test]
fn restored_duplicate_bindings_never_choose_or_retire_an_arbitrary_proof() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let r = Repo::init(root.join("db"))?;
    let id = queued_pair(&r)?;
    let failed = r.start_check(&id)?;
    r.note_failure(&id, failed, &["a".into()], &[])?;
    let proof = r.verify_rule(&id, &Rule::nonempty("a"), None)?.proof;
    let mut other = r.verification(&proof)?;
    other.command.push("duplicate".into());
    let second = r.put_json(crate::integrate::VERIFIED, &other)?;
    // A legacy proof may not have a binding until its first successful read.
    let legacy = root.join("legacy");
    let old = r.backup(&legacy)?;
    let from_legacy = root.join("from-legacy");
    Repo::restore_backup(&legacy, &old.digest, &from_legacy)?;
    let backfilled = Repo::open(from_legacy)?;
    assert_eq!(backfilled.batch("main", 1)?.candidate.as_ref(), Some(&id));
    backfilled.verification(&second)?;
    assert!(backfilled.db.remove_object(&second)?);
    let err = backfilled.ready_batch("main", 1).unwrap_err();
    assert!(
        err.to_string().contains("ambiguous verification"),
        "{err:#}"
    );
    assert!(backfilled.attempt_matches(&id, other.attempt)?);

    r.db.put("proof_attempts", &[&second], &(&id, other.attempt))?;
    let archive = root.join("archive");
    let dest = root.join("restore");
    let report = r.backup(&archive)?;
    Repo::restore_backup(&archive, &report.digest, &dest)?;
    let restored = Repo::open(dest)?;
    assert!(restored.db.contains("recheck_success", &[&id])?);
    for result in [restored.batch("main", 1), restored.ready_batch("main", 1)] {
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("ambiguous verification"),
            "{err:#}"
        );
        assert!(restored.attempt_matches(&id, other.attempt)?);
    }
    restored.verify_rule(&id, &Rule::nonempty("a"), None)?;
    assert_eq!(restored.batch("main", 1)?.candidate, Some(id));
    Ok(())
}

#[test]
fn legacy_backfill_does_not_revive_an_unreadable_proof() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let id = queued_pair(&r)?;
    let paths = ["a".into()];
    assert!(r.verify(&id, &paths, &["/usr/bin/false".into()]).is_err());
    let proof = r.verify(&id, &paths, &["/usr/bin/true".into()])?;
    assert!(r.db.delete("recheck_success", &[&id])?);
    assert!(r.db.delete("proof_attempts", &[&proof])?);
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    let (kind, bytes) = r.db.object(&proof)?.unwrap();
    assert!(r.db.remove_object(&proof)?);
    assert!(r.verification(&proof).is_err());
    r.db.replace_object(&proof, &kind, &bytes)?;
    r.verification(&proof)?;
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    assert!(r.adopt(&proof, "land").is_err());
    Ok(())
}

#[test]
fn successful_prefix_retry_keeps_failed_extension_and_its_dependent_blocked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let prefix = queued_pair(&r)?;
    for (name, dep) in [("extension", "job"), ("child", "extension")] {
        r.branch(name, &r.tip("main")?.head)?;
        let data = File::plain(b"ok".to_vec());
        let plan = r.confirm(name, vec![Change::Put(name.into(), data.clone())])?;
        let tip = r.record(&plan, &[], name, name, |_| Ok(data.clone()))?;
        r.submit("main", &tip.head, name, &[dep.into()])?;
    }
    let extension = r.batch("main", 2)?.candidate.unwrap();
    let fail = ["/usr/bin/false".into()];
    let pass = ["/usr/bin/true".into()];
    assert!(r.verify(&extension, &["extension".into()], &fail).is_err());
    assert!(r.verify(&prefix, &["a".into()], &fail).is_err());
    let blocked = r.batch("main", 3)?;
    assert_eq!(blocked.deferred, ["job"]);
    assert_eq!(blocked.waiting["extension"], ["job"]);

    r.verify(&prefix, &["a".into()], &pass)?;
    let backup = tmp.path().join("backup");
    let dest = tmp.path().join("restored");
    let report = r.backup(&backup)?;
    Repo::restore_backup(&backup, &report.digest, &dest)?;
    let r = Repo::open(dest)?;
    for batch in [r.batch("main", 3)?, r.ready_batch("main", 3)?] {
        assert_eq!(batch.candidate.as_ref(), Some(&prefix));
        assert_eq!(batch.included, ["job"]);
        assert_eq!(batch.deferred, ["extension"]);
        assert_eq!(batch.waiting["child"], ["extension"]);
    }
    r.verify(&extension, &["extension".into()], &pass)?;
    assert_eq!(r.batch("main", 3)?.included, ["job", "extension", "child"]);
    Ok(())
}

#[test]
fn managed_incompletion_invalidates_local_retry_until_a_new_success() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let id = queued_pair(&r)?;
    let paths = ["a".into()];
    let pass = ["/usr/bin/true".into()];
    assert!(r.verify(&id, &paths, &["/usr/bin/false".into()]).is_err());
    let proof = r.verify(&id, &paths, &pass)?;
    assert_eq!(r.batch("main", 1)?.candidate.as_ref(), Some(&id));

    let tx = r.write()?;
    r.mark_attempt_incomplete(&tx, &id)?;
    tx.commit()?;
    let backup = tmp.path().join("backup");
    let dest = tmp.path().join("restored");
    let report = r.backup(&backup)?;
    Repo::restore_backup(&backup, &report.digest, &dest)?;
    let r = Repo::open(dest)?;
    assert_eq!(r.ready_batch("main", 1)?.deferred, ["job"]);
    assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
    assert!(r.adopt(&proof, "publish").is_err());
    r.verify(&id, &paths, &pass)?;
    assert_eq!(r.ready_batch("main", 1)?.candidate.as_ref(), Some(&id));
    Ok(())
}

#[test]
fn successful_retry_preserves_separate_failed_correction_scopes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let id = queued_pair(&r)?;
    for path in ["a", "b"] {
        assert!(
            r.verify(&id, &[path.into()], &["/usr/bin/false".into()])
                .is_err()
        );
        assert_eq!(r.batch("main", 1)?.deferred, ["job"]);
        r.verify(&id, &[path.into()], &["/usr/bin/true".into()])?;
        assert_eq!(r.batch("main", 1)?.candidate.as_ref(), Some(&id));
    }

    let fix = |path: &str| (path.to_string(), Some(File::plain(b"fixed".to_vec())));
    r.correct(&id, &[fix("a")].into())?;
    r.correct(&id, &[fix("b")].into())?;
    let err = r.correct(&id, &[fix("a"), fix("b")].into()).unwrap_err();
    assert_eq!(err.to_string(), "outside failed check");
    Ok(())
}
