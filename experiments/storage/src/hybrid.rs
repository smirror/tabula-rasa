//! Synthetic, single-owner stores only.
//! See <https://github.com/smirror/tabula-rasa/issues/28#issuecomment-8211249128>.
use crate::{
    group::Group,
    record::{Record, Rows},
    wire,
};
use anyhow::{Context, Result, ensure};
use buffa::Message;
use fjall::{OptimisticTxDatabase, PersistMode, Readable};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    process::{self, Command},
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};
use tabula_rasa::Tip;

const W: usize = 4;
const N: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(5);

fn id(kind: &str, body: &[u8]) -> String {
    format!("{kind}-{:x}", Sha256::digest(body))
}

fn change(w: usize, step: usize, paths: u8, old: Option<&Tip>) -> (wire::Changeset, Rows) {
    let mut blobs = Rows::new();
    let mut edits = Vec::new();
    for p in b'a'..b'a' + paths {
        let body = crate::contents(w, step, p);
        let after = id("blob", &body);
        blobs.insert(after.clone(), body);
        let before = step
            .checked_sub(1)
            .map(|s| id("blob", &crate::contents(w, s, p)))
            .unwrap_or_default();
        edits.push(wire::Edit {
            path: char::from(p).to_string(),
            kind: if step == 0 { 1 } else { 2 },
            detail: wire::Detail {
                before,
                after,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        });
    }
    (
        wire::Changeset {
            parents: old.into_iter().map(|t| t.head.clone()).collect(),
            edits,
            ..Default::default()
        },
        blobs,
    )
}

fn record(
    w: usize,
    step: usize,
    old: Option<&Tip>,
    c: wire::Changeset,
    mut bodies: Rows,
) -> Result<(Record, Tip)> {
    let bytes = c.encode_to_vec();
    let head = id("change", &bytes);
    let mut objects = Rows::new();
    objects.insert(
        format!("dep/{head}"),
        serde_json::to_vec(&(&c.parents, bodies.keys().collect::<Vec<_>>()))?,
    );
    bodies.insert(head.clone(), bytes);
    for (key, body) in bodies {
        objects.insert(format!("reach/{key}"), vec![1]);
        objects.insert(key, body);
    }
    let next = Tip {
        head,
        generation: (step + 1) as i64,
    };
    Ok((
        Record {
            objects,
            tip: (format!("tip/{w}"), serde_json::to_vec(&next)?),
            receipt: (
                format!("receipt/{w}/{step}"),
                serde_json::to_vec(&(old, &next))?,
            ),
            expected: old.map(serde_json::to_vec).transpose()?,
        },
        next,
    ))
}

fn fixture(w: usize, n: usize, paths: u8) -> Result<Vec<Record>> {
    let mut old = None;
    (0..n)
        .map(|s| {
            let (c, blobs) = change(w, s, paths, old.as_ref());
            let (r, next) = record(w, s, old.as_ref(), c, blobs)?;
            old = Some(next);
            Ok(r)
        })
        .collect()
}

fn open(dir: &Path, hybrid: bool) -> Result<Group> {
    fs::create_dir(dir)?;
    if hybrid {
        fs::create_dir(dir.join("cas"))?;
    }
    let group = Group::open(&dir.join("shared"), "fjall-group", 16, Duration::ZERO)?;
    File::open(dir)?.sync_all()?;
    File::open(dir.parent().context("missing scratch")?)?.sync_all()?;
    Ok(group)
}

fn body_key(k: &str) -> bool {
    k.starts_with("blob-") || k.starts_with("change-")
}

// Fixed synthetic inputs have distinct bodies. Never overwrite an existing name.
fn stage(dir: &Path, hybrid: bool, mut r: Record) -> Result<Arc<Record>> {
    if hybrid {
        let cas = dir.join("cas");
        for (k, v) in r.objects.extract_if(.., |k, _| body_key(k)) {
            ensure!(k == id("blob", &v) || k == id("change", &v));
            let mut file = File::create_new(cas.join(k))?;
            file.write_all(&v)?;
            file.sync_all()?;
        }
        File::open(cas)?.sync_all()?;
    }
    Ok(Arc::new(r))
}

fn publish(dir: &Path, hybrid: bool) -> Result<Value> {
    let group = open(dir, hybrid)?;
    let input = (0..W)
        .map(|w| fixture(w, N, 2))
        .collect::<Result<Vec<_>>>()?;
    let gate = &Barrier::new(W + 1);
    let (elapsed, mut samples) = thread::scope(|s| -> Result<_> {
        let mut jobs = Vec::new();
        for records in input {
            let group = &group;
            jobs.push(s.spawn(move || -> Result<_> {
                let mut times = Vec::with_capacity(N);
                gate.wait();
                gate.wait();
                for r in records {
                    let start = Instant::now();
                    ensure!(group.write(stage(dir, hybrid, r)?)?);
                    let end = Instant::now();
                    times.push((end, (end - start).as_nanos() as u64));
                }
                Ok(times)
            }));
        }
        gate.wait();
        let start = Instant::now();
        gate.wait();
        let mut last = start;
        let mut samples = Vec::new();
        for job in jobs {
            for (end, ns) in job.join().expect("writer panic")? {
                last = last.max(end);
                samples.push(ns);
            }
        }
        Ok((last - start, samples))
    })?;
    let stats = group.stats();
    ensure!(stats["committed"] == W * N && stats["errors"] == 0 && stats["replays"] == 0);
    samples.sort_unstable();
    Ok(
        json!({"group":stats,"elapsed_ns":elapsed.as_nanos(),"p95_ns":samples[(W*N*95).div_ceil(100)-1],"samples_ns":samples}),
    )
}

fn read_body(
    dir: &Path,
    hybrid: bool,
    key: &str,
    get: impl FnOnce(&str) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let (kind, hash) = key.split_once('-').context("bad object ID")?;
    ensure!(
        matches!(kind, "change" | "blob")
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
    );
    let bytes = if hybrid {
        fs::read(dir.join("cas").join(key))?
    } else {
        get(key)?
    };
    ensure!(key == id(kind, &bytes));
    Ok(bytes)
}

// Reconstruct from tips and decoded changes, not dep/ or reach/.
fn walk(dir: &Path, hybrid: bool, rows: &Rows, writers: usize, n: usize) -> Result<Rows> {
    let body = |k: &str| {
        read_body(dir, hybrid, k, |k| {
            rows.get(k).cloned().context("missing body")
        })
    };
    let mut index = Rows::new();
    for w in 0..writers {
        let tip: Tip =
            serde_json::from_slice(rows.get(&format!("tip/{w}")).context("missing tip")?)?;
        ensure!(tip.generation == n as i64);
        let mut heads = vec![tip.head];
        for _ in 0..n {
            ensure!(heads.len() == 1);
            let c = wire::Changeset::decode_from_slice(&body(&heads[0])?)?;
            index.insert(format!("reach/{}", heads[0]), vec![1]);
            for edit in c.edits {
                let blob = edit.detail.into_option().context("missing detail")?.after;
                body(&blob)?;
                index.insert(format!("reach/{blob}"), vec![1]);
            }
            heads = c.parents;
        }
        ensure!(heads.is_empty());
    }
    Ok(index)
}

fn audit(
    dir: &Path,
    hybrid: bool,
    writers: usize,
    n: usize,
    paths: u8,
    orphans: &Rows,
) -> Result<Rows> {
    let rows = crate::store::load(dir, "fjall", 0)?;
    let mut expected = Rows::new();
    let mut files = Rows::new();
    for w in 0..writers {
        for r in fixture(w, n, paths)? {
            for (k, v) in r.rows() {
                if hybrid && body_key(k) {
                    files.insert(k.clone(), v.clone());
                } else {
                    expected.insert(k.clone(), v.clone());
                }
            }
        }
    }
    ensure!(rows == expected, "DB snapshot differs");
    if hybrid {
        files.extend(orphans.clone());
        for entry in fs::read_dir(dir.join("cas"))? {
            let entry = entry?;
            ensure!(entry.file_type()?.is_file());
            let key = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid CAS name"))?;
            ensure!(files.remove(&key).context("extra CAS file")? == fs::read(entry.path())?);
        }
        ensure!(files.is_empty());
    }
    let rebuilt = walk(dir, hybrid, &rows, writers, n)?;
    let marks = rows
        .into_iter()
        .filter(|(k, _)| k.starts_with("reach/"))
        .collect::<Rows>();
    ensure!(rebuilt == marks, "reachability index differs from history");
    Ok(marks)
}

fn loopback() -> Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let client = TcpStream::connect_timeout(&listener.local_addr()?, TIMEOUT)?;
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + TIMEOUT;
    let (server, peer) = loop {
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::yield_now()
            }
            result => break result?,
        }
    };
    ensure!(peer == client.local_addr()?);
    for socket in [&client, &server] {
        socket.set_nonblocking(false)?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
    }
    Ok((server, client))
}

