use super::*;
use crate::{Change, File, Rule};
use std::path::Path;

fn policy() -> Policy {
    Policy {
        rule: Rule::nonempty("check"),
        members: [
            ("a", 'a', vec!["read", "submit", "answer"]),
            ("b", 'b', vec!["read", "submit"]),
            ("op", 'c', vec!["read", "verify"]),
            ("pub", 'd', vec!["adopt"]),
            ("reader", 'e', vec!["read"]),
        ]
        .into_iter()
        .map(|(name, leaf, grants)| {
            (
                name.into(),
                Member {
                    leaves: vec![leaf.to_string().repeat(64)],
                    grants: grants.into_iter().map(String::from).collect(),
                },
            )
        })
        .collect(),
    }
}
fn call(path: &Path, leaf: char, body: Value) -> Result<Value> {
    let repo = Repo::open(path)?;
    let session = Session::open(&repo, &leaf.to_string().repeat(64))?;
    repo.hub(&session, body)
}
fn input(r: &Repo) -> Result<Id> {
    let file = File::plain(b"ok".to_vec());
    let plan = r.confirm("work", vec![Change::Put("check".into(), file.clone())])?;
    Ok(r.record(&plan, &[], "test", "seed", |_| Ok(file.clone()))?
        .head)
}

#[test]
fn unowned_rows_stay_local_and_repeat_requests_cannot_change_payload() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let head = input(&r)?;
    let legacy = "hub/a/legacy";
    r.submit("main", &head, legacy, &[])?;
    r.set_policy(&policy())?;
    let rpc = |leaf, body| call(&path, leaf, body);
    let submit = |request: &str| json!({"op":"submit","head":head,"request":request});
    assert!(rpc('a', submit("legacy")).is_err());
    assert!(rpc('a', json!({"op":"status","request":"legacy"})).is_err());
    assert!(rpc('a', submit("hub/b/name")).is_err());
    assert!(rpc('e', submit("job")).is_err());
    let receipt = rpc('a', submit("job"))?;
    assert_eq!(receipt, rpc('a', submit("job"))?);
    assert_eq!(receipt["submission"]["request"], "hub/a/job");
    assert!(rpc('b', json!({"op":"status","request":"job"}))?.is_null());
    let mut altered = submit("job");
    altered["after"] = json!(["hub/b/not-yet"]);
    assert!(rpc('a', altered).is_err());
    let pending = rpc('c', json!({"op":"prepare","limit":16}))?;
    assert_eq!(pending["included"], json!(["hub/a/job"]));
    assert_eq!(
        rpc('b', submit("job"))?["submission"]["request"],
        "hub/b/job"
    );
    assert!(r.status("main", legacy)?.unwrap().adopted.is_none());
    Ok(())
}

