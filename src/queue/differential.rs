//! Compare managed selection with explicit receipt schedules and full walks.
use super::*;
use crate::{
    Change, File, Rule,
    gap::Need,
    hub::{Member, Policy, Session},
    store::NODE,
};
use serde_json::{Value, json};
use std::path::Path;

fn policy() -> Policy {
    Policy {
        rule: Rule::nonempty("check"),
        members: [
            ("a", vec!["read", "submit", "answer"]),
            ("b", vec!["read", "submit"]),
            ("c", vec!["read", "verify", "adopt"]),
        ]
        .into_iter()
        .map(|(name, grants)| {
            (
                name.into(),
                Member {
                    leaves: vec![name.repeat(64)],
                    grants: grants.into_iter().map(String::from).collect(),
                },
            )
        })
        .collect(),
    }
}

fn call(path: &Path, peer: &str, body: Value) -> Result<Value> {
    let r = Repo::open(path)?;
    let s = Session::open(&r, &peer.repeat(64))?;
    r.hub(&s, body)
}

fn put(r: &Repo, task: &str, path: &str, key: &str) -> Result<Id> {
    let file = File::plain(key.as_bytes().to_vec());
    let edits = vec![Change::Put(path.into(), file.clone())];
    Ok(
        r.record_fast(task, &r.tip(task)?, edits, key, key, |_| Ok(file.clone()))?
            .head,
    )
}

