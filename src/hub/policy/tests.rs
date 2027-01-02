use super::*;
use crate::store::digest;

fn leaf(label: &str) -> String {
    digest("peer", label.as_bytes())
}

fn policy() -> Policy {
    Policy {
        rule: Rule::nonempty("src"),
        members: BTreeMap::from([
            (
                "alice".into(),
                Member {
                    leaves: vec![leaf("a")],
                    grants: vec!["submit".into()],
                },
            ),
            (
                "ops".into(),
                Member {
                    leaves: vec![leaf("o")],
                    grants: vec!["read".into(), "verify".into()],
                },
            ),
        ]),
    }
}

#[test]
fn offline_repo_rejects_sessions_and_policy_before_binding() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init_offline(tmp.path().join("offline"))?;
    let reason = repo.require_source().unwrap_err().to_string();
    let err = Session::open(&repo, &leaf("a")).err().unwrap();
    assert_eq!(err.to_string(), reason);
    assert!(repo.session().is_none());
    assert_eq!(repo.set_policy(&policy()).unwrap_err().to_string(), reason);
    assert!(repo.session().is_none());
    Ok(())
}

#[test]
fn terminal_and_unmanaged_legacy_stores_cannot_be_promoted() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("worker");
    drop(Repo::init_terminal(&path)?);
    let worker = Repo::open(&path)?;
    assert!(!worker.tracks_delivery()?);
    assert!(worker.set_policy(&policy()).is_err());
    assert!(!worker.db.contains("hub_policy", &["main"])?);
    assert!(
        worker
            .db
            .scan::<Option<String>>("hub_deliveries", &[])?
            .is_empty()
    );

    let legacy = Repo::init(tmp.path().join("legacy"))?;
    legacy.db.put("meta", &["delivery"], &false)?;
    assert!(legacy.set_policy(&policy()).is_err());
    assert!(!legacy.tracks_delivery()?);
    Ok(())
}

#[test]
fn legacy_hub_can_revoke_without_inventing_attribution() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("hub");
    let admin = Repo::init(&path)?;
    assert!(admin.tracks_delivery()?);
    let first = admin.set_policy(&policy())?;
    admin.db.put("meta", &["delivery"], &false)?;
    let mut changed = policy();
    changed.members.remove("alice");
    let reopened = Repo::open(&path)?;
    assert_eq!(reopened.set_policy(&changed)?, first + 1);
    assert!(!reopened.tracks_delivery()?);
    assert!(Session::open(&reopened, &leaf("a")).is_err());
    Ok(())
}

#[test]
fn one_identity_per_connection_and_no_implicit_grants() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let admin = Repo::init(&path)?;
    let mut p = policy();
    p.members.insert(
        "retired".into(),
        Member {
            leaves: vec![],
            grants: vec!["submit".into()],
        },
    );
    admin.set_policy(&p)?;
    let a = Repo::open(&path)?;
    let o = Repo::open(&path)?;
    assert!(Session::open(&a, &leaf("unknown")).is_err());
    let alice = Session::open(&a, &leaf("a"))?;
    let ops = Session::open(&o, &leaf("o"))?;
    assert!(Session::open(&a, &leaf("o")).is_err());
    assert!(Session::open(&a, &leaf("a")).is_err());
    assert!(alice.current(&o).is_err());
    assert!(a.set_policy(&p).is_err());
    alice.current(&a)?;
    alice.require("submit")?;
    assert!(alice.require("read").is_err());
    assert!(alice.require("answer").is_err());
    assert!(!alice.allows("retired", "submit"));
    assert!(!alice.allows("unknown", "submit"));
    ops.require("read")?;
    ops.require("verify")?;
    assert!(ops.require("adopt").is_err());
    assert_eq!(alice.key("task-1")?, "hub/alice/task-1");
    assert_eq!(ops.key("task-1")?, "hub/ops/task-1");
    assert!(alice.key("hub/ops/task-1").is_err());
    Ok(())
}