#[test]
fn only_current_service_success_can_publish_and_same_request_is_atomic() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let head = input(&r)?;
    let initial = r.tip("main")?;
    let mut settings = policy();
    r.set_policy(&settings)?;
    let rpc = |leaf, body| call(&path, leaf, body);
    rpc('a', json!({"op":"submit","head":head,"request":"job"}))?;
    let prepare = json!({"op":"prepare","limit":1});
    let candidate = rpc('c', prepare.clone())?["candidate"].clone();
    let check = json!({"op":"check","candidate":candidate});
    let mut command = check.clone();
    command["command"] = json!(["/usr/bin/true"]);
    assert!(rpc('c', command).is_err());
    assert!(rpc('a', check.clone()).is_err());
    assert!(rpc('d', check.clone()).is_err());
    let publish = |proof: Value| json!({"op":"publish","proof":proof,"request":"publish"});
    let local = r.verify_rule(candidate.as_str().unwrap(), &settings.rule, None)?;
    assert!(rpc('d', publish(json!(local.proof))).is_err());
    let first = rpc('c', check.clone())?;
    let stale = publish(first["proof"].clone());
    assert!(rpc('a', stale.clone()).is_err());
    assert!(rpc('c', stale.clone()).is_err());
    let old = Repo::open(&path)?;
    let session = Session::open(&old, &"d".repeat(64))?;
    settings.members.get_mut("a").unwrap().grants = vec!["read".into()];
    r.set_policy(&settings)?;
    assert!(old.hub(&session, stale.clone()).is_err());
    assert!(old.write().is_err());
    assert!(
        rpc('c', prepare.clone())?["included"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    r.set_policy(&policy())?;
    assert!(rpc('d', stale).is_err());
    assert_eq!(r.tip("main")?, initial);
    assert_eq!(rpc('c', prepare)?["candidate"], candidate);
    let new = rpc('c', check)?;
    let valid = publish(new["proof"].clone());
    let tip = rpc('d', valid.clone())?;
    assert_eq!(tip, rpc('d', valid)?);
    assert_eq!(tip["generation"], initial.generation + 1);
    assert_eq!(tip["head"], head);
    assert_eq!(
        rpc('a', json!({"op":"status","request":"job"}))?["adopted"],
        tip
    );
    Ok(())
}

#[test]
fn overtaken_managed_rereads_cannot_retire_a_newer_success() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let head = input(&r)?;
    r.set_policy(&policy())?;
    let rpc = |leaf, body| call(&path, leaf, body);
    rpc('a', json!({"op":"submit","head":head,"request":"job"}))?;
    let batch = rpc('c', json!({"op":"prepare","limit":1}))?;
    let id = batch["candidate"].as_str().unwrap();
    let check = json!({"op":"check","candidate":id});
    let old = rpc('c', check.clone())?;
    let op = Session::open(&r, &"c".repeat(64))?;
    let pending = r.start_check(id)?;
    let fresh = rpc('c', check)?;
    let saved = r.candidate(id)?;
    assert!(r.db.remove_object(id)?);
    assert!(r.check_candidate(&op, id, pending).is_err());
    for action in ["retry", "reuse"] {
        let err = r
            .proof_evidence(Some(&op), action, old["proof"].as_str().unwrap())
            .unwrap_err();
        assert!(!err.is::<crate::gap::Need>());
    }
    assert_eq!(r.save_candidate(&saved)?, id);
    r.require_intact_attempt(id, pending + 1)?;
    let tip = rpc(
        'd',
        json!({"op":"publish","proof":fresh["proof"],"request":"new"}),
    )?;
    assert_eq!(tip["head"], head);
    Ok(())
}

#[test]
fn managed_start_scopes_only_an_unbound_legacy_gap() -> Result<()> {
    for (marker, expected) in [(None, 1), (Some(0), 0), (Some(1), 1)] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hub");
        let r = Repo::init(&path)?;
        let head = input(&r)?;
        let settings = policy();
        r.set_policy(&settings)?;
        call(
            &path,
            'a',
            json!({"op":"submit","head":head,"request":"job"}),
        )?;
        let batch = call(&path, 'c', json!({"op":"prepare","limit":1}))?;
        let id = batch["candidate"].as_str().unwrap();
        let old = r.verify_rule(id, &settings.rule, None)?.proof;
        let (proof, _, generation, _) = r.db.required::<HubAttempt>("hub_attempts", &[id])?;
        r.db.put("hub_attempts", &[id], &(proof, marker, generation, true))?;
        if marker.is_none() {
            assert!(r.adopt(&old, "local").is_err());
        }
        // Observe the committed boundary from a second connection, before
        // evaluation or proof registration can replace the marker.
        let managed = Repo::open(&path)?;
        let _session = Session::open(&managed, &"c".repeat(64))?;
        assert_eq!(managed.start_check(id)?, 2);
        let (proof, retired, _, incomplete) = r.db.required::<HubAttempt>("hub_attempts", &[id])?;
        assert!(incomplete && proof.is_none());
        assert_eq!(retired, Some(expected));
        assert!(r.adopt(&old, "local").is_err());
        r.require_intact_attempt(id, 2)?;
    }
    Ok(())
}