// Project a new chain: never label a filtered changeset with the original ID.
fn send(dir: &Path, hybrid: bool, mut socket: TcpStream) -> Result<usize> {
    let db = OptimisticTxDatabase::builder(dir.join("shared")).open()?;
    ensure!(db.keyspace_exists("kv"));
    let kv = db.keyspace("kv", Default::default)?;
    let tx = db.read_tx();
    let get = |k: &str| -> Result<_> { Ok(tx.get(&kv, k)?.context("missing row")?.to_vec()) };
    let body = |k: &str| read_body(dir, hybrid, k, get);
    let mut sent = 0;
    for w in 0..W {
        let mut old = None;
        for step in 0..N {
            let (_, tip): (Option<Tip>, Tip) =
                serde_json::from_slice(&get(&format!("receipt/{w}/{step}"))?)?;
            let mut c = wire::Changeset::decode_from_slice(&body(&tip.head)?)?;
            c.edits.retain(|e| e.path == "a");
            ensure!(c.edits.len() == 1);
            c.parents = old.iter().map(|t: &Tip| t.head.clone()).collect();
            let key = c.edits[0]
                .detail
                .clone()
                .into_option()
                .context("missing detail")?
                .after;
            let blobs = Rows::from([(key.clone(), body(&key)?)]);
            let (r, next) = record(w, step, old.as_ref(), c, blobs)?;
            old = Some(next);
            let frame = crate::codec::encode("buffa", &r)?;
            ensure!(frame.len() <= 8192);
            socket.write_all(&(frame.len() as u32).to_be_bytes())?;
            socket.write_all(&frame)?;
            sent += 4 + frame.len();
        }
    }
    Ok(sent)
}

