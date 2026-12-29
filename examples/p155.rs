//! p155 MODE N HISTORY WIDTH (requires --features model-lab).
//! One JSON object per run. Worker elapsed includes both gates; sum_ns adds
//! measured stages only. Recording throughput spans the first through last
//! history write across workers. Cold means a fresh Lab, not a cold OS cache.
#[path = "p155/fixture.rs"]
mod fixture;
#[path = "common/meters.rs"]
mod meters;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use fixture::{Fixture, Replies};
use meters::{cpu_ns, vfs};
use serde::Serialize;
use serde_json::json;
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    sync::mpsc::{self, Sender},
    thread,
    time::Instant,
};
use tabula_rasa::model_lab::{Delta, Lab};

#[derive(Parser, Serialize)]
struct Cell {
    #[arg(value_parser = ["tree", "cp8", "cp32", "lazy", "patch", "append"])]
    mode: String,
    n: usize,
    history: usize,
    width: usize,
}

#[derive(Serialize)]
struct Stage {
    op: &'static str,
    rev: u64,
    start_ns: u64,
    wall_ns: u64,
    cpu_ns: Option<u64>,
    sqlite_vfs: vfs::Io,
    // Logical calls, not device I/O: reads, read bytes, writes, write bytes, syncs.
    append_io: [u64; 5],
}

struct Trace {
    epoch: Instant,
    stages: Vec<Stage>,
}

impl Trace {
    fn time<T>(
        &mut self,
        op: &'static str,
        rev: u64,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<(T, &mut Stage)> {
        vfs::take();
        let cpu = cpu_ns();
        let start = Instant::now();
        let value = work().with_context(|| format!("{op} at {rev}"))?;
        let wall_ns = start.elapsed().as_nanos() as u64;
        let cpu_ns = cpu_ns().zip(cpu).map(|(end, begin)| end - begin);
        self.stages.push(Stage {
            op,
            rev,
            start_ns: (start - self.epoch).as_nanos() as u64,
            wall_ns,
            cpu_ns,
            sqlite_vfs: vfs::take(),
            append_io: [0; 5],
        });
        Ok((value, self.stages.last_mut().unwrap()))
    }

    fn open(
        &mut self,
        path: &Path,
        mode: &str,
        op: &'static str,
        rev: u64,
        old: Option<Lab>,
    ) -> Result<Lab> {
        let (mut lab, stage) = self.time(op, rev, || match old {
            None => Lab::create(path, mode),
            Some(previous) => {
                drop(previous);
                Lab::open(path, mode)
            }
        })?;
        stage.append_io = lab.take_io();
        Ok(lab)
    }

    fn step<T>(
        &mut self,
        lab: &mut Lab,
        op: &'static str,
        rev: u64,
        work: impl FnOnce(&mut Lab) -> Result<T>,
    ) -> Result<T> {
        let (value, stage) = self.time(op, rev, || work(lab))?;
        stage.append_io = lab.take_io();
        Ok(value)
    }

    fn record(
        &mut self,
        lab: &mut Lab,
        op: &'static str,
        rev: u64,
        parents: &[u64],
        delta: &Delta,
    ) -> Result<()> {
        let seq = self.step(lab, op, rev, |lab| lab.record(parents, delta))?;
        ensure!(seq == rev, "{op}: expected revision {rev}, got {seq}");
        Ok(())
    }
}

#[derive(Serialize)]
struct Sizes {
    db: u64,
    wal: u64,
    shm: u64,
    append: u64,
}

fn sizes(path: &Path, mode: &str) -> Result<Sizes> {
    let sidecar = |suffix: &str| -> Result<u64> {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        match fs::metadata(name) {
            Ok(meta) => Ok(meta.len()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.into()),
        }
    };
    let len = fs::metadata(path)?.len();
    let (db, append) = if mode == "append" { (0, len) } else { (len, 0) };
    Ok(Sizes {
        db,
        wal: sidecar("-wal")?,
        shm: sidecar("-shm")?,
        append,
    })
}

#[derive(Serialize)]
struct Report {
    worker: usize,
    elapsed_ns: u64,
    sum_ns: u64,
    sparse_bytes: usize,
    history_bytes: Sizes,
    merged_bytes: Sizes,
    rebuilt_bytes: Sizes,
    stages: Vec<Stage>,
}

// Each gate owns a separate set of senders. A failing worker drops its
// senders, so the coordinator can cancel the phase instead of waiting forever.
type Gate = Sender<Sender<()>>;
fn wait(ready: Gate) -> bool {
    let (go, wait) = mpsc::channel();
    let sent = ready.send(go);
    drop(ready);
    sent.is_ok() && wait.recv().is_ok()
}

struct Run<'a> {
    lab: Lab,
    replies: Replies<'a>,
    report: Report,
}

