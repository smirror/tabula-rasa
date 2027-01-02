//! Compare the same public operations across revisions. Run serially on a local disk.
use anyhow::{Result, ensure};
use std::{
    path::Path,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};
use tabula_rasa::{Change, Edit, File, Repo, Tip};

fn ack(dir: &Path) -> Result<u64> {
    let bytes = std::fs::read(dir.join("TABULA-ACK"))?;
    let value = u64::from_be_bytes(bytes[..8].try_into()?);
    ensure!(bytes[8..] == (!value).to_be_bytes());
    Ok(value)
}

fn measure<T>(r: &Repo, dir: &Path, label: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let before = ack(dir)?;
    r.take_stats();
    let start = Instant::now();
    let out = f()?;
    let us = start.elapsed().as_micros();
    let stats = r.take_stats();
    println!(
        "{label} us={us} batches={} commits={} wait_us={}",
        ack(dir)? - before,
        stats.commit_reads,
        stats.lock_wait_us
    );
    Ok(out)
}

fn record(r: &Repo, task: &str, i: usize) -> Result<Tip> {
    let file = File::plain(i.to_be_bytes().to_vec());
    let plan = r.confirm(task, vec![Change::Put(task.into(), file.clone())])?;
    r.record(&plan, &[], &format!("{task}-{i}"), "edit", |_| {
        Ok(file.clone())
    })
}

fn history(dir: &Path) -> Result<()> {
    let r = Repo::init(dir)?;
    let genesis = r.tip("main")?;
    r.branch("side", &genesis.head)?;
    let side = record(&r, "side", 1)?;
    for i in 1..800 {
        record(&r, "work", i)?;
    }
    let tip = record(&r, "work", 800)?;
    measure(&r, dir, "submit_cold", || {
        r.submit("main", &tip.head, "first", &[])
    })?;
    measure(&r, dir, "submit_warm", || {
        r.submit("main", &tip.head, "second", &[])
    })?;
    let id = r.batch("main", 1)?.candidate.unwrap();
    let proof = measure(&r, dir, "verify", || {
        r.verify(&id, &["work".into()], &["/usr/bin/true".into()])
    })?;
    r.rewrite(
        "side",
        &side,
        "amend",
        Edit::Amend {
            message: "side only".into(),
            draft: None,
        },
    )?;
    measure(&r, dir, "submit_amend", || {
        r.submit("main", &tip.head, "third", &[])
    })?;
    measure(&r, dir, "adopt_amend", || r.adopt(&proof, "publish"))?;
    Ok(())
}

fn revert_cost(dir: &Path) -> Result<()> {
    let setup = Repo::init(dir)?;
    setup.enable_cancellation()?;
    let base = setup.tip("main")?;
    setup.branch("side", &base.head)?;
    setup.branch("queue", &base.head)?;
    let side = record(&setup, "side", 1)?;
    setup.submit("main", &side.head, "original", &[])?;
    let batch = setup.ready_batch("main", 1)?;
    ensure!(batch.included == ["original"]);
    let proof = setup.verify(
        &batch.candidate.unwrap(),
        &["side".into()],
        &["/usr/bin/true".into()],
    )?;
    setup.adopt(&proof, "publish-original")?;
    let inverse = measure(&setup, dir, "revert_queue", || {
        setup.revert("main", "original", "undo")
    })?;
    ensure!(inverse.is_pending());

    // Build a separate linear history, not 800 retries of the same record.
    for i in 1..800 {
        record(&setup, "work", i)?;
    }
    let tip = record(&setup, "work", 800)?;
    let child = record(&setup, "work", 801)?;
    let cases = [
        ("first", &tip.head),
        ("warm", &tip.head),
        ("child", &child.head),
        ("reopened", &child.head),
    ];
    // Direct proposals exercise the ordinary-source check again at adoption.
    // Prepare on another handle so neither proposal nor verification warms it.
    let mut proofs = Vec::new();
    for (case, head) in cases {
        setup.branch(case, &base.head)?;
        let candidate = setup.propose(case, head)?;
        proofs.push(setup.verify(&candidate, &["work".into()], &["/usr/bin/true".into()])?);
    }
    ensure!(setup.status("main", "undo")?.as_ref() == Some(&inverse));
    drop(setup);

    let mut submitter = Repo::open(dir)?;
    for (case, head) in cases {
        if case == "reopened" {
            submitter = Repo::open(dir)?;
        }
        let label = format!("revert_submit_{case}");
        let queued = measure(&submitter, dir, &label, || {
            submitter.submit("queue", head, case, &[])
        })?;
        ensure!(queued.is_pending());
    }
    drop(submitter);
    let mut adopter = Repo::open(dir)?;
    for ((case, head), proof) in cases.into_iter().zip(proofs) {
        if case == "reopened" {
            adopter = Repo::open(dir)?;
        }
        let label = format!("revert_adopt_{case}");
        let published = measure(&adopter, dir, &label, || adopter.adopt(&proof, &label))?;
        ensure!(&published.head == head);
    }
    ensure!(adopter.status("main", "undo")? == Some(inverse));
    Ok(())
}

