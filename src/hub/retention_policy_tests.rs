use super::{Member, Policy, Session};
use crate::{Change, File, Repo, Rule};
use anyhow::Result;
use serde_json::{Value, json};
use std::{fs, path::Path};

fn call(path: &Path, leaf: &str, body: Value) -> Result<Value> {
    let repo = Repo::open(path)?;
    let session = Session::open(&repo, leaf)?;
    repo.hub(&session, body)
}

#[test]
fn restored_hub_preserves_rotated_policy_admission_and_pending_proof() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("hub");
    let archive = tmp.path().join("backup");
    let dest = tmp.path().join("restored");
    let repo = Repo::init(&source)?;
    let file = File::plain(b"ok".to_vec());
    let head = repo
        .record_fast(
            "work",
            &repo.tip("work")?,
            vec![Change::Put("check".into(), file.clone())],
            "seed",
            "seed",
            |_| Ok(file.clone()),
        )?
        .head;
    let retired = "a".repeat(64);
    let author = "b".repeat(64);
    let operator = "c".repeat(64);
    let mut policy = Policy {
        rule: Rule::nonempty("check"),
        members: [
            (
                "alice".into(),
                Member {
                    leaves: vec![retired.clone()],
                    grants: vec!["read".into(), "submit".into()],
                },
            ),
            (
                "ops".into(),
                Member {
                    leaves: vec![operator.clone()],
                    grants: vec!["read".into(), "verify".into(), "adopt".into()],
                },
            ),
        ]
        .into(),
    };
    let first = repo.set_policy(&policy)?;
    policy.members.get_mut("alice").unwrap().leaves = vec![author.clone()];
    let revision = repo.set_policy(&policy)?;
    assert_eq!(revision, first + 1);
    let submit = json!({"op":"submit","head":head,"request":"job"});
    let receipt = call(&source, &author, submit.clone())?;
    assert_eq!(receipt["submission"]["request"], "hub/alice/job");
    let batch = call(&source, &operator, json!({"op":"prepare","limit":1}))?;
    let checked = call(
        &source,
        &operator,
        json!({"op":"check","candidate":batch["candidate"]}),
    )?;
    let publish = json!({"op":"publish","proof":checked["proof"],"request":"land"});
    let report = repo.backup(&archive)?;
    assert_eq!(report.actor, repo.actor);
    assert!(report.delivery);
    assert_eq!(report.pending, 1);
    drop(repo);
    fs::remove_dir_all(&source)?;

    assert_eq!(
        Repo::restore_backup(&archive, &report.digest, &dest)?,
        report
    );
    let restored = Repo::open(&dest)?;
    assert_eq!(restored.actor, report.actor);
    assert_eq!(restored.verify_backup(&archive, &report.digest)?, report);
    // Submitting a locally recorded commit must not grant first-delivery credit.
    assert_eq!(
        restored
            .db
            .get::<Option<String>>("hub_deliveries", &[&head])?,
        Some(None)
    );
    assert!(Session::open(&restored, &retired).is_err());
    let connection = Repo::open(&dest)?;
    let session = Session::open(&connection, &author)?;
    assert_eq!(session.principal, "alice");
    assert_eq!(session.revision, revision);
    assert_eq!(session.policy, policy);
    session.require("submit")?;
    assert!(session.require("verify").is_err());
    let status = json!({"op":"status","request":"job"});
    assert_eq!(connection.hub(&session, status.clone())?, receipt);
    assert!(connection.hub(&session, publish.clone()).is_err());
    assert!(call(&dest, &operator, submit).is_err());
    let tip = call(&dest, &operator, publish)?;
    assert_eq!(tip["head"], head);
    assert_eq!(connection.hub(&session, status)?["adopted"], tip);

    // Revocation removes access but does not release the permanent reservation.
    policy.members.get_mut("ops").unwrap().leaves.push(retired);
    assert!(restored.set_policy(&policy).is_err());
    session.current(&connection)?;
    Ok(())
}
