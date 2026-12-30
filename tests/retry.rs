use anyhow::Result;
use std::collections::BTreeSet;
use tabula_rasa::{Change, File, Id, Repo};

fn edit(repo: &Repo, task: &str, path: &str, text: &str, executable: bool) -> Result<Id> {
    let file = File {
        data: text.as_bytes().to_vec(),
        executable,
    };
    let plan = repo.confirm(task, vec![Change::Put(path.into(), file.clone())])?;
    Ok(repo
        .record(&plan, &[], task, task, |_| Ok(file.clone()))?
        .head)
}
fn proof(repo: &Repo, candidate: &str) -> Result<Id> {
    repo.verify(
        candidate,
        &["cfg".into()],
        &["/bin/test".into(), "-s".into(), "cfg".into()],
    )
}
#[test]
fn cli_carries_only_new_proof_across_interruption() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("hub");
    let r = Repo::init(&db)?;
    let base = edit(&r, "work", "cfg", "base", false)?;
    for task in ["destination", "a", "b", "c"] {
        r.branch(task, &base)?;
    }
    let a = edit(&r, "a", "a", "first", false)?;
    for name in ["b", "c"] {
        let h = edit(&r, name, name, "independent", false)?;
        r.submit("destination", &h, name, &[])?;
    }
    let cli = |args: &[&str]| -> Result<serde_json::Value> {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .current_dir(dir.path())
            .output()?;
        anyhow::ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(serde_json::from_slice(&result.stdout)?)
    };
    std::fs::write(
        dir.path().join("rule.json"),
        serde_json::to_vec(&tabula_rasa::Rule::nonempty("cfg"))?,
    )?;
    drop(r);
    let batch = cli(&["ready-batch", "destination"])?;
    let old = cli(&[
        "verify-rule",
        batch["candidate"].as_str().unwrap(),
        "rule.json",
    ])?;
    let stale = old["proof"].as_str().unwrap();
    let r = Repo::open(&db)?;
    r.adopt(&proof(&r, &r.propose("destination", &a)?)?, "first")?;
    drop(r);
    assert!(cli(&["adopt", stale, "stale"]).is_err());
    let retry = cli(&["retry-batch", stale])?;
    assert_eq!(retry["recomposed_from_prior"], true);
    let id = retry["batch"]["candidate"].as_str().unwrap();
    let fresh = cli(&["verify-rule", id, "rule.json", "--prior", stale])?;
    assert_eq!(fresh["reused"], true);
    let p = fresh["proof"].as_str().unwrap();
    assert_ne!(p, stale);
    let failed = cli(&["verify", id, "cfg", "--", "/usr/bin/false"]);
    assert!(failed.is_err());
    assert!(cli(&["adopt", p, "expired"]).is_err());
    let checked = cli(&["verify-rule", id, "rule.json", "--prior", stale])?;
    assert_eq!(checked["reused"], false);
    let tip = cli(&["adopt", checked["proof"].as_str().unwrap(), "publish"])?;
    assert_eq!(tip["head"], Repo::open(&db)?.candidate(id)?.head);
    Ok(())
}

fn history(repo: &Repo, head: &str) -> Result<(BTreeSet<Id>, usize)> {
    let mut seen = BTreeSet::new();
    let mut count = 0;
    let mut queue = vec![head.to_owned()];
    while let Some(id) = queue.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let parents = repo.commit(&id)?.parents;
        assert!(parents.len() <= 2);
        count += usize::from(parents.len() == 2);
        queue.extend(parents);
    }
    Ok((seen, count))
}

