use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::fd::AsRawFd,
    path::Path,
    time::Instant,
};

const APPENDS: usize = 128;
const BYTES: usize = 4096;

#[derive(Clone, Copy)]
enum Mode {
    Sqlite(Option<bool>),
    SyncAll,
    SyncData,
    Fsync,
    FullFsync,
}

pub fn run() -> Result<()> {
    use Mode::*;
    let mut modes = [
        ("sqlite_full", Sqlite(None)),
        ("sqlite_full_fullfsync_off", Sqlite(Some(false))),
        ("sqlite_full_fullfsync_on", Sqlite(Some(true))),
        ("sync_all", SyncAll),
        ("sync_data", SyncData),
        ("fsync", Fsync),
        ("F_FULLFSYNC", FullFsync),
    ];
    let payloads: Vec<_> = (0..APPENDS).map(|i| crate::contents(0, i, 0)).collect();
    ensure!(payloads.iter().all(|p| p.len() == BYTES));
    for round in 1..=3 {
        for (name, mode) in modes {
            let dir = crate::scratch()?;
            let path = dir.path().join("probe");
            let mut result = match mode {
                Sqlite(full) => sqlite(&path, &payloads, full),
                _ => file(&path, &payloads, mode),
            }
            .with_context(|| format!("{name}, round {round}"))?;
            result["mode"] = json!(name);
            result["round"] = json!(round);
            println!("{result}");
        }
        modes.rotate_left(1);
    }
    Ok(())
}

fn measure(payloads: &[Vec<u8>], mut append: impl FnMut(&[u8]) -> Result<()>) -> Result<Value> {
    let mut samples = Vec::with_capacity(APPENDS);
    crate::meter::reset();
    let start = Instant::now();
    for bytes in payloads {
        let before = Instant::now();
        append(bytes)?;
        samples.push(before.elapsed().as_nanos());
    }
    let time_ns = start.elapsed().as_nanos();
    let meter = crate::meter::snapshot();
    let mut sorted = samples.clone();
    sorted.sort_unstable();
    let percentile = |p: usize| sorted[(sorted.len() * p).div_ceil(100) - 1];
    Ok(json!({
        "appends": APPENDS, "bytes_per_append": BYTES, "pragmas": null,
        "time_ns": time_ns, "samples_ns": samples, "meter": meter,
        "p50_ns": percentile(50), "p95_ns": percentile(95),
        "p99_ns": percentile(99), "max_ns": percentile(100),
    }))
}

fn pragmas(db: &Connection, full: Option<bool>) -> Result<Value> {
    let journal: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    ensure!(journal == "wal");
    // These settings are connection-local, unlike WAL mode.
    db.execute_batch("PRAGMA synchronous=FULL")?;
    if let Some(on) = full {
        db.pragma_update(None, "fullfsync", on)?;
    }
    let synchronous: i64 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    let actual: i64 = db.query_row("PRAGMA fullfsync", [], |r| r.get(0))?;
    ensure!(synchronous == 2);
    ensure!(full.is_none_or(|on| actual == i64::from(on)));
    Ok(json!({"journal_mode": journal, "synchronous": synchronous, "fullfsync": actual}))
}

fn sqlite(path: &Path, payloads: &[Vec<u8>], full: Option<bool>) -> Result<Value> {
    let db = Connection::open(path)?;
    db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    let settings = pragmas(&db, full)?;
    db.execute_batch("CREATE TABLE log (v BLOB NOT NULL)")?;
    let mut result = {
        // Each statement commits one append in SQLite autocommit mode.
        let mut insert = db.prepare("INSERT INTO log VALUES (?)")?;
        measure(payloads, |bytes| {
            insert.execute([bytes])?;
            Ok(())
        })?
    };
    db.close().map_err(|(_, err)| err)?;
    let db = Connection::open(path)?;
    ensure!(pragmas(&db, full)? == settings);
    let mut query = db.prepare("SELECT v FROM log ORDER BY rowid")?;
    let mut rows = query.query([])?;
    for expected in payloads {
        let row = rows.next()?.context("missing append")?;
        ensure!(row.get_ref(0)?.as_blob()? == expected.as_slice());
    }
    ensure!(rows.next()?.is_none());
    result["pragmas"] = settings;
    Ok(result)
}

fn file(path: &Path, payloads: &[Vec<u8>], mode: Mode) -> Result<Value> {
    let mut file = File::create_new(path)?;
    let result = measure(payloads, |bytes| {
        file.write_all(bytes)?;
        match mode {
            Mode::SyncAll => file.sync_all()?,
            Mode::SyncData => file.sync_data()?,
            Mode::Fsync | Mode::FullFsync => {
                let fd = file.as_raw_fd();
                // SAFETY: file owns this live descriptor; F_FULLFSYNC needs no argument.
                let rc = unsafe {
                    match mode {
                        Mode::Fsync => libc::fsync(fd),
                        _ => libc::fcntl(fd, libc::F_FULLFSYNC),
                    }
                };
                if rc == -1 {
                    return Err(io::Error::last_os_error().into());
                }
            }
            Mode::Sqlite(_) => unreachable!(),
        }
        Ok(())
    })?;
    drop(file);
    ensure!(fs::read(path)? == payloads.concat());
    Ok(result)
}