#[test]
fn invalidated_same_attempt_cannot_register_or_adopt_until_next_attempt() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let head = input(&r)?;
    let settings = policy();
    r.set_policy(&settings)?;
    let rpc = |leaf, body| call(&path, leaf, body);
    rpc('a', json!({"op":"submit","head":head,"request":"job"}))?;
    let prepare = json!({"op":"prepare","limit":1});
    let cid = rpc('c', prepare.clone())?["candidate"]
        .as_str()
        .unwrap()
        .to_owned();
    let saved = r.verify_rule(&cid, &settings.rule, None)?.proof;
    let raw = r.get("candidate", &cid)?;
    assert!(r.db.remove_object(&cid)?);
    assert!(rpc('c', json!({"op":"check","candidate":cid})).is_err());
    r.db.replace_object(&cid, "candidate", &raw)?;
    assert!(r.require_intact_attempt(&cid, 1).is_err());
    assert!(r.adopt(&saved, "local").is_err());
    let operator = Session::open(&r, &"c".repeat(64))?;
    let tx = r.write()?;
    assert!(
        r.register_proof(&tx, &cid, &saved, 1, r.tip("main")?.generation, &operator)
            .is_err()
    );
    tx.rollback()?;
    // Also verify local save fences if an in-flight attempt N is marked incomplete
    // without mutating objects (integrity_epoch unchanged).
    let (proof, _, generation, _) = r.db.required::<HubAttempt>("hub_attempts", &[&cid])?;
    r.db.put(
        "hub_attempts",
        &[&cid],
        &(proof, Some(3_i64), generation, true),
    )?;
    assert!(r.verify_rule(&cid, &settings.rule, None).is_err());
    assert!(
        r.verify(&cid, &["check".into()], &["/usr/bin/true".into()])
            .is_err()
    );
    let fresh = r.verify_managed(&operator, &cid, Some(&saved))?;
    assert!(!fresh.reused);
    assert_ne!(fresh.proof, saved);
    let tip = rpc(
        'd',
        json!({"op":"publish","proof":fresh.proof,"request":"publish"}),
    )?;
    assert_eq!(tip["head"], head);
    Ok(())
}

#[test]
fn prepare_defers_only_current_managed_rejections_and_select_still_retries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let head = input(&r)?;
    let mut settings = policy();
    settings.rule = Rule::nonempty("missing");
    r.set_policy(&settings)?;
    let rpc = |leaf, body| call(&path, leaf, body);
    rpc('a', json!({"op":"submit","head":head,"request":"job"}))?;
    let prepare = json!({"op":"prepare","limit":1});
    let candidate = rpc('c', prepare.clone())?["candidate"].clone();
    assert!(
        r.verify_rule(candidate.as_str().unwrap(), &settings.rule, None)
            .is_err()
    );
    assert_eq!(rpc('c', prepare.clone())?["candidate"], candidate);
    let check = json!({"op":"check","candidate":candidate});
    assert!(rpc('c', check.clone()).is_err());
    let skipped = rpc('c', prepare.clone())?;
    assert!(skipped["candidate"].is_null());
    assert_eq!(skipped["deferred"], json!(["hub/a/job"]));
    assert_eq!(
        rpc('c', json!({"op":"select","receipt":"hub/a/job"}))?["candidate"],
        candidate
    );
    assert!(rpc('c', check.clone()).is_err());
    r.set_policy(&policy())?;
    assert_eq!(rpc('c', prepare)?["candidate"], candidate);
    rpc('c', check)?;
    Ok(())
}

#[test]
fn settle_replays_exact_receipt_without_evidence_after_another_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let head = input(&r)?;
    let mut settings = policy();
    settings
        .members
        .get_mut("op")
        .unwrap()
        .grants
        .push("adopt".into());
    r.set_policy(&settings)?;
    let rpc = |leaf, body| call(&path, leaf, body);
    for request in ["one", "two"] {
        rpc('a', json!({"op":"submit","head":head,"request":request}))?;
    }
    let settle = |receipt, request| json!({"op":"settle","receipt":receipt,"request":request});
    let first = settle("hub/a/one", "land");
    let mut reply = rpc('c', first.clone())?;
    assert_eq!(reply["replay"], false);
    let proof = reply["proof"].as_str().unwrap();
    let candidate = r.verification(proof)?.candidate;
    assert!(r.db.remove_object(proof)?);
    assert!(r.db.remove_object(&candidate)?);
    let next = rpc('c', settle("hub/a/two", "later"))?;
    assert_ne!(reply["adopted"], next["adopted"]);
    reply["replay"] = json!(true);
    assert_eq!(rpc('c', first)?, reply);
    assert!(rpc('c', settle("hub/a/two", "land")).is_err());
    assert_eq!(json!(r.tip("main")?), next["adopted"]);
    Ok(())
}
