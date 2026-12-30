//! One process per measured cell, followed by an independent process for the
//! restart audit. The parent owns the temporary directory and the input trace.
use crate::{
    SCRATCH,
    backend::{self, Backend},
    meter,
    record::{Record, Rows},
    sizes,
    trace::Trace,
};
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    thread,
    time::Instant,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    action: String,
    n: usize,
    k: usize,
    w: usize,
    steps: usize,
    mode: String,
    independent: bool,
    limit: usize,
    wait_us: u64,
}

// Bytes attributed by Darwin to this process. This is not a count of NAND
// program operations; buffered I/O and delayed writeback have different scopes.
fn usage() -> Result<(u64, u64, i64)> {
    // SAFETY: both structs have the requested Darwin layout and are writable.
    unsafe {
        let mut disk: libc::rusage_info_v2 = std::mem::zeroed();
        let mut cpu: libc::rusage = std::mem::zeroed();
        if libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, (&raw mut disk).cast()) != 0
            || libc::getrusage(libc::RUSAGE_SELF, &mut cpu) != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let us = |t: libc::timeval| (t.tv_sec * 1_000_000 + i64::from(t.tv_usec)) as u64;
        Ok((
            disk.ri_diskio_byteswritten,
            us(cpu.ru_utime) + us(cpu.ru_stime),
            cpu.ru_maxrss,
        ))
    }
}

fn clone_seed(src: &Path, dst: &Path) -> Result<()> {
    let src = CString::new(src.as_os_str().as_encoded_bytes())?;
    let dst = CString::new(dst.as_os_str().as_encoded_bytes())?;
    // SAFETY: both strings live through the call. Only clone a CLOSED store
    // within a new trial. Fail rather than silently copying many full DBs.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn root() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    ensure!(
        cwd.parent() == Some(Path::new(SCRATCH).canonicalize()?.as_path())
            && cwd
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("storage-tmp-"),
        "run through selection.py"
    );
    Ok(cwd)
}

impl Spec {
    fn dir(&self, who: usize) -> PathBuf {
        Path::new("trial").join(if self.independent { who } else { 0 }.to_string())
    }
    fn open(&self, i: usize, w: usize) -> Result<Vec<Backend>> {
        backend::workers(&self.dir(i), &self.mode, w, self.limit, self.wait_us)
    }
    fn count(&self) -> usize {
        if self.independent { self.w } else { 1 }
    }

    fn setup(&self, seed: Record, branches: Vec<Record>) -> Result<Vec<Backend>> {
        fs::create_dir("trial")?;
        fs::create_dir(self.dir(0))?;
        let seed = Arc::new(seed);
        ensure!(self.open(0, 1)?.remove(0).write(&seed)?);
        drop(seed);
        for who in 1..self.count() {
            clone_seed(&self.dir(0), &self.dir(who))?;
        }
        let mut writers: Vec<Backend> = Vec::new();
        for (who, branch) in branches.into_iter().take(self.w).enumerate() {
            if !self.independent && who > 0 {
                ensure!(writers[0].write(&Arc::new(branch))?);
            } else {
                let mut writer = self.open(who, 1)?.remove(0);
                ensure!(writer.write(&Arc::new(branch))?);
                writers.push(writer);
            }
        }
        // Cold-open all actual writers after the identical seed and branch setup.
        drop(writers);
        let mut writers = Vec::new();
        for i in 0..self.count() {
            writers.extend(self.open(i, self.w / self.count())?);
        }
        Ok(writers)
    }

    fn audit(&self, trace: Trace) -> Result<Value> {
        let mut rows = 0;
        let mut start_us = 0;
        let mut scan_us = 0;
        let first: Vec<_> = trace
            .changes
            .into_iter()
            .take(self.w)
            .map(|series| {
                series
                    .into_iter()
                    .take(self.steps)
                    .map(Arc::new)
                    .collect::<Vec<_>>()
            })
            .collect();
        for i in 0..self.count() {
            let start = Instant::now();
            let mut reopened = self.open(i, 1)?.remove(0);
            ensure!(!reopened.write(&first[i][0])?, "lost first receipt");
            start_us += start.elapsed().as_micros();
            drop(reopened);
            let mut expected = Rows::new();
            let mut add =
                |r: &Record| expected.extend(r.rows().map(|(k, v)| (k.clone(), v.clone())));
            add(&trace.seed);
            for (who, series) in first.iter().enumerate() {
                if self.independent && who != i {
                    continue;
                }
                add(&trace.branches[who]);
                for r in series {
                    add(r);
                }
            }
            let start = Instant::now();
            let actual = backend::load(&self.dir(i), &self.mode)?;
            scan_us += start.elapsed().as_micros();
            ensure!(
                expected == actual,
                "{}: store {i} differs after restart",
                self.mode
            );
            rows += actual.len();
        }
        Ok(json!({"verified":true,"rows":rows,"reopen_sum_us":start_us,"load_sum_us":scan_us}))
    }

