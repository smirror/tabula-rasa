use super::*;
use crate::{Answer, Change};

fn edit(r: &Repo, task: &str, path: &str, value: Option<&str>, executable: bool) -> Result<Id> {
    let tip = r.tip(task)?;
    let op = format!("{task}-{}", tip.generation);
    let file = value.map(|s| File {
        data: s.as_bytes().to_vec(),
        executable,
    });
    let change = match &file {
        Some(f) => Change::Put(path.into(), f.clone()),
        None => Change::Delete(path.into()),
    };
    let next = r.record_fast(task, &tip, vec![change], &op, &op, |_| {
        Ok(file.clone().unwrap())
    })?;
    r.propose("main", &next.head)
}

fn put(r: &Repo, path: &str, value: &str) -> Result<Id> {
    edit(r, "work", path, Some(value), false)
}

#[test]
fn reuse_rechecks_bytes_attributes_identity_and_the_entire_listing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let mut rule = Rule::nonempty("src");
    rule.prefixes.push("config/".into());
    rule.absent.push("disabled".into());
    put(&r, "src", "source")?;
    let a = put(&r, "config/a", "one")?;
    let first = r.verify_rule(&a, &rule, None)?;
    assert!(!first.reused);
    let b = put(&r, "other", "unrelated")?;
    r.take_stats();
    let hit = r.verify_rule(&b, &rule, Some(&first.proof))?;
    assert!(hit.reused);
    assert_eq!(r.take_stats().blob_bytes_read, 9);
    assert_ne!(hit.proof, first.proof);
    let proof = r.verification(&hit.proof)?;
    assert_eq!(proof.candidate, b);
    assert_eq!(proof.snapshot, r.commit(&r.candidate(&b)?.head)?.snapshot);
    assert_eq!(proof.inputs, ["config/a", "src"]);
    assert_eq!(proof.absent, rule.absent);

    let mut prior = hit.proof;
    for id in [
        put(&r, "src", "edit")?,
        put(&r, "config/a", "two")?,
        edit(&r, "work", "config/a", Some("two"), true)?,
        put(&r, "config/b", "new")?,
    ] {
        let result = r.verify_rule(&id, &rule, Some(&prior))?;
        assert!(!result.reused);
        prior = result.proof;
    }
    edit(&r, "work", "src", None, false)?;
    let recreated = put(&r, "src", "edit")?;
    let fresh = r.verify_rule(&recreated, &rule, Some(&prior))?;
    assert_eq!(
        r.verification(&prior)?.snapshot,
        r.verification(&fresh.proof)?.snapshot
    );
    assert!(!fresh.reused);
    let disabled = put(&r, "disabled", "yes")?;
    assert!(r.verify_rule(&disabled, &rule, Some(&fresh.proof)).is_err());
    edit(&r, "work", "disabled", None, false)?;
    let empty = put(&r, "config/c", "")?;
    assert!(r.verify_rule(&empty, &rule, Some(&fresh.proof)).is_err());
    Ok(())
}

#[test]
fn policy_environment_engine_and_command_are_not_interchangeable() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let rule = Rule::nonempty("x");
    let mut unknown = serde_json::to_value(&rule)?;
    unknown["command"] = serde_json::json!(["not-a-rule"]);
    assert!(serde_json::from_value::<Rule>(unknown).is_err());
    let old = r.verify_rule(&put(&r, "x", "data")?, &rule, None)?.proof;
    assert!(r.proof_matches_rule(&old, &rule)?);
    for changed in [
        Rule {
            version: "2".into(),
            ..rule.clone()
        },
        Rule {
            environment: "other".into(),
            ..rule.clone()
        },
        Rule {
            prefixes: vec!["empty/".into()],
            ..rule.clone()
        },
    ] {
        assert!(!r.proof_matches_rule(&old, &changed)?);
        let id = put(&r, "outside", "new")?;
        assert!(!r.verify_rule(&id, &changed, Some(&old))?.reused);
    }
    // Give a simulated command proof even the very same policy and evidence
    // arguments. Neither it nor another engine version can grant a hit.
    for program in ["tabula:closed:v1", "\0tabula:closed:v2"] {
        let mut other = r.verification(&old)?;
        other.command[0] = program.into();
        let prior = r.put_json(VERIFIED, &other)?;
        assert!(!r.proof_matches_rule(&prior, &rule)?);
        let id = put(&r, "outside", "again")?;
        assert!(!r.verify_rule(&id, &rule, Some(&prior))?.reused);
    }
    Ok(())
}

#[test]
fn unreadable_candidate_retires_only_the_observed_attempt() -> Result<()> {
    for mode in ["rule", "command", "adopt", "reuse", "retry"] {
        for corrupt in [false, true] {
            let tmp = tempfile::tempdir()?;
            let r = Repo::init(tmp.path().join("db"))?;
            let rule = Rule::nonempty("x");
            let a = put(&r, "x", "data")?;
            let old = r.verify_rule(&a, &rule, None)?.proof;
            let b = put(&r, "other", "a")?;
            let data = r.get("candidate", &a)?;
            if corrupt {
                r.db.replace_object(&a, "candidate", &[0])?;
            } else {
                assert!(r.db.remove_object(&a)?);
            }
            match mode {
                "rule" => assert!(r.verify_rule(&a, &rule, None).is_err()),
                "command" => assert!(
                    r.verify(&a, &["x".into()], &["/usr/bin/true".into()])
                        .is_err()
                ),
                "adopt" => assert!(r.adopt(&old, "publish").is_err()),
                "retry" => assert!(r.retry_batch(&old).is_err()),
                _ => assert!(!r.verify_rule(&b, &rule, Some(&old))?.reused),
            }
            r.check_attempt(&a, 2)?;
            r.db.replace_object(&a, "candidate", &data)?;
            assert!(r.adopt(&old, "publish").is_err());
            let c = put(&r, "other", "b")?;
            assert!(!r.verify_rule(&c, &rule, Some(&old))?.reused);
            let new = r.verify_rule(&a, &rule, None)?.proof;
            r.check_attempt(&a, 3)?;
            r.adopt(&new, "publish")?;
        }
    }
    Ok(())
}