fn transfers(root: &Path) -> Result<()> {
    let src = Repo::init(root.join("source"))?;
    let base = src.tip("main")?.head;
    let files = (0..128)
        .map(|i| {
            Change::Put(
                format!("file{i}"),
                File::plain(format!("file{i}").into_bytes()),
            )
        })
        .collect();
    let plan = src.confirm("work", files)?;
    let head = src
        .record(&plan, &[], "record", "128 files", |p| {
            Ok(File::plain(p.as_bytes().to_vec()))
        })?
        .head;
    let mut bundle = Vec::new();
    src.send(&head, &mut bundle)?;
    for op in ["push", "receive"] {
        let dir = root.join(op);
        let dst = Repo::init(&dir)?;
        if op == "push" {
            let report = measure(&dst, &dir, op, || {
                dst.sync_since(&src, &base, &head, "push", None)
            })?;
            ensure!(report.complete && report.blobs == 128);
        } else {
            ensure!(measure(&dst, &dir, op, || dst.receive(&bundle[..], "receive"))? == head);
        }
        dst.audit_full(&head)?;
    }
    Ok(())
}

fn reads(dir: &Path) -> Result<()> {
    let writer = Repo::init(dir)?;
    let reader = Repo::open(dir)?;
    let mut latency = Vec::new();
    for i in 0..41 {
        let start = Instant::now();
        record(&writer, "work", i)?;
        latency.push(start.elapsed().as_nanos());
    }
    latency.sort_unstable();
    println!("record p50_ns={}", latency[20]);
    for writing in [false, true] {
        thread::scope(|scope| -> Result<()> {
            let stop = Arc::new(AtomicBool::new(false));
            let done = stop.clone();
            let barrier = Arc::new(Barrier::new(2));
            let ready = barrier.clone();
            let handle = scope.spawn(move || -> Result<()> {
                let writer = Repo::open(dir)?;
                ready.wait();
                for i in 41..1000 {
                    if !writing || done.load(Ordering::Relaxed) {
                        break;
                    }
                    record(&writer, "work", i)?;
                }
                Ok(())
            });
            barrier.wait();
            let mut times = Vec::new();
            for _ in 0..101 {
                let start = Instant::now();
                reader.tip("main")?;
                times.push(start.elapsed().as_nanos());
                thread::sleep(std::time::Duration::from_micros(100));
            }
            stop.store(true, Ordering::Relaxed);
            handle.join().unwrap()?;
            times.sort_unstable();
            println!(
                "tip writing={writing} p50_ns={} p95_ns={}",
                times[50], times[95]
            );
            Ok(())
        })?;
    }
    for threads in [1, 8] {
        thread::scope(|scope| -> Result<()> {
            let barrier = Arc::new(Barrier::new(threads + 1));
            let mut workers = Vec::new();
            for _ in 0..threads {
                let ready = barrier.clone();
                workers.push(scope.spawn(move || -> Result<()> {
                    let r = Repo::open(dir)?;
                    ready.wait();
                    for _ in 0..(40000 / threads) {
                        r.tip("main")?;
                    }
                    Ok(())
                }));
            }
            let start = Instant::now();
            barrier.wait();
            for worker in workers {
                worker.join().unwrap()?;
            }
            println!(
                "threads={threads} tips_s={:.0}",
                40000.0 / start.elapsed().as_secs_f64()
            );
            Ok(())
        })?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Run the additional history in isolation: cargo run --release --example state_cost -- revert
    if std::env::args().nth(1).as_deref() == Some("revert") {
        return revert_cost(&dir.path().join("revert"));
    }
    transfers(dir.path())?;
    reads(&dir.path().join("reads"))?;
    history(&dir.path().join("history"))
}