fn run<'a>(
    worker: usize,
    path: &Path,
    mode: &str,
    fixture: &'a Fixture,
    epoch: Instant,
    [seeded, recorded]: [Gate; 2],
) -> Result<Option<Run<'a>>> {
    let tip = fixture.tip();
    let (left, right, head) = (tip + 1, tip + 2, tip + 3);
    let mut trace = Trace {
        epoch,
        stages: Vec::with_capacity(fixture.history.len() + 40),
    };
    let mut reads: Vec<(u64, &[String], Delta)> = Vec::new();
    let start = Instant::now();
    let mut lab = trace.open(path, mode, "create", 0, None)?;
    trace.record(&mut lab, "seed", 1, &[], &fixture.seed)?;
    if !wait(seeded) {
        return Ok(None);
    }
    for (i, delta) in fixture.history.iter().enumerate() {
        let parent = i as u64 + 1;
        trace.record(&mut lab, "record", parent + 1, &[parent], delta)?;
    }
    if !wait(recorded) {
        return Ok(None);
    }
    let history_bytes = trace.step(&mut lab, "history_size", tip, |_| sizes(path, mode))?;
    lab = trace.open(path, mode, "cold_open", tip, Some(lab))?;
    let sparse = &fixture.sparse[..];
    let (answer, sparse_bytes) = trace.step(&mut lab, "cold_fetch", tip, |lab| {
        let answer = lab.select(tip, sparse)?;
        let bytes = serde_json::to_vec(&answer)?.len();
        Ok((answer, bytes))
    })?;
    reads.push((tip, sparse, answer));
    for _ in 0..10 {
        let answer = trace.step(&mut lab, "hot_lookup", tip, |lab| lab.select(tip, sparse))?;
        reads.push((tip, sparse, answer));
    }
    let point = &sparse[..1];
    for (op, rev) in [("early", 1), ("late", (tip - 1).max(2))] {
        let answer = trace.step(&mut lab, op, rev, |lab| lab.select(rev, point))?;
        reads.push((rev, point, answer));
    }

    trace.record(&mut lab, "left", left, &[tip], &fixture.left)?;
    trace.record(&mut lab, "right", right, &[tip], &fixture.right)?;
    let paths = &fixture.compare[..];
    let base = trace.step(&mut lab, "compare_base", tip, |lab| lab.select(tip, paths))?;
    let ours = trace.step(&mut lab, "compare_left", left, |lab| {
        lab.select(left, paths)
    })?;
    let theirs = trace.step(&mut lab, "compare_right", right, |lab| {
        lab.select(right, paths)
    })?;
    let merged = trace.step(&mut lab, "merge", head, |_| {
        fixture::merge(paths, &base, &ours, &theirs)
    })?;
    reads.extend([
        (tip, paths, base),
        (left, paths, ours),
        (right, paths, theirs),
    ]);
    trace.record(&mut lab, "merge_record", head, &[left, right], &merged)?;
    // Identical closed predicate over the actual selected merge result,
    // separate from the post-timing full-model audit below.
    let verified = trace.step(&mut lab, "verify", head, |lab| {
        let values = lab.select(head, paths)?;
        let [old, script, removed, dst] = &fixture.compare;
        ensure!(
            values[old].is_none()
                && values[removed].is_none()
                && values[dst].is_some()
                && values[script]
                    .as_ref()
                    .is_some_and(|f| f.executable && f.body == "#!/bin/sh\necho ready\n"),
            "merge verification failed"
        );
        Ok(values)
    })?;
    reads.push((head, paths, verified));
    let merged_bytes = trace.step(&mut lab, "merged_size", head, |_| sizes(path, mode))?;
    lab = trace.open(path, mode, "restart", head, Some(lab))?;
    let reopened = trace.step(&mut lab, "restart_lookup", head, |lab| {
        lab.select(head, paths)
    })?;
    reads.push((head, paths, reopened));
    trace.step(&mut lab, "rebuild", head, |lab| lab.rebuild(head))?;
    let restored = trace.step(&mut lab, "restore", head, |lab| lab.snapshot(head))?;
    let rebuilt_bytes = trace.step(&mut lab, "rebuilt_size", head, |_| sizes(path, mode))?;
    let elapsed_ns = start.elapsed().as_nanos() as u64;
    let report = Report {
        worker,
        elapsed_ns,
        sum_ns: trace.stages.iter().map(|s| s.wall_ns).sum(),
        sparse_bytes,
        history_bytes,
        merged_bytes,
        rebuilt_bytes,
        stages: trace.stages,
    };
    Ok(Some(Run {
        lab,
        replies: Replies {
            reads,
            merged,
            restored,
        },
        report,
    }))
}