    // Separate diagnostic: join all writers before reading process-wide I/O.
    // Re-spawning adds overhead but a failed write cannot strand peers at the
    // next boundary. Never splice these observations into a continuous run.
    fn intervals(&self, trace: Trace) -> Result<Value> {
        const WINDOW: usize = 256;
        let mut writers = self.setup(trace.seed, trace.branches)?;
        let changes: Vec<Vec<_>> = trace
            .changes
            .into_iter()
            .map(|s| s.into_iter().map(Arc::new).collect())
            .collect();
        ensure!(changes.len() == self.w && changes.iter().all(|s| s.len() == self.steps));
        let mut samples = vec![Vec::with_capacity(self.steps); self.w];
        let mut intervals = Vec::new();
        let mut logical = 0;
        let before = writers[0].stats();
        let mut stats = before.clone();
        meter::reset();
        let disk0 = usage()?.0;
        let start = Instant::now();
        let (mut prev_disk, mut prev_time) = (disk0, start);
        for step in (WINDOW..=self.steps).step_by(WINDOW) {
            let gate = &Barrier::new(self.w);
            thread::scope(|scope| -> Result<()> {
                let mut jobs = Vec::new();
                for ((writer, series), times) in writers.iter_mut().zip(&changes).zip(&mut samples)
                {
                    jobs.push(scope.spawn(move || -> Result<()> {
                        gate.wait();
                        for r in &series[step - WINDOW..step] {
                            let now = Instant::now();
                            ensure!(writer.write(r)?, "unexpected replay");
                            times.push(now.elapsed().as_nanos() as u64);
                        }
                        Ok(())
                    }));
                }
                for job in jobs {
                    job.join().expect("writer panic")?;
                }
                Ok(())
            })?;
            let bytes: usize = changes
                .iter()
                .flat_map(|s| &s[step - WINDOW..step])
                .flat_map(|r| r.rows())
                .map(|(k, v)| k.len() + v.len())
                .sum();
            logical += bytes;
            stats = writers[0].stats();
            let disk = usage()?.0;
            let stamp = Instant::now();
            intervals.push(json!({"step":step,"stats":stats,"logical_bytes":bytes,
                "device_bytes":disk.checked_sub(prev_disk).ok_or_else(|| anyhow::anyhow!("disk counter regressed"))?,
                "elapsed_ns":(stamp-prev_time).as_nanos()}));
            (prev_disk, prev_time) = (disk, stamp);
        }
        Ok(
            json!({"samples_ns":samples,"intervals":intervals,"records":self.w*self.steps,
            "elapsed_ns":(prev_time-start).as_nanos(),"meter":meter::snapshot(),
            "before":[before],"after":[stats],"device_bytes":prev_disk-disk0,"logical_bytes":logical}),
        )
    }

