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
