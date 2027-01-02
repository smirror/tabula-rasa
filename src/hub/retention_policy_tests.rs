use super::{Member, Policy, Session};
use crate::{Change, File, Repo, Rule, retention::Scope};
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

fn reader_policy(leaf: &str) -> Policy {
    Policy {
        rule: Rule::nonempty("check"),
        members: [(
            "reader".into(),
            Member {
                leaves: vec![leaf.into()],
                grants: vec!["read".into()],
            },
        )]
        .into(),
    }
}

#[test]
fn dropping_session_never_makes_retention_local_even_after_rotation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let path = root.join("hub");
    let admin = Repo::init(&path)?;
    let connection = Repo::open(&path)?;
    let device = Repo::init_offline(root.join("device"))?;
    let head = admin.tip("main")?.head;
    let leaf = "a".repeat(64);
    admin.set_policy(&reader_policy(&leaf))?;
    drop(Session::open(&connection, &leaf)?);

    let check_bound = |phase: &str| -> Result<()> {
        // A matching archive rules out digest mismatch as the reason for denial.
        let archive = root.join(phase);
        let report = admin.backup(&archive)?;
        let denied = root.join(format!("denied-{phase}"));
        assert!(connection.backup(&denied).is_err());
        assert!(!denied.exists());
        assert!(connection.checkpoint(&denied).is_err());
        assert!(!denied.exists());
        assert!(connection.verify_backup(&archive, &report.digest).is_err());
        assert!(connection.retention_evidence().is_err());
        assert!(connection.inspect_objects().is_err());
        assert!(
            connection
                .offline_inventory(&head, &Scope::Snapshot)
                .is_err()
        );
        assert!(
            device
                .fetch_scope(&connection, &head, &Scope::Snapshot)
                .is_err()
        );
        assert!(
            device
                .pin_offline(&connection, phase, &head, &Scope::Snapshot)
                .is_err()
        );
        admin.verify_backup(&archive, &report.digest)?;
        device.pin_offline(&admin, phase, &head, &Scope::Snapshot)?;
        Ok(())
    };
    check_bound("current")?;
    admin.set_policy(&reader_policy(&"b".repeat(64)))?;
    check_bound("rotated")
}

#[test]
fn offline_restore_cannot_replace_or_reclassify_a_live_hub() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let path = root.join("hub");
    let admin = Repo::init(&path)?;
    let leaf = "a".repeat(64);
    let policy = reader_policy(&leaf);
    admin.set_policy(&policy)?;
    let connection = Repo::open(&path)?;
    let session = Session::open(&connection, &leaf)?;
    let device = Repo::init_offline(root.join("device"))?;
    let archive = root.join("backup");
    let report = device.backup(&archive)?;
    assert!(report.offline);
    assert!(Repo::init_offline(&path).is_err());
    assert!(Repo::restore_backup(&archive, &report.digest, &path).is_err());

    let dest = root.join("restored");
    assert_eq!(
        Repo::restore_backup(&archive, &report.digest, &dest)?,
        report
    );
    let restored = Repo::open(&dest)?;
    let reason = restored.require_source().unwrap_err().to_string();
    let head = restored.tip("main")?.head;
    assert_eq!(
        admin.fetch_index(&restored, &head).unwrap_err().to_string(),
        reason
    );
    assert_eq!(
        restored.set_policy(&policy).unwrap_err().to_string(),
        reason
    );
    assert_eq!(
        Session::open(&restored, &leaf).err().unwrap().to_string(),
        reason
    );
    assert!(session.current(&restored).is_err());
    restored.verify_backup(&archive, &report.digest)?;

    session.current(&connection)?;
    let reopened = Repo::open(&path)?;
    assert_eq!(reopened.actor, admin.actor);
    Session::open(&reopened, &leaf)?.current(&reopened)?;
    Ok(())
}