#[test]
fn identical_peers_cannot_swap_handles_or_change_the_bound_grants() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let a = Repo::init(&path)?;
    a.set_policy(&policy())?;
    let b = Repo::open(&path)?;
    let mut alice = Session::open(&a, &leaf("a"))?;
    let other = Session::open(&b, &leaf("a"))?;
    assert!(alice.current(&b).is_err());
    assert!(other.current(&a).is_err());
    let member = alice.policy.members.get_mut("alice").unwrap();
    member.grants.push("read".into());
    assert!(alice.require("read").is_err());
    assert!(alice.current(&a).is_err());
    drop(alice);
    assert!(Session::open(&a, &leaf("o")).is_err());
    assert!(a.set_policy(&policy()).is_err());
    other.current(&b)?;
    Ok(())
}

#[test]
fn rotation_revokes_access_but_preserves_owner_and_request_namespace() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let admin = Repo::init(&path)?;
    let mut p = policy();
    let first = admin.set_policy(&p)?;
    let a = Repo::open(&path)?;
    let before = Session::open(&a, &leaf("a"))?;
    p.members.get_mut("alice").unwrap().leaves = vec![leaf("new")];
    let second = admin.set_policy(&p)?;
    assert!(second > first);
    assert!(before.current(&a).is_err());
    assert!(a.write().is_err());
    let state = admin.db.state_digest()?;
    assert!(a.put("blob", b"late checkpoint").is_err());
    assert!(a.put("candidate", b"late candidate").is_err());
    assert_eq!(admin.db.state_digest()?, state);
    assert!(Session::open(&a, &leaf("new")).is_err());
    drop(admin);
    let admin = Repo::open(&path)?;
    let b = Repo::open(&path)?;
    assert!(Session::open(&b, &leaf("a")).is_err());
    let after = Session::open(&b, &leaf("new"))?;
    assert_eq!(after.key("task")?, before.key("task")?);
    p.members.get_mut("ops").unwrap().leaves.push(leaf("a"));
    assert!(admin.set_policy(&p).is_err());
    after.current(&b)?;
    b.write()?.commit()?;
    Ok(())
}

#[test]
fn identical_and_reverted_policies_never_restore_a_session() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let admin = Repo::init(&path)?;
    let first = admin.set_policy(&policy())?;
    let repo = Repo::open(&path)?;
    let session = Session::open(&repo, &leaf("a"))?;
    let same = admin.set_policy(&policy())?;
    assert!(same > first);
    assert!(repo.write().is_err());
    let mut changed = policy();
    changed.rule.version = "2".into();
    let next = admin.set_policy(&changed)?;
    assert!(next > same);
    assert!(Repo::open(&path)?.set_policy(&policy())? > next);
    assert!(session.current(&repo).is_err());
    assert!(repo.write().is_err());
    Ok(())
}

#[test]
fn reject_ambiguous_or_unsupported_policy_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let admin = Repo::init(tmp.path().join("db"))?;
    for author in ["submit", "answer"] {
        for operator in ["verify", "adopt"] {
            let mut p = policy();
            p.members.get_mut("alice").unwrap().grants = vec![author.into(), operator.into()];
            assert!(admin.set_policy(&p).is_err());
        }
    }
    for bad in [
        leaf("o"),
        leaf("a").to_uppercase(),
        "g".repeat(64),
        "a".repeat(63),
    ] {
        let mut p = policy();
        p.members.get_mut("alice").unwrap().leaves = vec![bad];
        assert!(admin.set_policy(&p).is_err());
    }
    let mut p = policy();
    p.members
        .get_mut("alice")
        .unwrap()
        .grants
        .push("admin".into());
    assert!(admin.set_policy(&p).is_err());
    let mut value = serde_json::to_value(policy())?;
    value["target"] = "other".into();
    assert!(serde_json::from_value::<Policy>(value).is_err());
    let mut value = serde_json::to_value(policy())?;
    value["members"]["alice"]["admin"] = true.into();
    assert!(serde_json::from_value::<Policy>(value).is_err());
    short(&"x".repeat(64))?;
    for name in [
        "",
        ".",
        "..",
        ".git",
        ".tabula",
        "a/b",
        "A",
        "é",
        &"x".repeat(65),
    ] {
        assert!(short(name).is_err());
    }
    Ok(())
}