fn replicate(src: &Path, dst: &Path, hybrid: bool) -> Result<Value> {
    let group = open(dst, hybrid)?;
    let expected = (0..W)
        .map(|w| fixture(w, N, 1))
        .collect::<Result<Vec<_>>>()?;
    let (server, mut client) = loopback()?;
    let start = Instant::now();
    let received = thread::scope(|s| -> Result<_> {
        let sender = s.spawn(move || send(src, hybrid, server));
        let mut total = 0;
        for r in expected.into_iter().flatten() {
            let mut len = [0; 4];
            client.read_exact(&mut len)?;
            let n = u32::from_be_bytes(len) as usize;
            ensure!((1..=8192).contains(&n));
            let mut buf = vec![0; n];
            client.read_exact(&mut buf)?;
            ensure!(buf == crate::codec::encode("buffa", &r)?);
            let decoded = crate::codec::decode("buffa", &buf, true)?;
            ensure!(group.write(stage(dst, hybrid, decoded)?)?);
            total += 4 + n;
        }
        ensure!(client.read(&mut [0])? == 0);
        ensure!(sender.join().expect("sender panic")? == total);
        Ok(total)
    })?;
    let elapsed = start.elapsed();
    ensure!(group.stats()["committed"] == W * N);
    Ok(json!({"wire_bytes":received,"elapsed_ns":elapsed.as_nanos(),"group":group.stats()}))
}

