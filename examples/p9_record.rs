//! cargo run --locked --release --example p9_record -- 4000 2 4 --api p9 --trials 5
//! P9_SEED optionally names a persistent hub DB. Use a separate path per N.
//! stdout: JSONL. W independent partial replicas, one closed loop per replica.
//! Only the hub retains history. Each worker fetches K paths at its tip once.
//! elapsed_us: first work::read through durable reply, excluding editor writes.
//! record_us includes reread_us, lock_wait_us and SQLite VFS writes/syncs.
//! P9 fuses confirmation into record_us (see stats.record_prepare_us).
use anyhow::{Result, ensure};
use clap::{Parser, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};
use tabula_rasa::{Change, File, Repo, Stats, Tip, work};

const HISTORY: usize = 32;

#[derive(Clone, Copy, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Api {
    P8,
    P9,
}

#[derive(Parser, Serialize)]
struct Cell {
    n: usize,
    k: usize,
    w: usize,
    #[arg(long, default_value = "p8")]
    api: Api,
    #[arg(long, default_value_t = 5)]
    trials: usize,
    #[arg(long, default_value_t = 21)]
    rounds: usize,
}

#[cfg(target_os = "macos")]
fn cpu_ns() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    // Darwin CLOCK_THREAD_CPUTIME_ID, no pointer arguments.
    Some(unsafe { clock_gettime_nsec_np(16) })
}
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn cpu_ns() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut [i64; 2]) -> i32;
    }
    let mut ts = [0; 2];
    // Linux CLOCK_THREAD_CPUTIME_ID; timespec is two longs on LP64.
    (unsafe { clock_gettime(3, &mut ts) } == 0).then(|| (ts[0] * 1_000_000_000 + ts[1]) as u64)
}
#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_pointer_width = "64")
)))]
fn cpu_ns() -> Option<u64> {
    None
}

// Count SQLite's requests, not physical device traffic or system calls. The
// bundled unix VFS still performs all I/O, locking and durability operations.
mod vfs {
    use anyhow::{Result, ensure};
    use rusqlite::ffi::{self, sqlite3_file, sqlite3_io_methods, sqlite3_vfs};
    use std::{
        cell::Cell,
        ffi::{c_char, c_void},
        time::Instant,
    };

    #[derive(Default, Clone, Copy, serde::Serialize)]
    pub struct Io {
        reads: u64,
        read_bytes: u64,
        read_ns: u64,
        writes: u64,
        write_bytes: u64,
        write_ns: u64,
        syncs: u64,
        sync_ns: u64,
    }
    thread_local! { static IO: Cell<Io> = Cell::default(); }
    pub fn take() -> Io {
        IO.take()
    }

