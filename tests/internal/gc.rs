use anyhow::Result;
use tabula_rasa::{Change, File, Repo, Tip};

fn seed(r: &Repo) -> Result<Tip> {
    let old = r.tip("work")?;
    let f = File::plain(b"unique".to_vec());
    r.record_fast(
        "work",
        &old,
        vec![Change::Put("x".into(), f.clone())],
        "seed",
        "one",
        |_| Ok(f.clone()),
    )
}

#[test]
fn stale_plan_does_not_evict_or_publish_and_replay_keeps_the_receipts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    let before = r.tip("main")?;
    let head = seed(&r)?;
    r.submit("main", &head.head, "s", &[])?;
    let candidate = r.propose("main", &head.head)?;
    let proof = r.verify(&candidate, &["x".into()], &["/usr/bin/true".into()])?;
    let old = r.gc_plan()?;
    assert!(old.certificates > 0);
    let other = Repo::open(&path)?;
    other.branch("unpublished", &head.head)?;
    assert!(r.gc_apply(&old.token).is_err());
    let refreshed = r.gc_plan()?;
    assert_eq!(old.certificates, refreshed.certificates);
    assert_eq!(r.gc_apply(&refreshed.token)?, refreshed);
    assert!(r.gc_apply(&refreshed.token).is_err());
    assert_eq!(r.tip("main")?, before);
    assert!(other.status("main", "s")?.is_some());
    assert_eq!(
        r.read(&other.tip("unpublished")?.head, "x")?.data,
        b"unique"
    );
    let adopted = r.adopt(&proof, "publish")?;
    let fresh = r.gc_plan()?;
    r.gc_apply(&fresh.token)?;
    assert_eq!(other.adopt(&proof, "publish")?, adopted);
    other.audit_full(&adopted.head)?;
    Ok(())
}

#[test]
fn interrupted_sync_and_sparse_proofs_survive_compaction() -> Result<()> {
    let d = tempfile::tempdir()?;
    let r = Repo::init(d.path().join("r"))?;
    let head = seed(&r)?.head;
    let copy = Repo::init(d.path().join("copy"))?;
    let start = copy.sync_from(&r, &head, "resume", Some(1))?;
    assert!(!start.complete);
    copy.gc_apply(&copy.gc_plan()?.token)?;
    let end = copy.sync_from(&r, &head, "resume", None)?;
    assert!(end.complete && end.reused > start.reused);
    copy.audit_full(&head)?;
    let lite = Repo::init(d.path().join("lite"))?;
    lite.fetch_index(&r, &head)?;
    lite.gc_apply(&lite.gc_plan()?.token)?;
    assert!(lite.read(&head, "x").is_err());
    lite.fetch_body(&r, &head, "x")?;
    assert_eq!(lite.read(&head, "x")?.data, b"unique");
    Ok(())
}

#[test]
fn missing_data_or_interrupted_eviction_fails_closed() -> Result<()> {
    let d = tempfile::tempdir()?;
    let path = d.path().join("r");
    let r = Repo::init(&path)?;
    let head = seed(&r)?.head;
    r.submit("main", &head, "s", &[])?;
    let plan = r.gc_plan()?;
    let operations = r.db.scan::<serde_json::Value>("operations", &[])?;
    assert!(plan.certificates > 1);
    r.db.fail_after("certified", 1);
    assert!(r.gc_apply(&plan.token).is_err());
    assert_eq!(r.gc_plan()?, plan);
    assert_eq!(
        r.db.scan::<serde_json::Value>("operations", &[])?,
        operations
    );
    let blobs = r.db.object_ids(Some("blob"))?;
    assert_eq!(blobs.len(), 1);
    assert!(r.db.remove_object(&blobs[0])?);
    assert!(r.gc_plan().is_err());
    assert!(r.gc_apply(&plan.token).is_err());
    assert_eq!(
        r.db.scan::<serde_json::Value>("certified", &[])?.len() as i64,
        plan.certificates
    );
    assert_eq!(r.tip("work")?.head, head);
    Ok(())
}
