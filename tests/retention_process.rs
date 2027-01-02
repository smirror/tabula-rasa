use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    fs,
    io::{Read, Seek},
    path::Path,
    process::{Command, Stdio},
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};
use tabula_rasa::{Change, File, Repo, retention::Scope};

// Keep output off pipes so even a verbose failure cannot block a child at exit.
fn cli(
    root: &Path,
    db: &str,
    args: &[&str],
    gate: Option<&Barrier>,
) -> Result<Result<Value, String>> {
    if let Some(gate) = gate {
        gate.wait();
    }
    let mut stdout = tempfile::tempfile_in(root)?;
    let mut stderr = tempfile::tempfile_in(root)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .current_dir(root)
        .args(["--db", db])
        .args(args)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                stdout.rewind()?;
                stderr.rewind()?;
                let mut message = String::new();
                stderr.read_to_string(&mut message)?;
                ensure!(
                    status.code().is_some(),
                    "{db} {args:?}: {status}: {message}"
                );
                return if status.success() {
                    Ok(Ok(serde_json::from_reader(stdout)?))
                } else {
                    Ok(Err(message))
                };
            }
            Ok(None) if start.elapsed() < Duration::from_secs(30) => {
                thread::sleep(Duration::from_millis(10))
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{db} {args:?} did not finish: {result:?}");
            }
        }
    }
}

#[test]
fn apply_serializes_across_processes_with_acquisition_and_proof_writes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let source = Repo::init(root.join("source"))?;
    let file = |path: &str| File::plain(path.as_bytes().to_vec());
    let head = source
        .record_fast(
            "work",
            &source.tip("work")?,
            ["shared", "spare"]
                .into_iter()
                .map(|p| Change::Put(p.into(), file(p)))
                .collect(),
            "seed",
            "seed",
            |p| Ok(file(p)),
        )?
        .head;
    let shared = Scope::File("shared".into());
    let acquired = source.offline_inventory(&head, &shared)?;
    let seed = Repo::init_offline(root.join("seed"))?;
    let old = seed.pin_offline(&source, "old", &head, &Scope::Snapshot)?;
    seed.release_pin("old", Some(1))?;
    let archive = root.join("backup.arc");
    let digest = seed.backup(&archive)?.digest;
    drop(seed);
    // All independent process races share this inclusive, second-resolution deadline.
    thread::sleep(Duration::from_millis(2200));

    for (op, ordered) in [
        ("gc", false),
        ("pin", true),
        ("pin", false),
        ("fetch", true),
        ("fetch", false),
        ("branch", true),
        ("branch", false),
    ] {
        let case = format!("{op}-{ordered}");
        let proof_name = format!("proof-{case}");
        let db = root.join(&case);
        let proof_path = root.join(&proof_name);
        Repo::restore_backup(&archive, &digest, &db)?;
        Repo::restore_backup(&archive, &digest, &proof_path)?;
        // Keep the parent's owners live across child acquisition and read back through them.
        let term = Repo::open(&db)?;
        let proof = Repo::open(&proof_path)?;
        let base = proof.tip("work")?;
        let plan = term.reclaim_plan(&archive, &digest, &proof_path)?;
        for path in ["shared", "spare"] {
            assert!(plan.candidates.iter().any(|c| c.id == old.files[path].data));
        }
        let apply = [
            "retention",
            "apply",
            "backup.arc",
            &digest,
            &proof_name,
            &plan.token,
        ];
        let collect = |gate: Option<&Barrier>| cli(&root, &case, &apply, gate);
        let write = |gate: Option<&Barrier>| -> Result<()> {
            let run = |db: &str, args: &[&str]| cli(&root, db, args, gate);
            match op {
                "pin" => run(
                    &case,
                    &[
                        "retention",
                        "pin",
                        "source",
                        "new",
                        &head,
                        "--file",
                        "shared",
                    ],
                ),
                "fetch" => run(
                    &case,
                    &["retention", "fetch", "source", &head, "--file", "shared"],
                ),
                "branch" => run(&proof_name, &["branch", "extra", &base.head]),
                _ => unreachable!(),
            }?
            .map_err(|e| anyhow::anyhow!("{case}: {e}"))?;
            Ok(())
        };
        if ordered {
            write(None)?;
        }
        let racing = !ordered && op != "gc";
        let gate = Barrier::new(if racing { 3 } else { 2 });
        let results = thread::scope(|s| -> Result<_> {
            let first = s.spawn(|| collect(Some(&gate)));
            let second = s.spawn(|| collect(Some(&gate)));
            if racing {
                write(Some(&gate))?;
            }
            Ok([first.join().unwrap()?, second.join().unwrap()?])
        })?;
        let stale = if op == "branch" {
            "missing or stale restore receipt"
        } else {
            "backup and repository differ"
        };
        let collected = results[0].is_ok();
        assert!(!ordered || !collected, "stale success: {case}");
        assert!(op != "gc" || collected, "{results:?}");
        let before_retry = serde_json::to_value(term.holdings()?)?;
        let retry = collect(None)?;
        if collected {
            let mut receipts = results.map(|r| r.unwrap());
            receipts.sort_by_key(|r| r["replay"].as_bool());
            assert_eq!(receipts[0]["replay"], false);
            assert_eq!(receipts[0]["token"], plan.token);
            assert_eq!(
                receipts[0]["removed"],
                serde_json::to_value(&plan.candidates)?
            );
            receipts[0]["replay"] = Value::Bool(true);
            assert_eq!(receipts[0], receipts[1]);
            assert_eq!(retry.unwrap(), receipts[1]);
        } else {
            for result in results.into_iter().chain([retry]) {
                let error = result.unwrap_err();
                assert!(error.contains(stale), "{case}: {error}");
            }
        }
        let holds = term.holdings()?;
        assert_eq!(serde_json::to_value(&holds)?, before_retry);
        assert_eq!(
            holds.generation,
            plan.generation + u64::from(collected) + u64::from(op == "pin"),
            "{case}"
        );
        if op == "fetch" {
            assert_eq!(
                holds.ordinary_overlap.contains(&old.files["shared"].data),
                !collected
            );
        }
        for candidate in &plan.candidates {
            let repinned = op == "pin" && acquired.objects.contains(&candidate.id);
            assert_eq!(
                holds.deadlines.contains_key(&candidate.id),
                !collected || repinned,
                "{case}: {}",
                candidate.id
            );
        }
        let out = root.join(format!("out-{case}"));
        match op {
            "pin" => {
                term.restore_pin("new", &out)?;
            }
            "fetch" => {
                term.restore_scope(&head, &shared, &out)?;
            }
            "branch" => {
                assert_eq!(proof.tip("extra")?.head, base.head);
                proof.restore_pin("old", &out)?;
            }
            _ => continue,
        }
        assert_eq!(fs::read(out.join("shared")).context(case)?, b"shared");
    }
    Ok(())
}