#[test]
fn retry_matches_full_replay_and_reverse_order_without_reusing_a_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("hub"))?;
    let base = edit(&r, "work", "cfg", "base", false)?;
    for task in ["a", "b", "c", "full", "reverse", "reuse"] {
        r.branch(task, &base)?;
    }
    let a = edit(&r, "a", "src/a", "a", true)?;
    let b = edit(&r, "b", "src/b", "b", false)?;
    let c = edit(&r, "c", "cfg", "change", true)?;
    for target in ["full", "reverse", "reuse"] {
        r.submit(target, &b, "b", &[])?;
        r.submit(target, &c, "c", &[])?;
    }
    let before = r.batch("reuse", 16)?.candidate.unwrap();
    let old = r.candidate(&before)?;
    assert_eq!(r.commit(&old.head)?.parents, [&*b, &*c]);
    let old_proof = proof(&r, &before)?;
    for target in ["full", "reuse"] {
        let proposal = r.propose(target, &a)?;
        r.adopt(&proof(&r, &proposal)?, &format!("interrupt-{target}"))?;
    }
    assert!(r.adopt(&old_proof, "stale").is_err());
    let next = r.retry_batch(&old_proof)?.unwrap();
    assert!(next.conflicts.is_empty());
    assert_eq!(next.included, ["b", "c"]);
    let id = next.candidate.unwrap();
    assert_ne!(id, before);
    let new = r.candidate(&id)?;
    assert_eq!(new.expected, r.tip("reuse")?);
    assert_eq!(r.commit(&new.head)?.parents, [&*a, &*old.head]);
    for name in ["b", "c"] {
        assert!(r.status("reuse", name)?.unwrap().adopted.is_none());
    }
    let verified = proof(&r, &id)?;
    let published = r.adopt(&verified, "fresh")?;
    assert_eq!(r.adopt(&verified, "fresh")?, published);
    assert!(r.retry_batch(&old_proof)?.is_none());
    for name in ["b", "c"] {
        assert_eq!(
            r.status("reuse", name)?.unwrap().adopted.as_ref(),
            Some(&published)
        );
    }
    let mut roots = vec![published.head];
    for target in ["full", "reverse"] {
        let batch = r.batch(target, 16)?;
        assert!(batch.conflicts.is_empty());
        assert_eq!(batch.included, ["b", "c"]);
        let mut tip = r.adopt(
            &proof(&r, &batch.candidate.unwrap())?,
            &format!("publish-{target}"),
        )?;
        if target == "reverse" {
            let second = r.propose_full(target, &a)?;
            tip = r.adopt(&proof(&r, &second)?, "a-last")?;
        }
        roots.push(tip.head);
    }
    let mut expected = r.index(&base)?;
    for (path, source) in [("src/a", &a), ("src/b", &b), ("cfg", &c)] {
        expected.insert(path.into(), r.index(source)?[path].clone());
    }
    for head in roots {
        r.audit_full(&head)?;
        assert_eq!(r.index(&head)?, expected);
        let (seen, n) = history(&r, &head)?;
        assert_eq!(n, 2);
        for (path, source) in [("src/a", &a), ("src/b", &b), ("cfg", &c)] {
            assert!(seen.contains(source));
            assert_eq!(r.read(&head, path)?, r.read(source, path)?);
            assert_eq!(
                r.file_identity(&head, path)?.file_id,
                r.file_identity(source, path)?.file_id
            );
            assert_eq!(r.commit(source)?.parents, [base.as_str()]);
        }
    }
    Ok(())
}

#[test]
fn same_path_namespace_and_explicit_dependencies_require_replanning() -> Result<()> {
    for (left, right, dependency) in [
        ("item", "item", false),
        ("item", "item/x", false),
        ("x", "y", true),
    ] {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("hub"))?;
        let base = edit(&r, "work", "cfg", "base", false)?;
        for task in ["hub", "a", "b", "d"] {
            r.branch(task, &base)?;
        }
        let a = edit(&r, "a", left, "a", true)?;
        let b = edit(&r, "b", right, "b", false)?;
        let mut deps = Vec::new();
        if dependency {
            let d = edit(&r, "d", "docs", "doc", false)?;
            r.submit("hub", &d, "d", &[])?;
            deps.push("d".into());
        }
        r.submit("hub", &b, "b", &deps)?;
        let old = proof(&r, &r.batch("hub", 16)?.candidate.unwrap())?;
        r.adopt(&proof(&r, &r.propose("hub", &a)?)?, "interrupt")?;
        assert!(r.retry_batch(&old)?.is_none());
        assert!(r.adopt(&old, "stale").is_err());
        let batch = r.batch("hub", 16)?;
        if dependency {
            assert_eq!(batch.included, ["d", "b"]);
        } else {
            assert!(batch.candidate.is_none());
            assert!(batch.conflicts.contains_key("b"));
            assert!(r.propose_full("hub", &b).is_err());
        }
        assert!(r.status("hub", "b")?.unwrap().adopted.is_none());
        assert_eq!(r.tip("hub")?.head, a);
    }
    Ok(())
}
