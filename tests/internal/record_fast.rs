use anyhow::Result;
use tabula_rasa::{Change::*, File, Repo};

fn file(p: &str) -> File<Vec<u8>> {
    File {
        data: p.as_bytes().to_vec(),
        executable: p == "z",
    }
}

#[test]
fn concurrent_change_or_late_receipt_failure_cannot_publish() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let other = Repo::open(&db)?;

    let tip = r.tip("work")?;
    let edits = || vec![Put("x".into(), file("x"))];
    let result = r.record_fast("work", &tip, edits(), "r", "", |_| {
        // Even a destructive update restoring the same bytes invalidates proofs.
        let nodes = other.db.object_ids(Some("node"))?;
        assert!(!nodes.is_empty());
        for id in nodes {
            let (kind, data) = other.db.object(&id)?.unwrap();
            other.db.replace_object(&id, &kind, &data)?;
        }
        Ok(file("x"))
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("object store changed")
    );
    let before = r.db.object_ids(None)?;
    r.db.fail_next("operations");
    assert!(
        r.record_fast("work", &tip, edits(), "r", "", |_| Ok(file("x")))
            .is_err()
    );
    assert_eq!(r.tip("work")?, tip);
    assert_eq!(r.db.object_ids(None)?, before);

    let race = r.record_fast("work", &tip, edits(), "late", "", |_| {
        other.record_fast("work", &tip, edits(), "r", "", |_| Ok(file("x")))?;
        Ok(file("x"))
    });
    let race = race.unwrap_err();
    assert!(race.to_string().contains("stale tip"));
    assert_eq!(crate::classify_error(&race), crate::ErrorCode::Conflict);
    let replay = r.record_fast("work", &tip, edits(), "r", "", |_| panic!())?;
    assert_eq!(replay.generation, 1);
    assert_eq!(r.tip("work")?, replay);
    Ok(())
}

#[test]
fn corrupt_second_blob_rolls_back_first_insert_and_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;

    let tip = r.record_fast(
        "work",
        &r.tip("work")?,
        vec![Put("b".into(), file("b"))],
        "seed",
        "",
        |p| Ok(file(p)),
    )?;
    let blobs = r.db.object_ids(Some("blob"))?;
    assert_eq!(blobs.len(), 1);
    r.db.replace_object(&blobs[0], "blob", &[0])?;
    let receipts = r.db.scan::<serde_json::Value>("operations", &[])?;
    r.take_stats();
    let result = r.record_fast(
        "work",
        &tip,
        vec![Put("a".into(), file("a")), Put("b".into(), file("b"))],
        "batch",
        "",
        |p| Ok(file(p)),
    );
    assert!(result.unwrap_err().to_string().contains("corrupt blob"));
    assert_eq!(r.take_stats().blob_bytes_written, 1);
    assert_eq!(r.tip("work")?, tip);
    assert_eq!(r.db.object_ids(Some("blob"))?, blobs);
    assert_eq!(r.db.scan::<serde_json::Value>("operations", &[])?, receipts);
    Ok(())
}
