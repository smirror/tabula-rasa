use anyhow::Result;
use tabula_rasa::{Repo, Rule};

#[test]
fn restored_proof_cannot_publish_or_skip_evaluation() -> Result<()> {
    for mode in ["adopt", "reuse", "retry", "legacy-read", "legacy-unbound"] {
        for corrupt in [false, true] {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("repo");
            let r = Repo::init(&path)?;

            let head = r.tip("main")?.head;
            let candidate = r.propose("main", &head)?;
            let other = r.propose("work", &head)?;
            let mut rule = Rule::nonempty("x");
            rule.required.clear();
            rule.absent.push("x".into());
            let old = r.verify_rule(&candidate, &rule, None)?.proof;
            if mode.starts_with("legacy") {
                assert!(r.db.delete("proof_attempts", &[&old])?);
                if mode == "legacy-read" {
                    assert_eq!(r.verification(&old)?.attempt, 1);
                }
            }
            let (kind, data) = r.db.object(&old)?.unwrap();
            assert_eq!(kind, "verified");
            if corrupt {
                r.db.replace_object(&old, &kind, &[0])?;
            } else {
                assert!(r.db.remove_object(&old)?);
            }
            match mode {
                "adopt" => assert!(r.adopt(&old, "publish").is_err()),
                "reuse" => assert!(!r.verify_rule(&other, &rule, Some(&old))?.reused),
                _ => assert!(r.retry_or_batch(&old).is_err()),
            }
            let attempt = |r: &Repo| r.db.required::<i64>("check_attempts", &[&candidate]);
            assert_eq!(attempt(&r)?, if mode == "legacy-unbound" { 1 } else { 2 });
            r.db.replace_object(&old, &kind, &data)?;
            drop(r);
            let r = Repo::open(&path)?;
            r.branch("next", &head)?;
            let next = r.propose("next", &head)?;
            assert!(!r.verify_rule(&next, &rule, Some(&old))?.reused);
            assert!(r.adopt(&old, "publish").is_err());
            assert_eq!(attempt(&r)?, 2);
            let fresh = r.verify_rule(&candidate, &rule, Some(&old))?;
            assert!(!fresh.reused);
            assert!(r.db.remove_object(&old)?);
            assert!(r.adopt(&old, "publish").is_err());
            assert_eq!(attempt(&r)?, 3);
            r.branch("control", &head)?;
            let control = r.propose("control", &head)?;
            assert!(r.verify_rule(&control, &rule, Some(&fresh.proof))?.reused);
            let tip = r.adopt(&fresh.proof, "publish")?;
            assert_eq!(r.adopt(&fresh.proof, "publish")?, tip);
            assert!(r.db.remove_object(&fresh.proof)?);
            assert_eq!(r.adopt(&fresh.proof, "publish")?, tip);
            assert!(r.adopt(&fresh.proof, "new-request").is_err());
            assert_eq!(r.tip("main")?, tip);
        }
    }
    Ok(())
}

#[test]
fn command_success_is_bound_before_its_first_read() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("repo");
    let r = Repo::init(&path)?;
    let candidate = r.propose("main", &r.tip("main")?.head)?;
    let command = ["/usr/bin/true".into()];
    let old = r.verify(&candidate, &[], &command)?;
    assert!(r.db.remove_object(&old)?);

    assert!(r.adopt(&old, "publish").is_err());
    let new = r.verify(&candidate, &[], &command)?;
    assert_eq!(r.verification(&new)?.attempt, 3);
    r.adopt(&new, "publish")?;
    Ok(())
}
