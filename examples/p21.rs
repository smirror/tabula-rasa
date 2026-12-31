//! Synthetic RocksDB baseline. Run via tools/p21_baseline.py.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::Barrier,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tabula_rasa::{Change, File, Repo, Rule, Tip};

fn body(name: &str) -> File<Vec<u8>> {
    File::plain(name.bytes().cycle().take(1024).collect())
}

fn timed<T>(f: impl FnOnce() -> Result<T>) -> Result<(T, u64)> {
    let start = Instant::now();
    let value = f()?;
    Ok((value, start.elapsed().as_nanos() as u64))
}

// One handle per worker, a different branch per handle in both layouts.
fn records(root: &Path, workers: usize, rounds: usize, shared: bool) -> Result<Value> {
    std::fs::create_dir(root)?;
    let mut jobs = vec![];
    for i in 0..workers {
        let db = root.join(if shared { 0 } else { i }.to_string());
        let repo = if shared && i > 0 {
            Repo::open(db)?
        } else {
            Repo::init(db)?
        };
        let task = format!("w{i}");
        let base = repo.branch(&task, &repo.tip("main")?.head)?;
        jobs.push((repo, task, base));
    }
    let gate = &Barrier::new(workers);
    thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|(repo, task, mut tip)| {
                scope.spawn(move || -> Result<_> {
                    let mut samples = Vec::with_capacity(rounds);
                    gate.wait();
                    let start = Instant::now();
                    for n in 0..rounds {
                        let name = format!("{task}-{n}");
                        let file = body(&name);
                        let edits = vec![Change::Put(name.clone(), file.clone())];
                        let (next, ns) = timed(|| {
                            repo.record_fast(&task, &tip, edits, &name, "add", |_| Ok(file.clone()))
                        })?;
                        samples.push(ns);
                        tip = next;
                    }
                    let end = Instant::now();
                    Ok((start, end, samples, repo, task, tip))
                })
            })
            .collect();
        let mut rows = vec![];
        for h in handles {
            rows.push(h.join().expect("record worker")?);
        }
        for (_, _, _, repo, task, tip) in &rows {
            ensure!(repo.tip(task)? == *tip && repo.index(&tip.head)?.len() == rounds);
        }
        let first = rows.iter().map(|r| r.0).min().unwrap();
        let last = rows.iter().map(|r| r.1).max().unwrap();
        Ok(
            json!({"wall_ns": (last-first).as_nanos(), "worker_ns": rows.into_iter().map(|r| r.2).collect::<Vec<_>>() }),
        )
    })
}

// Each head comes from a separate task off genesis. No dependencies or conflicts.
fn pipeline(root: &Path, count: usize) -> Result<Vec<Value>> {
    let source = Repo::init(root.join("source"))?;
    let dest = Repo::init(root.join("dest"))?;
    let genesis = source.tip("main")?;
    let mut rows = vec![];
    for i in 0..count {
        let name = format!("file-{i}");
        let base = source.branch(&name, &genesis.head)?;
        let file = body(&name);
        let head = source
            .record_fast(
                &name,
                &base,
                vec![Change::Put(name.clone(), file.clone())],
                &name,
                "add",
                |_| Ok(file.clone()),
            )?
            .head;
        let mut bundle = vec![];
        let (objects, send) = timed(|| source.send(&head, &mut bundle))?;
        let (received, receive) = timed(|| dest.receive(&bundle[..], &name))?;
        ensure!(received == head);
        let (_, submit) = timed(|| dest.submit("main", &head, &name, &[]))?;
        let (batch, prepare) = timed(|| dest.batch("main", 1))?;
        ensure!(batch.included == std::slice::from_ref(&name));
        let candidate = batch.candidate.context("missing candidate")?;
        let rule = Rule::nonempty(&name);
        let (checked, verify) = timed(|| dest.verify_rule(&candidate, &rule, None))?;
        let request = format!("publish-{i}");
        let (tip, adopt) = timed(|| dest.adopt(&checked.proof, &request))?;
        ensure!(
            dest.status("main", &name)?
                .context("missing receipt")?
                .adopted
                == Some(tip)
        );
        rows.push(json!({
            "objects": objects, "bytes": bundle.len(), "send": send, "receive": receive,
            "submit": submit, "batch": prepare, "verify": verify, "adopt": adopt,
        }));
    }
    let tip = dest.tip("main")?;
    ensure!(dest.index(&tip.head)?.len() == count);
    for i in 0..count {
        let name = format!("file-{i}");
        ensure!(dest.read(&tip.head, &name)? == body(&name));
    }
    Ok(rows)
}

// Only classify overlap with the shared wall clock. Measure latency with Instant.
fn stamp() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64)
}