fn main() -> Result<()> {
    let cell = Cell::parse();
    ensure!(
        (3..=4000).contains(&cell.n)
            && (1..=128).contains(&cell.history)
            && (1..=16).contains(&cell.width),
        "expected N=3..4000, HISTORY=1..128, WIDTH=1..16"
    );
    vfs::install()?;
    let tmp = tempfile::tempdir()?;
    let fixture = &Fixture::new(cell.n, cell.history);
    let epoch = Instant::now();
    let runs = thread::scope(|scope| -> Result<Vec<_>> {
        let gates = [mpsc::channel(), mpsc::channel()];
        let mut handles = Vec::new();
        for worker in 0..cell.width {
            let path = tmp.path().join(format!("store-{worker}"));
            let mode = &cell.mode;
            let ready = [gates[0].0.clone(), gates[1].0.clone()];
            handles.push(scope.spawn(move || {
                run(worker, &path, mode, fixture, epoch, ready)
                    .with_context(|| format!("worker {worker}"))
            }));
        }
        for (sender, receiver) in gates {
            drop(sender);
            let ready: Vec<_> = receiver.into_iter().collect();
            if ready.len() == cell.width {
                for go in ready {
                    go.send(())?;
                }
            }
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().expect("worker panicked").transpose())
            .collect()
    })?;
    ensure!(runs.len() == cell.width, "incomplete run");
    let mut workers = Vec::new();
    for Run {
        mut lab,
        replies,
        report,
    } in runs
    {
        let full = fixture
            .verify(&mut lab, replies)
            .with_context(|| format!("verify worker {}", report.worker))?;
        workers.push((report, full));
    }
    let records = workers
        .iter()
        .flat_map(|(report, _)| &report.stages)
        .filter(|s| s.op == "record");
    let start = records.clone().map(|s| s.start_ns).min().unwrap();
    let end = records.map(|s| s.start_ns + s.wall_ns).max().unwrap();
    let count = cell.history * cell.width;
    tmp.close()?;
    println!(
        "{}",
        json!({
            "cell": cell,
            "recording": {"count": count, "wall_ns": end - start, "records_per_second": count as f64 * 1e9 / (end - start) as f64},
            "verified_per_worker": {"versions": fixture.tip() + 3, "full_snapshots": workers[0].1},
            "workers": workers.into_iter().map(|(report, _)| report).collect::<Vec<_>>(),
        })
    );
    Ok(())
}