// No path in the spec. Only create a new subdirectory in an empty scratch.
pub fn child(spec: &str) -> Result<()> {
    let (hybrid, after): (bool, bool) = serde_json::from_str(spec)?;
    let cwd = std::env::current_dir()?;
    ensure!(cwd.parent() == Some(Path::new(crate::SCRATCH).canonicalize()?.as_path()));
    ensure!(
        cwd.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.starts_with("storage-tmp-"))
    );
    ensure!(fs::read_dir(&cwd)?.next().is_none());
    let dir = cwd.join("crash");
    let group = open(&dir, hybrid)?;
    let mut records = fixture(0, 2, 2)?.into_iter();
    ensure!(group.write(stage(&dir, hybrid, records.next().unwrap())?)?);
    let second = stage(&dir, hybrid, records.next().unwrap())?;
    if after {
        ensure!(group.write(second)?);
    }
    // Skip Drop, including the group worker and database teardown.
    process::exit(if after { 82 } else { 81 })
}

// Offline only: reject an incomplete mark set before removing any files.
fn sweep(dir: &Path, index: &Rows) -> Result<BTreeSet<String>> {
    let cas = dir.join("cas");
    let mut removed = BTreeSet::new();
    for entry in fs::read_dir(&cas)? {
        let entry = entry?;
        ensure!(entry.file_type()?.is_file());
        let key = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("bad CAS entry"))?;
        if !index.contains_key(&format!("reach/{key}")) {
            fs::remove_file(entry.path())?;
            removed.insert(key);
        }
    }
    File::open(cas)?.sync_all()?;
    Ok(removed)
}

fn crash(hybrid: bool, after: bool) -> Result<Value> {
    let tmp = crate::scratch()?;
    let status = Command::new(std::env::current_exe()?)
        .current_dir(tmp.path())
        .arg("--hybrid-child")
        .arg(serde_json::to_string(&(hybrid, after))?)
        .status()?;
    ensure!(
        status.code() == Some(if after { 82 } else { 81 }),
        "unexpected child status {status}"
    );
    let dir = tmp.path().join("crash");
    let n = if after { 2 } else { 1 };
    let mut orphans = Rows::new();
    if hybrid && !after {
        orphans = fixture(0, 2, 2)?.pop().unwrap().objects;
        orphans.retain(|k, _| body_key(k));
        ensure!(orphans.len() == 3);
    }
    let start = Instant::now();
    let index = audit(&dir, hybrid, 1, n, 2, &orphans)?;
    let audit_ns = start.elapsed().as_nanos();
    // Corrupt a real, disposable derived row first. A bad reachability
    // index must fail the audit before any orphan reclamation is attempted.
    let path = dir.join("shared");
    {
        let db = OptimisticTxDatabase::builder(&path).open()?;
        let kv = db.keyspace("kv", Default::default)?;
        let mut tx = db.write_tx()?.durability(Some(PersistMode::SyncAll));
        let key = index.keys().next().context("empty index")?;
        tx.insert(&kv, key.as_bytes(), b"corrupt".as_slice());
        tx.commit()??;
    }
    ensure!(
        audit(&dir, hybrid, 1, n, 2, &orphans).is_err(),
        "undetected index corruption"
    );
    // Remove the entire derived index, reopen and rebuild without it.
    {
        let db = OptimisticTxDatabase::builder(&path).open()?;
        let kv = db.keyspace("kv", Default::default)?;
        let mut tx = db.write_tx()?.durability(Some(PersistMode::SyncAll));
        for key in index.keys() {
            tx.remove(&kv, key.as_bytes());
        }
        tx.commit()??;
    }
    let damaged = crate::store::load(&dir, "fjall", 0)?;
    ensure!(!damaged.keys().any(|k| k.starts_with("reach/")));
    let rebuilt = walk(&dir, hybrid, &damaged, 1, n)?;
    ensure!(rebuilt == index && rebuilt.len() == 3 * n);
    {
        let db = OptimisticTxDatabase::builder(&path).open()?;
        let kv = db.keyspace("kv", Default::default)?;
        let mut tx = db.write_tx()?.durability(Some(PersistMode::SyncAll));
        for (key, value) in &rebuilt {
            tx.insert(&kv, key.as_bytes(), value.as_slice());
        }
        tx.commit()??;
    }
    let marks = audit(&dir, hybrid, 1, n, 2, &orphans)?;
    if hybrid {
        ensure!(sweep(&dir, &marks)? == orphans.keys().cloned().collect::<BTreeSet<_>>());
    }
    let group = Group::open(&path, "fjall-group", 16, Duration::ZERO)?;
    let first = || -> Result<Record> {
        let mut r = fixture(0, 1, 2)?.pop().unwrap();
        if hybrid {
            r.objects.retain(|k, _| !body_key(k));
        }
        Ok(r)
    };
    ensure!(!group.write(Arc::new(first()?))?);
    let mut reused = first()?;
    reused.receipt.1.push(0);
    ensure!(matches!(group.write(Arc::new(reused)), Err(e) if e.to_string()=="request ID reused"));
    let mut stale = first()?;
    stale.receipt.0.push_str("-other");
    ensure!(matches!(group.write(Arc::new(stale)), Err(e) if e.to_string()=="stale tip"));
    drop(group);
    audit(&dir, hybrid, 1, n, 2, &Rows::new())?;
    tmp.close()?;
    Ok(
        json!({"generation":n,"reopen_audit_ns":audit_ns,"removed":orphans.len(),"rebuilt":marks.len(),"replay":true}),
    )
}