    fn measure(&self, trace: Trace) -> Result<Value> {
        let setup = Instant::now();
        let mut writers = self.setup(trace.seed, trace.branches)?;
        let setup_us = setup.elapsed().as_micros();
        let changes: Vec<Vec<_>> = trace
            .changes
            .into_iter()
            .take(self.w)
            .map(|series| series.into_iter().take(self.steps).map(Arc::new).collect())
            .collect();
        let logical: usize = changes
            .iter()
            .flatten()
            .flat_map(|r| r.rows())
            .map(|(k, v)| k.len() + v.len())
            .sum();
        let barrier = &Barrier::new(self.w + 1);
        let stats = |writers: &[Backend]| {
            writers
                .iter()
                .take(self.count())
                .map(Backend::stats)
                .collect::<Vec<_>>()
        };
        let before = stats(&writers);
        let (time, samples, writer_elapsed, windows, meters, disk, cpu, peak) = thread::scope(
            |scope| -> Result<_> {
                let mut jobs = vec![];
                for (writer, series) in writers.iter_mut().zip(&changes) {
                    jobs.push(scope.spawn(move || -> Result<_> {
                        let mut samples = Vec::with_capacity(series.len());
                        barrier.wait();
                        barrier.wait();
                        let mut last = Instant::now();
                        let mut windows = Vec::new();
                        for r in series {
                            let now = Instant::now();
                            ensure!(writer.write(r)?, "unexpected replay");
                            last = Instant::now();
                            samples.push((last - now).as_nanos() as u64);
                            if series.len() >= 4096 && samples.len().is_multiple_of(256) {
                                windows.push((last, samples.len(), writer.stats(), usage()?.0));
                            }
                        }
                        Ok((last, samples, windows))
                    }));
                }
                barrier.wait();
                // Release the waiting workers even if gathering counters fails.
                let usage0 = usage();
                meter::reset();
                let start = Instant::now();
                barrier.wait();
                let (disk0, cpu0, _) = usage0?;
                let mut samples = vec![];
                let mut last = start;
                let mut windows = vec![];
                let mut writer_elapsed = vec![];
                for (who, job) in jobs.into_iter().enumerate() {
                    let (end, times, observations) = job.join().expect("writer panic")?;
                    writer_elapsed.push((end - start).as_nanos());
                    for (stamp, step, stats, bytes) in observations {
                        windows.push(json!({"writer":who,"step":step,"ns":(stamp-start).as_nanos(),"stats":stats,"device_bytes":bytes-disk0}));
                    }
                    last = last.max(end);
                    samples.push(times);
                }
                let meters = meter::snapshot();
                let (disk, cpu, peak) = usage()?;
                Ok((
                    (last - start).as_nanos(),
                    samples,
                    writer_elapsed,
                    windows,
                    meters,
                    disk - disk0,
                    cpu - cpu0,
                    peak,
                ))
            },
        )?;
        let after = stats(&writers);
        drop(writers);
        let (bytes, allocated) = sizes(Path::new("trial"))?;
        let mut sorted: Vec<_> = samples.iter().flatten().copied().collect();
        sorted.sort_unstable();
        let percentile = |p: usize| sorted[(sorted.len() * p).div_ceil(100) - 1];
        Ok(
            json!({"samples_ns":samples,"writer_elapsed_ns":writer_elapsed,"windows":windows,"elapsed_ns":time,"records":sorted.len(),"per_s":1e9*sorted.len() as f64/time as f64,
            "p50_ns":percentile(50),"p95_ns":percentile(95),"p99_ns":percentile(99),"max_ns":percentile(100),
            "setup_us":setup_us,"meter":meters,"before":before,"after":after,"logical_bytes":logical,"device_bytes":disk,
            "cpu_us":cpu,"peak_rss_bytes":peak,"bytes":bytes,"allocated_bytes":allocated}),
        )
    }
}

pub fn run(spec: &str) -> Result<()> {
    let s: Spec = serde_json::from_str(spec)?;
    ensure!(
        [4000, 40000, 400000].contains(&s.n)
            && [1, 2, 10].contains(&s.k)
            && (1..=32).contains(&s.w)
            && (1..=4096).contains(&s.steps)
    );
    ensure!(
        backend::MODES.contains(&s.mode.as_str())
            && (1..=32).contains(&s.limit)
            && s.wait_us <= 1000
    );
    let input = root()?.join("input");
    let intervals = option_env!("SELECTION_INTERVALS") == Some("1");
    if intervals {
        ensure!(
            option_env!("SELECTION_ROCKS_MAINTENANCE") == Some("1")
                && (s.n, s.k, s.w, s.steps) == (40000, 2, 4, 4096)
                && s.mode == "rocksdb"
                && !s.independent
                && (s.limit, s.wait_us) == (1, 0),
            "not a shared RocksDB long diagnostic"
        );
    }
    if s.action == "prepare" {
        let trace = Trace::generate_k(s.n, s.w, s.steps, s.k)?;
        let body = postcard::to_allocvec(&trace)?;
        use io::Write;
        fs::File::create_new(input)?.write_all(&body)?;
        println!(
            "{}",
            json!({"input_bytes":body.len(),"sha256":format!("{:x}",Sha256::digest(&body))})
        );
        return Ok(());
    }
    let body = fs::read(input)?;
    let hash = format!("{:x}", Sha256::digest(&body));
    let trace: Trace = postcard::from_bytes(&body)?;
    drop(body);
    ensure!(trace.files == s.n && trace.changes.len() >= s.w && trace.changes[0].len() >= s.steps);
    let mut row = match s.action.as_str() {
        "audit" => s.audit(trace)?,
        "measure" if intervals => s.intervals(trace)?,
        "measure" => s.measure(trace)?,
        _ => bail!("unknown action"),
    };
    row["sha256"] = json!(hash);
    println!("{row}");
    Ok(())
}