    // SQLite owns each file from successful xOpen through xClose. Only our
    // callbacks cast pMethods back to this allocation (first field, repr C).
    #[repr(C)]
    struct Probe {
        methods: sqlite3_io_methods,
        original: *const sqlite3_io_methods,
    }
    unsafe fn original(f: *mut sqlite3_file) -> &'static sqlite3_io_methods {
        // The bundled unix VFS uses static const method tables.
        unsafe { &*(*(*f).pMethods.cast::<Probe>()).original }
    }
    unsafe extern "C" fn close(f: *mut sqlite3_file) -> i32 {
        unsafe {
            let probe = Box::from_raw((*f).pMethods.cast_mut().cast::<Probe>());
            (*f).pMethods = probe.original;
            ((*probe.original).xClose.unwrap())(f)
        }
    }
    unsafe extern "C" fn read(f: *mut sqlite3_file, buf: *mut c_void, n: i32, off: i64) -> i32 {
        let start = Instant::now();
        let rc = unsafe { (original(f).xRead.unwrap())(f, buf, n, off) };
        let mut io = IO.get();
        io.read_ns += start.elapsed().as_nanos() as u64;
        io.reads += 1;
        io.read_bytes += n as u64;
        IO.set(io);
        rc
    }
    unsafe extern "C" fn write(f: *mut sqlite3_file, buf: *const c_void, n: i32, off: i64) -> i32 {
        let start = Instant::now();
        let rc = unsafe { (original(f).xWrite.unwrap())(f, buf, n, off) };
        let mut io = IO.get();
        io.write_ns += start.elapsed().as_nanos() as u64;
        io.writes += 1;
        io.write_bytes += n as u64;
        IO.set(io);
        rc
    }
    unsafe extern "C" fn sync(f: *mut sqlite3_file, flags: i32) -> i32 {
        let start = Instant::now();
        let rc = unsafe { (original(f).xSync.unwrap())(f, flags) };
        let mut io = IO.get();
        io.syncs += 1;
        io.sync_ns += start.elapsed().as_nanos() as u64;
        IO.set(io);
        rc
    }
    unsafe extern "C" fn open(
        _: *mut sqlite3_vfs,
        path: *const c_char,
        f: *mut sqlite3_file,
        flags: i32,
        out: *mut i32,
    ) -> i32 {
        unsafe {
            let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
            let rc = ((*unix).xOpen.unwrap())(unix, path, f, flags, out);
            if rc == ffi::SQLITE_OK {
                let original = (*f).pMethods;
                let methods = sqlite3_io_methods {
                    xRead: Some(read),
                    xWrite: Some(write),
                    xSync: Some(sync),
                    xClose: Some(close),
                    ..*original
                };
                (*f).pMethods = Box::into_raw(Box::new(Probe { methods, original })).cast();
            }
            rc
        }
    }
    pub fn install() -> Result<()> {
        // Register once before opening any DB or starting threads. SQLite
        // retains the VFS pointer for the lifetime of this standalone process.
        unsafe {
            let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
            ensure!(
                !unix.is_null() && unix == ffi::sqlite3_vfs_find(std::ptr::null()),
                "expected default unix VFS"
            );
            let probe = Box::new(sqlite3_vfs {
                zName: c"p9-count".as_ptr(),
                xOpen: Some(open),
                ..*unix
            });
            ensure!(
                ffi::sqlite3_vfs_register(Box::into_raw(probe), 1) == ffi::SQLITE_OK,
                "VFS registration failed"
            );
        }
        Ok(())
    }
}

fn path(i: usize) -> String {
    format!("docs/{:03}/{:03}", i / 1000, i % 1000)
}
fn seed(source: &Repo, n: usize) -> Result<String> {
    for i in 0..HISTORY {
        let range = if i == 0 { 0..n } else { n - 1..n };
        let value = |p: &str| File::plain(format!("{p}:{i:02}\n").into_bytes());
        let edits = range
            .map(path)
            .map(|p| Change::Put(p.clone(), value(&p)))
            .collect();
        let plan = source.confirm("work", edits)?;
        source.record(&plan, &[], &format!("seed-{i}"), "seed", |p| Ok(value(p)))?;
    }
    let tip = source.tip("work")?;
    ensure!(tip.generation == HISTORY as i64, "incomplete hub history");
    Ok(tip.head)
}

struct Worker {
    db: PathBuf,
    dir: PathBuf,
    paths: Vec<String>,
    who: usize,
}
#[derive(Default, Serialize)]
struct Stages {
    read_us: u128,
    confirm_us: u128,
    record_us: u128,
    reread_us: u128,
    file_reads: usize,
    file_read_bytes: usize,
    edit_writes: usize,
    edit_bytes: usize,
    edit_us: u128,
}
struct Sample {
    begin: Instant,
    end: Instant,
    cpu_us: Option<u64>,
    stages: Stages,
    stats: Stats,
    io: vfs::Io,
    reply: Result<Tip>,
}