#[test]
fn unavailable_prior_is_a_miss_but_unavailable_current_input_fails() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    let rule = Rule::nonempty("x");
    let a = put(&r, "x", "data")?;
    let old = r.verify_rule(&a, &rule, None)?.proof;
    let b = put(&r, "other", "a")?;
    assert!(!r.verify_rule(&b, &rule, Some("unknown"))?.reused);
    assert!(r.db.remove_object(&a)?);
    let c = put(&r, "other", "b")?;
    let fresh = r.verify_rule(&c, &rule, Some(&old))?;
    assert!(!fresh.reused);
    let d = put(&r, "other", "c")?;
    assert!(r.db.remove_object(&digest(BLOB, b"data"))?);
    assert!(r.verify_rule(&d, &rule, Some(&fresh.proof)).is_err());
    Ok(())
}

#[test]
fn unavailable_subtree_cannot_prove_absence_or_an_empty_listing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    put(&r, "x", "data")?;
    let a = put(&r, "config/other", "one")?;
    let mut absent = Rule::nonempty("x");
    absent.absent.push("config/new".into());
    let mut listing = Rule::nonempty("x");
    listing.prefixes.push("config/new/".into());
    let first = r.verify_rule(&a, &absent, None)?;
    let b = put(&r, "side", "two")?;
    let second = r.verify_rule(&b, &listing, None)?;
    let c = put(&r, "side", "three")?;
    let d = put(&r, "side", "four")?;
    let root = r.node(&r.commit(&r.candidate(&d)?.head)?.snapshot)?;
    assert!(r.db.remove_object(&root.children[&b'c'])?);
    assert!(r.verify_rule(&c, &absent, Some(&first.proof)).is_err());
    assert!(r.verify_rule(&d, &listing, Some(&second.proof)).is_err());
    Ok(())
}

#[test]
fn failure_or_interruption_at_either_end_forces_evaluation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let rule = Rule::nonempty("x");
    let a = put(&r, "x", "data")?;
    let old = r.verify_rule(&a, &rule, None)?.proof;
    let b = put(&r, "other", "a")?;
    let c = put(&r, "other", "b")?;
    let fail = Rule::nonempty("missing");
    assert!(r.verify_rule(&b, &fail, None).is_err());
    r.start_check(&c)?; // interrupted after durable invalidation
    drop(r);
    let r = Repo::open(&db)?;
    for target in [&b, &c] {
        assert!(!r.verify_rule(target, &rule, Some(&old))?.reused);
    }
    let same = r.verify_rule(&a, &rule, Some(&old))?;
    assert!(!same.reused);
    assert!(r.adopt(&old, "publish").is_err());
    assert!(r.verify_rule(&a, &fail, None).is_err());
    assert!(r.adopt(&same.proof, "publish").is_err());
    let d = put(&r, "other", "c")?;
    let checked = r.verify_rule(&d, &rule, Some(&same.proof))?;
    assert!(!checked.reused);
    r.start_check(&d)?;
    let e = put(&r, "other", "d")?;
    assert!(!r.verify_rule(&e, &rule, Some(&checked.proof))?.reused);
    Ok(())
}

#[test]
fn separate_failures_preserve_both_scopes_without_combining_them() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    put(&r, "a", "one")?;
    let id = put(&r, "b", "two")?;
    for path in ["a", "b"] {
        let attempt = r.start_check(&id)?;
        r.note_failure(&id, attempt, &[path.into()], &[])?;
    }
    let mut both = Answer::new();
    for path in ["a", "b"] {
        let answer = Answer::from([(path.into(), None)]);
        r.correct(&id, &answer)?;
        both.extend(answer);
    }
    assert!(r.correct(&id, &both).is_err());
    Ok(())
}

#[test]
fn individually_good_submissions_can_fail_together_and_be_corrected() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    put(&r, "a", "off")?;
    put(&r, "b", "off")?;
    r.branch("right", &r.tip("work")?.head)?;
    let left = put(&r, "a", "on")?;
    let right = edit(&r, "right", "b", Some("on"), false)?;
    let mut rule = Rule::nonempty("a");
    rule.forbid_pair = Some([("a".into(), "on".into()), ("b".into(), "on".into())]);
    let old = r.verify_rule(&left, &rule, None)?;
    r.verify_rule(&right, &rule, None)?;
    for (request, id) in [("left", left), ("right", right)] {
        r.submit("main", &r.candidate(&id)?.head, request, &[])?;
    }
    let combined = r.batch("main", 2)?.candidate.unwrap();
    let err = r
        .verify_rule(&combined, &rule, Some(&old.proof))
        .unwrap_err();
    assert!(format!("{err:#}").contains("forbidden combination"));
    let answer = |path: &str| Answer::from([(path.into(), Some(File::plain(b"off".to_vec())))]);
    assert!(r.correct(&combined, &answer("outside")).is_err());
    let fixed = r.correct(&combined, &answer("b"))?;
    let checked = r.verify_rule(&fixed, &rule, None)?;
    let tip = r.adopt(&checked.proof, "publish")?;
    assert_eq!(tip.head, r.candidate(&fixed)?.head);
    Ok(())
}