fn storage(dir: &Path, hybrid: bool) -> Result<Value> {
    let (db, db_alloc) = crate::sizes(&dir.join("shared"))?;
    let (cas, cas_alloc) = if hybrid {
        crate::sizes(&dir.join("cas"))?
    } else {
        (0, 0)
    };
    Ok(
        json!({"db_bytes":db,"cas_bytes":cas,"file_bytes":db+cas,"allocated_bytes":db_alloc+cas_alloc}),
    )
}

fn cell(round: usize, hybrid: bool) -> Result<Value> {
    let tmp = crate::scratch()?;
    let src = tmp.path().join("source");
    let dst = tmp.path().join("partial");
    let write = publish(&src, hybrid)?;
    let source = storage(&src, hybrid)?;
    let start = Instant::now();
    let full = audit(&src, hybrid, W, N, 2, &Rows::new())?;
    let full_ns = start.elapsed().as_nanos();
    let transfer = replicate(&src, &dst, hybrid)?;
    let partial = storage(&dst, hybrid)?;
    let start = Instant::now();
    let subset = audit(&dst, hybrid, W, N, 1, &Rows::new())?;
    let partial_ns = start.elapsed().as_nanos();
    ensure!(full.len() == W * N * 3 && subset.len() == W * N * 2);
    tmp.close()?;
    let before = crash(hybrid, false)?;
    let after = crash(hybrid, true)?;
    Ok(
        json!({"experiment":"hybrid","round":round,"layout":if hybrid {"hybrid"} else {"single"},
        "writers":W,"generations":N,"paths":2,"partial_paths":1,"limit":16,"wait_us":0,
        "write":write,"source":source,"full_audit_ns":full_ns,"transfer":transfer,"partial":partial,
        "partial_audit_ns":partial_ns,"full_objects":full.len(),"partial_objects":subset.len(),
        "before":before,"after":after,"verified":true}),
    )
}

pub fn run() -> Result<()> {
    for round in 1..=3 {
        for hybrid in [round == 2, round != 2] {
            println!("{}", cell(round, hybrid)?);
        }
    }
    Ok(())
}