impl Worker {
    fn value(&self, p: &str, i: usize) -> Vec<u8> {
        format!("{p}:worker-{:02}:{i:06}\n", self.who).into_bytes()
    }
    fn edit(&self, i: usize, m: &mut Stages) -> Result<()> {
        for p in &self.paths {
            let data = self.value(p, i);
            fs::write(self.dir.join(p), &data)?;
            m.edit_writes += 1;
            m.edit_bytes += data.len();
        }
        Ok(())
    }
    fn save(&self, api: Api, repo: &Repo, request: &str, m: &mut Stages) -> Result<Tip> {
        let mut read = |p: &str| {
            let file = work::read(&self.dir, p)?;
            m.file_reads += 1;
            m.file_read_bytes += file.data.len();
            Ok(file)
        };
        let start = Instant::now();
        let edits = self
            .paths
            .iter()
            .map(|p| Ok(Change::Put(p.clone(), read(p)?)))
            .collect::<Result<_>>();
        m.read_us = start.elapsed().as_micros();
        let mut reread = Duration::ZERO;
        let reread_file = |p: &str| {
            let t = Instant::now();
            let f = read(p);
            reread += t.elapsed();
            f
        };
        let start;
        let result = match api {
            Api::P8 => {
                let confirm = Instant::now();
                let plan = repo.confirm("task", edits?);
                m.confirm_us = confirm.elapsed().as_micros();
                start = Instant::now();
                repo.record(&plan?, &[], request, "update", reread_file)
            }
            Api::P9 => {
                start = Instant::now();
                let expected = repo.tip("task")?;
                repo.record_fast("task", &expected, edits?, request, "update", reread_file)
            }
        };
        m.record_us = start.elapsed().as_micros();
        m.reread_us = reread.as_micros();
        result
    }
    fn run(&self, repo: &Repo, cell: &Cell, gate: &Barrier) -> Vec<Sample> {
        let mut rows = Vec::with_capacity(cell.rounds);
        for i in 0..cell.rounds {
            let request = format!("op-{i:06}");
            let mut stages = Stages::default();
            let edit = Instant::now();
            let edited = self.edit(i, &mut stages);
            stages.edit_us = edit.elapsed().as_micros();
            repo.take_stats();
            vfs::take();
            // Even an editor error must not strand the other workers.
            if i == 0 {
                gate.wait();
            }
            let cpu = cpu_ns();
            let begin = Instant::now();
            let reply = edited.and_then(|()| self.save(cell.api, repo, &request, &mut stages));
            let end = Instant::now();
            let cpu_us = cpu_ns().zip(cpu).map(|(end, start)| (end - start) / 1000);
            let failed = reply.is_err();
            rows.push(Sample {
                begin,
                end,
                cpu_us,
                stages,
                stats: repo.take_stats(),
                io: vfs::take(),
                reply,
            });
            if failed {
                break;
            }
        }
        rows
    }
    fn verify(&self, base: &str, rows: &[Sample]) -> Result<()> {
        let repo = Repo::open(&self.db)?;
        let mut head = base;
        let mut generation = 0;
        for (i, row) in rows.iter().enumerate() {
            let Ok(tip) = &row.reply else {
                break;
            };
            let commit = repo.commit(&tip.head)?;
            ensure!(
                tip.generation == i as i64 + 1 && commit.parents == [head],
                "broken history"
            );
            for p in &self.paths {
                ensure!(
                    repo.read(&tip.head, p)? == File::plain(self.value(p, i)),
                    "mixed edit"
                );
            }
            head = &tip.head;
            generation = tip.generation;
        }
        let tip = repo.tip("task")?;
        ensure!(tip.head == head && tip.generation == generation, "lost tip");
        Ok(())
    }
}