fn reader(path: &Path) -> Result<(u64, u64, u64, u64, Tip)> {
    thread::sleep(Duration::from_millis(1));
    let start = stamp()?;
    let (repo, open) = timed(|| Repo::open(path))?;
    let tip_start = stamp()?;
    let (tip, read) = timed(|| repo.tip("main"))?;
    Ok((start, tip_start, open, read, tip))
}

fn probe(
    path: &Path,
    separate: bool,
    expected: &Tip,
    work: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    let mut child = if separate {
        let mut child = Command::new(env::current_exe()?)
            .arg("reader")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut ready = [0];
        child.stdout.as_mut().unwrap().read_exact(&mut ready)?;
        ensure!(ready == [1]);
        Some(child)
    } else {
        None
    };
    let gate = Barrier::new(2);
    thread::scope(|scope| {
        let local = child.is_none().then(|| {
            scope.spawn(|| {
                gate.wait();
                reader(path)
            })
        });
        if let Some(c) = &mut child {
            c.stdin.take().unwrap().write_all(&[1])?;
        } else {
            gate.wait();
        }
        let start = stamp()?;
        let result = timed(work);
        let end = stamp()?;
        let (attempt, tip_start, open, tip, actual) = if let Some(c) = child {
            let output = c.wait_with_output()?;
            ensure!(output.status.success(), "reader failed");
            serde_json::from_slice(&output.stdout)?
        } else {
            local.unwrap().join().expect("tip reader")?
        };
        let (_, work_ns) = result?;
        ensure!(&actual == expected);
        Ok(json!({
            "started_during": start <= attempt && attempt < end,
            "tip_started_during": start <= tip_start && tip_start < end,
            "open": open, "tip": tip, "open_tip": open + tip, "work": work_ns,
        }))
    })
}

fn probes(root: &Path, files: usize, repeats: usize) -> Result<Vec<Value>> {
    let source = Repo::init(root.join("bulk"))?;
    let edits = (0..files)
        .map(|i| {
            let name = format!("bulk-{i:05}");
            Change::Put(name.clone(), body(&name))
        })
        .collect();
    let head = source
        .record_fast("work", &source.tip("work")?, edits, "seed", "bulk", |p| {
            Ok(body(p))
        })?
        .head;
    let mut bundle = vec![];
    let objects = source.send(&head, &mut bundle)?;
    let mut rows = vec![];
    for i in 0..repeats * 2 {
        let separate = i % 2 == 1;
        let temp = tempfile::tempdir_in(root)?;
        let path = temp.path().join("sink");
        let dest = Repo::init(&path)?;
        let base = dest.tip("main")?;
        let receive = probe(&path, separate, &base, || {
            ensure!(dest.receive(&bundle[..], "receive")? == head);
            Ok(())
        })?;
        dest.submit("main", &head, "install", &[])?;
        let (plan, gc_plan) = timed(|| dest.gc_plan())?;
        ensure!(plan.certificates > 0);
        let gc_apply = probe(&path, separate, &base, || {
            ensure!(dest.gc_apply(&plan.token)? == plan);
            Ok(())
        })?;
        ensure!(dest.gc_plan()?.certificates == 0);
        dest.audit_full(&head)?;
        rows.push(json!({
            "separate": separate, "receive": receive, "gc_plan": gc_plan, "gc_apply": gc_apply,
            "certificates": plan.certificates, "objects": objects, "bytes": bundle.len(),
        }));
    }
    Ok(rows)
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    ensure!(args.len() == 3, "use tools/p21_baseline.py");
    let root = Path::new(&args[2]);
    if args[1] == "reader" {
        io::stdout().write_all(&[1])?;
        io::stdout().flush()?;
        io::stdin().read_exact(&mut [0])?;
        println!("{}", serde_json::to_string(&reader(root)?)?);
        return Ok(());
    }
    let (workers, rounds, files, repeats) = match args[1].as_str() {
        "small" => (2, 10, 128, 5),
        "modest" => (4, 20, 512, 20),
        _ => anyhow::bail!("unknown load"),
    };
    let independent = records(&root.join("independent"), workers, rounds, false)?;
    let shared = records(&root.join("shared"), workers, rounds, true)?;
    let pipeline = pipeline(root, workers * rounds)?;
    let probes = probes(root, files, repeats)?;
    println!(
        "{}",
        json!({
            "debug_assertions": cfg!(debug_assertions),
            "inputs": {
                "load": args[1], "workers": workers, "rounds": rounds, "bulk_files": files,
                "repeats_per_mode": repeats, "file_bytes": 1024,
            },
            "independent": independent, "shared": shared, "pipeline": pipeline, "probes": probes,
        })
    );
    Ok(())
}
