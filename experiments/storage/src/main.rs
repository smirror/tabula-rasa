mod log;
mod record;
mod store;

use anyhow::{Result, ensure};
use record::{Rows, prepare};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};
use store::MODES;

const SCRATCH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/p9");

fn scratch() -> Result<tempfile::TempDir> {
    let parent = Path::new(SCRATCH);
    fs::create_dir_all(parent)?;
    Ok(tempfile::Builder::new()
        .prefix("storage-tmp-")
        .tempdir_in(parent)?)
}

fn contents(who: usize, step: usize, path: u8) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4096);
    for block in 0..128 {
        bytes.extend(Sha256::digest(format!("{who}/{step}/{path}/{block}")));
    }
    bytes
}

fn sizes(dir: &Path) -> Result<(u64, u64)> {
    let (mut bytes, mut allocated) = (0, 0);
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = path.symlink_metadata()?;
        let (len, blocks) = if meta.is_dir() {
            sizes(&path)?
        } else {
            (meta.len(), meta.blocks() * 512)
        };
        bytes += len;
        allocated += blocks;
    }
    Ok((bytes, allocated))
}

fn audit(dir: &Path, mode: &str, w: usize, k: u8, steps: usize) -> Result<()> {
    let mut expected = Rows::new();
    for who in 0..w {
        let mut tip = None;
        for step in 0..steps {
            let (record, next) =
                prepare(who, step, k, tip.as_ref(), |p| Ok(contents(who, step, p)))?;
            expected.extend(record.objects);
            expected.extend([record.tip, record.receipt]);
            tip = Some(next);
        }
        if mode == "redb" {
            ensure!(
                store::load(dir, mode, who)? == expected,
                "w{who} audit failed"
            );
            expected.clear();
        }
    }
    if mode != "redb" {
        ensure!(
            store::load(dir, mode, 0)? == expected,
            "{mode} audit failed"
        );
    }
    Ok(())
}

fn cell(mode: &str, w: usize, k: u8, steps: usize, round: usize) -> Result<Value> {
    let tmp = scratch()?;
    let dir = tmp.path().join("store");
    fs::create_dir(&dir)?;
    let input = |who, step, path| tmp.path().join(format!("{who}-{step}-{path}"));
    for who in 0..w {
        for step in 0..steps {
            for path in b'a'..b'a' + k {
                fs::write(input(who, step, path), contents(who, step, path))?;
            }
        }
    }
    let mut writers = store::workers(&dir, mode, w)?;
    let barrier = &Barrier::new(w + 1);
    let (elapsed, mut times) = thread::scope(|scope| -> Result<_> {
        let mut jobs = Vec::new();
        for (who, writer) in writers.iter_mut().enumerate() {
            jobs.push(scope.spawn(move || -> Result<_> {
                let mut samples = Vec::with_capacity(steps);
                let mut tip = None;
                barrier.wait(); // ready
                barrier.wait(); // go
                for step in 0..steps {
                    let start = Instant::now();
                    let (record, next) = prepare(who, step, k, tip.as_ref(), |p| {
                        Ok(fs::read(input(who, step, p))?)
                    })?;
                    ensure!(writer.write(&record)?, "unexpected replay");
                    let end = Instant::now();
                    samples.push((end, end - start));
                    tip = Some(next);
                }
                Ok(samples)
            }));
        }
        barrier.wait();
        let start = Instant::now();
        barrier.wait();
        let mut times = Vec::with_capacity(w * steps);
        let mut last = start;
        for job in jobs {
            for (end, time) in job.join().expect("worker panic")? {
                last = last.max(end);
                times.push(time);
            }
        }
        Ok((last - start, times))
    })?;
    drop(writers);
    let (bytes, allocated) = sizes(&dir)?;
    if cfg!(test) {
        audit(&dir, mode, w, k, steps)?;
    } else {
        // The verifier must not inherit a database handle or an in-memory index.
        let status = Command::new(std::env::current_exe()?)
            .current_dir(tmp.path())
            .arg("--audit")
            .arg(serde_json::to_string(&(mode, w, k, steps))?)
            .status()?;
        ensure!(status.success(), "{mode} failed restart audit");
    }
    tmp.close()?;
    times.sort_unstable();
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let percentile = |p: usize| us(times[(times.len() * p).div_ceil(100) - 1]);
    Ok(
        json!({"mode":mode, "round":round, "w":w, "k":k, "records":times.len(),
        "p50_us":percentile(50), "p95_us":percentile(95), "total_us":us(elapsed),
        "records_per_s":times.len() as f64 / elapsed.as_secs_f64(), "bytes":bytes,
        "allocated_bytes":allocated, "verified":true}),
    )
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag, spec] if flag == "--audit" => {
            let cwd = std::env::current_dir()?;
            ensure!(cwd.parent() == Some(Path::new(SCRATCH).canonicalize()?.as_path()));
            ensure!(
                cwd.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("storage-tmp-")
            );
            let (mode, w, k, steps): (&str, usize, u8, usize) = serde_json::from_str(spec)?;
            ensure!(MODES.contains(&mode) && w <= 16 && k <= 10 && steps <= 20);
            return audit(Path::new("store"), mode, w, k, steps);
        }
        [flag] if flag == "--smoke" => {
            for mode in MODES {
                cell(mode, 2, 2, 2, 0)?;
            }
            return Ok(());
        }
        [flag] if flag == "--matrix" => (),
        _ => anyhow::bail!("usage: p9-storage --smoke | --matrix"),
    }
    for round in 1..=3 {
        let mut order = MODES;
        order.rotate_left(round - 1);
        for w in [1, 4, 16] {
            for k in [1, 2, 10] {
                for mode in order {
                    println!("{}", cell(mode, w, k, 20, round)?);
                }
                order.rotate_left(1);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
