use anyhow::{Context, Result};
use std::process::Command;
use tabula_rasa::{Change, File, Repo, retention::Root};

#[test]
fn failed_series_does_not_hide_other_evidence() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("local");
    let source = Repo::init(tmp.path().join("source"))?;
    let local = Repo::init(&db)?;
    let head = source.tip("work")?.head;
    assert!(
        local
            .sync_since(&source, "invalid", &head, "bad", None)
            .is_err()
    );
    drop(local);
    let report = Repo::open(db)?.retention_evidence()?;
    assert!(!report.roots.is_empty());
    assert_eq!(report.transfers.len(), 1);
    assert!(!report.transfers[0].complete);
    assert!(report.transfers[0].invalid_endpoints);
    Ok(())
}

#[test]
fn evidence_survives_reopen_transfer_and_withdrawal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("local");
    let source = Repo::init(tmp.path().join("other"))?;
    let base = source.tip("work")?;
    let body = File::plain(b"payload".to_vec());
    let tip = source.record_fast(
        "work",
        &base,
        vec![Change::Put("a".into(), body.clone())],
        "change",
        "seed",
        |_| Ok(body.clone()),
    )?;
    let local = Repo::init(&db)?;
    assert!(
        !local
            .sync_from(&source, &tip.head, "pull", Some(1))?
            .complete
    );
    drop(local);
    let local = Repo::open(&db)?;
    let first = local.retention_evidence()?;
    assert_eq!(first.transfers.len(), 1);
    assert!(!first.transfers[0].complete);
    assert_eq!(first.transfers[0].request, "pull");
    assert!(local.sync_from(&source, &tip.head, "pull", None)?.complete);
    local.pin_remote("dev", "local", "leaf", &tip)?;
    local.enable_cancellation()?;
    local.submit("main", &tip.head, "offer", &[])?;
    let second = local.retention_evidence()?;
    assert!(second.transfers[0].complete);
    assert!(second.roots.iter().any(
        |r| matches!(r, Root::Submission { pending: true, source, .. } if source == &tip.head)
    ));
    local.withdraw("main", "offer")?;
    let next = local.record_fast(
        "local",
        &local.tip("local")?,
        vec![Change::Put("b".into(), body.clone())],
        "follow",
        "new",
        |_| Ok(body.clone()),
    )?;
    drop(local);
    let local = Repo::open(&db)?;
    let before = local.gc_plan()?;
    let evidence = local.retention_evidence()?;
    assert!(
        evidence
            .roots
            .iter()
            .any(|r| matches!(r, Root::Task { name, tip } if name == "local" && tip == &next))
    );
    assert!(evidence.roots.iter().any(|r| matches!(r, Root::Replay { request, result, .. } if request == "follow" && result == &next)));
    assert!(evidence.roots.iter().any(
        |r| matches!(r, Root::RemotePin { task, tip: kept } if task == "local" && kept == &tip)
    ));
    assert!(evidence.roots.iter().any(
        |r| matches!(r, Root::Submission { pending: false, source, .. } if source == &tip.head)
    ));
    assert_eq!(local.gc_plan()?, before);
    drop(local);
    let response = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .arg("--db")
        .arg(&db)
        .args(["retention", "evidence"])
        .output()?;
    anyhow::ensure!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&response.stdout)?;
    assert_eq!(json, serde_json::to_value(evidence)?);
    assert!(
        json["transfers"][0]["complete"]
            .as_bool()
            .context("transfer flag")?
    );
    Ok(())
}