fn trial(cell: &Cell, trial: usize, root: &Path, source: &Repo, base: &str) -> Result<()> {
    let start = Instant::now();
    let tmp = tempfile::tempdir_in(root)?;
    let mut workers = vec![];
    for who in 0..cell.w {
        let worker = Worker {
            db: tmp.path().join(format!("db-{who}")),
            dir: tmp.path().join(format!("view-{who}")),
            paths: (who * cell.k..(who + 1) * cell.k).map(path).collect(),
            who,
        };
        let repo = Repo::init(&worker.db)?;
        repo.fetch_paths(source, base, &worker.paths)?;
        let commit = repo.commit(base)?;
        ensure!(
            commit.parents.len() == 1 && repo.commit(&commit.parents[0]).is_err(),
            "fetched hub history"
        );
        ensure!(
            repo.read(base, &path(cell.n - 1)).is_err(),
            "not a partial store"
        );
        repo.branch("task", base)?;
        repo.view("task")?
            .expand(&repo, &worker.dir, &worker.paths)?;
        drop(repo);
        workers.push((Repo::open(&worker.db)?, worker));
    }
    let setup_us = start.elapsed().as_micros();
    let gate = Barrier::new(cell.w);
    let runs = thread::scope(|scope| {
        let mut handles = vec![];
        for (repo, worker) in workers {
            let gate = &gate;
            handles.push(scope.spawn(move || {
                let rows = worker.run(&repo, cell, gate);
                // Delay connection close (and checkpoint) until everyone finishes.
                (repo, worker, rows)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("worker panicked"))
            .collect::<Vec<_>>()
    });
    let first = runs.iter().map(|(_, _, rows)| rows[0].begin).min().unwrap();
    let last = runs
        .iter()
        .map(|(_, _, rows)| rows.last().unwrap().end)
        .max()
        .unwrap();
    let mut failures = 0;
    let mut completed = 0;
    let mut errors = vec![];
    for (repo, worker, rows) in runs {
        drop(repo);
        for (i, row) in rows.iter().enumerate() {
            let error = row.reply.as_ref().err().map(|e| format!("{e:#}"));
            completed += usize::from(error.is_none());
            failures += usize::from(error.is_some());
            println!(
                "{}",
                json!({"op":"record", "api":cell.api,"n":cell.n,"k":cell.k,"w":cell.w,
                "trial":trial,"who":worker.who,"i":i,"first":i==0,"start_us":(row.begin-first).as_micros(),
                "elapsed_us":(row.end-row.begin).as_micros(),"cpu_us":row.cpu_us,"cpu_scope":"thread",
                "stages":row.stages,"stats":row.stats,"sqlite_vfs":row.io,"error":error})
            );
        }
        if let Err(e) = worker.verify(base, &rows) {
            errors.push(format!("worker {}: {e:#}", worker.who));
        }
    }
    println!(
        "{}",
        json!({"op":"trial","cell":cell,"trial":trial,"hub_history":HISTORY,"fetched_versions":1,"setup_us":setup_us,
        "wall_us":(last-first).as_micros(),"completed":completed,"failed":failures,
        "skipped":cell.w*cell.rounds-completed-failures,"verification_errors":errors,
        "io_scope":"work::read and editor payloads; SQLite xRead/xWrite requests and xSync, not OS calls or device IO"})
    );
    ensure!(
        completed == cell.w * cell.rounds && errors.is_empty(),
        "incomplete or invalid trial"
    );
    tmp.close()?;
    Ok(())
}
fn main() -> Result<()> {
    let cell = Cell::parse();
    ensure!(
        matches!(cell.n, 4000 | 40000 | 400000)
            && matches!(cell.k, 1 | 2 | 10)
            && matches!(cell.w, 1 | 4 | 16)
            && cell.rounds > 0
            && cell.trials > 0,
        "invalid cell or repetition count"
    );
    vfs::install()?;
    fs::create_dir_all("target/p9")?;
    let tmp = tempfile::Builder::new()
        .prefix(&format!("record-{}-", std::process::id()))
        .tempdir_in("target/p9")?;
    let start = Instant::now();
    let hub = std::env::var_os("P9_SEED")
        .map(PathBuf::from)
        .unwrap_or_else(|| tmp.path().join("source"));
    let (source, base) = if hub.try_exists()? {
        let source = Repo::open(&hub)?;
        let tip = source.tip("work")?;
        ensure!(tip.generation == HISTORY as i64, "incomplete hub history");
        (source, tip.head)
    } else {
        let source = Repo::init(&hub)?;
        let base = seed(&source, cell.n)?;
        (source, base)
    };
    println!(
        "{}",
        json!({"op":"seed","cell":cell,"hub_history":HISTORY,"elapsed_us":start.elapsed().as_micros(),"sqlite":rusqlite::version(),
            "os":std::env::consts::OS,"arch":std::env::consts::ARCH,"revision_label":std::env::var("P9_REVISION").ok()})
    );
    for i in 1..=cell.trials {
        trial(&cell, i, tmp.path(), &source, &base)?;
    }
    drop(source);
    tmp.close()?;
    Ok(())
}