// Specify eligibility and order by hand instead of repeating the SQL join,
// grants filter or greedy dependency loop in the reference implementation.
use Step::*;
enum Step {
    Compare(&'static str),
    Wait(&'static str, &'static str),
    Defer(&'static str),
}

fn full(r: &Repo, steps: &[Step]) -> Result<Batch> {
    let expected = r.tip("main")?;
    let mut head = expected.head.clone();
    let mut chosen = Vec::new();
    let mut last_base = String::new();
    let mut batch = Batch::default();
    for step in steps {
        let key = match *step {
            Wait(key, dep) => {
                batch.waiting.insert(key.into(), vec![dep.into()]);
                continue;
            }
            Defer(key) => {
                batch.deferred.push(key.into());
                continue;
            }
            Compare(key) => key,
        };
        let item = r.status("main", key)?.unwrap().submission;
        let locate = |e| r.comparison_failure(e, None);
        let (base, next, paths) = match r
            .combine("main", &head, &item.source, true)
            .map_err(locate)?
        {
            Combination::Ready(base, next) => (base, next, vec![]),
            Combination::NoBase(issue) => {
                batch.conflicts.insert(key.into(), issue.reason().into());
                continue;
            }
            Combination::Blocked(plan, automatic) => {
                let base = plan.base.clone();
                let reason = plan.reason(&head, &item.source);
                let ticket = Ticket {
                    target: "main".into(),
                    expected: expected.clone(),
                    left: head.clone(),
                    prefix: chosen.clone(),
                    item: item.clone(),
                    plan,
                };
                match r.review(ticket, &automatic).map_err(locate)? {
                    Review::Pending(conflict) => {
                        batch.conflicts.insert(key.into(), reason);
                        batch.details.insert(key.into(), conflict);
                        continue;
                    }
                    Review::Reused(next, paths) => {
                        batch.reused.push(key.into());
                        (base, next, paths)
                    }
                }
            }
        };
        head = next;
        if !batch.reused.is_empty() {
            batch.answer_stages.push(AnswerStage {
                request: key.into(),
                head: head.clone(),
                paths,
            });
        }
        batch.included.push(key.into());
        chosen.push(item);
        last_base = base;
    }
    if let Some(last) = chosen.last() {
        batch.candidate = Some(r.save_candidate(&Candidate {
            target: "main".into(),
            expected,
            source: last.source.clone(),
            base: last_base,
            head,
            submissions: chosen,
        })?);
    }
    Ok(batch)
}

fn compare(r: &Repo, s: &Session, limit: usize, steps: &[Step]) -> Result<Batch> {
    // Snapshot before prepare can create a ticket, answer merge or candidate.
    // Dropping the table alone would still allow new ordinary-ID shortcuts.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("oracle");
    r.db.execute("VACUUM INTO ?", [path.to_str().unwrap()])?;
    let oracle = Repo::open(path)?;
    let _session = Session::open(&oracle, &"c".repeat(64))?;
    oracle
        .db
        .execute_batch("DROP TABLE IF EXISTS decision_file_v2; UPDATE object_bound SET n=65537;")?;
    let expected = full(&oracle, steps);
    let wire = r.hub(s, json!({"op":"prepare","limit":limit}));
    // Prepare redacts ticket details and never serializes the answer stages.
    let actual = r.managed_batch(s, limit);
    let mut expected = match expected {
        Ok(batch) => batch,
        Err(error) => {
            let failure = wire.unwrap_err();
            for result in [&failure, &actual.unwrap_err()] {
                assert_eq!(
                    json!(result.downcast_ref::<Need>()),
                    json!(error.downcast_ref::<Need>())
                );
                assert_eq!(format!("{result:#}"), format!("{error:#}"));
            }
            return Err(failure);
        }
    };
    let actual = actual?;
    assert_eq!(json!(actual), json!(expected));
    assert_eq!(json!(actual.answer_stages), json!(expected.answer_stages));
    if let Some(id) = &expected.candidate {
        assert_eq!(r.candidate(id)?, oracle.candidate(id)?);
    }
    expected.details.clear();
    assert_eq!(wire?, json!(expected));
    Ok(actual)
}

#[test]
fn dependency_arrival_revocation_and_publication_match_full_selection() -> Result<()> {
    const FIRST: &str = "hub/b/first";
    const NEXT: &str = "hub/a/next";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let admin = Repo::init(&path)?;
    let first = put(&admin, "work", "check", "first")?;
    let next = put(&admin, "work", "extra", "next")?;
    admin.submit("main", &first, "hub/a/local", &[])?;
    admin.set_policy(&policy())?;
    let rpc = |peer, body| call(&path, peer, body);
    rpc(
        "a",
        json!({"op":"submit","request":"next","head":next,"after":[FIRST]}),
    )?;
    let prepare = |limit, steps: &[Step]| {
        let r = Repo::open(&path)?;
        let s = Session::open(&r, &"c".repeat(64))?;
        compare(&r, &s, limit, steps)
    };
    prepare(2, &[Wait(NEXT, FIRST)])?;
    rpc("b", json!({"op":"submit","request":"first","head":first}))?;
    let single = prepare(1, &[Compare(FIRST), Defer(NEXT)])?;
    let prior = rpc("c", json!({"op":"check","candidate":single.candidate}))?;
    let both = prepare(2, &[Compare(FIRST), Compare(NEXT)])?;
    assert_eq!(both.included, [FIRST, NEXT]);

    let mut revoked = policy();
    revoked.members.get_mut("b").unwrap().grants = vec!["read".into()];
    admin.set_policy(&revoked)?;
    prepare(2, &[Wait(NEXT, FIRST)])?;
    admin.set_policy(&policy())?;
    let restored = prepare(2, &[Compare(FIRST), Compare(NEXT)])?;
    assert_eq!(restored.candidate, both.candidate);
    // Same check bytes and identity, but the prior belongs to an old revision.
    let check = rpc(
        "c",
        json!({"op":"check","candidate":restored.candidate,"prior":prior["proof"]}),
    )?;
    assert_eq!(check["reused"], false);
    rpc("c", json!({"op":"settle","receipt":FIRST,"request":"land"}))?;
    assert_eq!(prepare(2, &[Compare(NEXT)])?.included, [NEXT]);
    Ok(())
}

#[test]
fn missing_merge_side_node_matches_full_walk_location() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let admin = Repo::init(&path)?;
    let base = put(&admin, "work", "check", "base")?;
    admin.branch("other", &base)?;
    let left = put(&admin, "work", "check", "left")?;
    let right = put(&admin, "other", "check", "right")?;
    admin.set_policy(&policy())?;
    call(
        &path,
        "b",
        json!({"op":"submit","request":"left","head":left}),
    )?;
    call(
        &path,
        "a",
        json!({"op":"submit","request":"right","head":right}),
    )?;
    let r = Repo::open(&path)?;
    let s = Session::open(&r, &"c".repeat(64))?;
    // The first receipt fast-forwards; the second compares base, left and right.
    let steps = [Compare("hub/b/left"), Compare("hub/a/right")];
    for version in [&left, &right] {
        let root = admin.node(&admin.commit(version)?.snapshot)?;
        let id = &root.children[&b'c'];
        let data = admin.get(NODE, id)?;
        admin.db.execute("DELETE FROM objects WHERE id=?", [id])?;
        let error = compare(&r, &s, 2, &steps).unwrap_err();
        assert_eq!(
            json!(error.downcast_ref::<Need>().unwrap()),
            json!({
                "operation": "compare", "boundary": version, "kind": "node",
                "object": id, "version": version, "prefix": "c"
            })
        );
        assert_eq!(admin.put(NODE, &data)?, *id);
    }
    Ok(())
}

#[test]
fn warm_decision_restart_damage_and_answer_invalidation_match_full_walks() -> Result<()> {
    const RIGHT: &str = "hub/a/right";
    const TAIL: &str = "hub/b/tail";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let admin = Repo::init(&path)?;
    let birth = put(&admin, "work", "check", "birth")?;
    let base = put(&admin, "work", "check", "base")?;
    admin.branch("other", &base)?;
    let left = put(&admin, "work", "check", "left")?;
    let right = put(&admin, "other", "check", "right")?;
    let tail = put(&admin, "work", "extra", "tail")?;
    admin.set_policy(&policy())?;
    let rpc = |peer, body| call(&path, peer, body);
    rpc("b", json!({"op":"submit","request":"left","head":left}))?;
    rpc(
        "c",
        json!({"op":"settle","receipt":"hub/b/left","request":"land"}),
    )?;
    rpc("a", json!({"op":"submit","request":"right","head":right}))?;
    rpc(
        "b",
        json!({"op":"submit","request":"tail","head":tail,"after":[RIGHT]}),
    )?;
    let pending = [Compare(RIGHT), Wait(TAIL, RIGHT)];
    let resolved = [Compare(RIGHT), Compare(TAIL)];
    {
        let r = Repo::open(&path)?;
        let s = Session::open(&r, &"c".repeat(64))?;
        let batch = compare(&r, &s, 2, &pending)?;
        let ticket = &batch.details[RIGHT].id;
        let inspect = rpc("a", json!({"op":"inspect","request":"right"}))?;
        assert_eq!(inspect["conflict"]["id"], json!(ticket));
        let answer = json!({"check":File::plain(b"fixed".to_vec())}).to_string();
        rpc(
            "a",
            json!({"op":"answer","request":"right","ticket":ticket,"answer":answer}),
        )?;
        let batch = compare(&r, &s, 2, &resolved)?;
        assert_eq!(batch.reused, [RIGHT]);
        assert_eq!(batch.answer_stages.len(), 2);
    }
    let r = Repo::open(&path)?;
    let s = Session::open(&r, &"c".repeat(64))?;
    let warm = compare(&r, &s, 2, &resolved)?;
    assert_eq!(warm.reused, [RIGHT]);
    let cached: bool = r.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM decision_file_v2 WHERE version=? AND path='check' AND epoch=?)",
        params![left, r.epoch()?],
        |row| row.get(0),
    )?;
    assert!(cached);
    // A snapshot strictly before the merge base: only identity needs it.
    let old = admin.commit(&birth)?.snapshot;
    let data = admin.get(NODE, &old)?;
    admin.db.execute("DELETE FROM objects WHERE id=?", [&old])?;
    let missing = compare(&r, &s, 2, &resolved).unwrap_err();
    assert!(missing.is::<Need>(), "{missing:#}");
    assert_eq!(admin.put(NODE, &data)?, old);
    assert_eq!(compare(&r, &s, 2, &resolved)?.candidate, warm.candidate);
    admin
        .db
        .execute("UPDATE objects SET data=x'00' WHERE id=?", [&old])?;
    let corrupt = compare(&r, &s, 2, &resolved).unwrap_err();
    assert!(!corrupt.is::<Need>() && corrupt.to_string().contains(&old));
    admin
        .db
        .execute("UPDATE objects SET data=? WHERE id=?", params![data, old])?;

    let mut revoked = policy();
    revoked.members.get_mut("a").unwrap().grants = vec!["read".into(), "submit".into()];
    admin.set_policy(&revoked)?;
    let r = Repo::open(&path)?;
    let s = Session::open(&r, &"c".repeat(64))?;
    let batch = compare(&r, &s, 2, &pending)?;
    assert!(batch.reused.is_empty() && batch.details.contains_key(RIGHT));
    Ok(())
}
