//! P8/P9 terminal-to-hub experiment. Keep inventory, audits and recovery
//! outside normal operation timings. No network or physical I/O is inferred.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, time::Instant};
use tabula_rasa::{Change, Discovery, Edit, File, Repo, Tip};

type Inputs = BTreeMap<String, File<Vec<u8>>>;
fn put(r: &Repo, task: &str, key: &str, files: &Inputs) -> Result<Tip> {
    let plan = r.confirm(
        task,
        files
            .iter()
            .map(|(p, f)| Change::Put(p.clone(), f.clone()))
            .collect(),
    )?;
    r.record(&plan, &[], key, key, |p| Ok(files[p].clone()))
}
fn files(entries: &[(&str, &str)]) -> Inputs {
    entries
        .iter()
        .map(|(p, s)| (p.to_string(), File::plain(s.as_bytes().to_vec())))
        .collect()
}
fn inventory(path: &Path) -> Result<Value> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut result = BTreeMap::new();
    let mut q = db.prepare("SELECT kind,count(*),sum(length(data)) FROM objects GROUP BY kind")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        result.insert(
            row.get::<_, String>(0)?,
            [row.get::<_, i64>(1)?, row.get::<_, i64>(2)?],
        );
    }
    let bound: i64 = db.query_row("SELECT n FROM object_bound", [], |r| r.get(0))?;
    ensure!(
        bound == result.values().map(|v| v[0]).sum::<i64>(),
        "temporary objects removed"
    );
    Ok(json!({"objects":result,"store_bytes":size(path),"inserts":bound}))
}
fn size(path: &Path) -> u64 {
    ["", "-wal", "-shm"]
        .iter()
        .filter_map(|suffix| std::fs::metadata(format!("{}{suffix}", path.display())).ok())
        .map(|m| m.len())
        .sum()
}
fn section<T: serde::Serialize>(
    r: &Repo,
    peer: &Repo,
    log: &mut Value,
    key: &str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    r.take_stats();
    peer.take_stats();
    let start = Instant::now();
    let result = f();
    let elapsed = start.elapsed().as_micros();
    log[key] = json!({"us":elapsed,"hub":r.take_stats(),"terminal":peer.take_stats(),"result":result.as_ref().ok()});
    if let Err(e) = &result {
        log[key]["error"] = json!(format!("{e:#}"));
    }
    result
}
fn accept(hub: &Repo, tip: &Tip, id: &str) -> Result<Tip> {
    hub.submit("main", &tip.head, id, &[])?;
    let batch = hub.batch("main", 16)?;
    ensure!(batch.included == [id], "unexpected batch");
    let candidate = batch.candidate.unwrap();
    let proof = hub.verify(
        &candidate,
        &["docs/a.md".into(), "docs/b.md".into(), "peer".into()],
        &[
            "/bin/sh".into(),
            "-ec".into(),
            "test -s docs/a.md && test -s docs/b.md && test -s peer".into(),
        ],
    )?;
    hub.adopt(&proof, &format!("adopt-{id}"))
}
fn check_files(repo: &Repo, head: &str, expected: &Inputs) -> Result<()> {
    // audit_full has already checked every object's address. Compare all
    // path -> (blob address, mode) pairs without a second per-path tree walk.
    let index = repo.index(head)?;
    ensure!(index.len() == expected.len(), "wrong file count");
    for (name, file) in expected {
        let hash = Sha256::new()
            .chain_update(b"blob\0")
            .chain_update(&file.data)
            .finalize();
        let entry = &index[name];
        ensure!(
            entry.executable == file.executable && entry.data == format!("{hash:x}"),
            "wrong result: {name}"
        );
    }
    Ok(())
}
fn trial(mode: &str, n: usize, large: usize, h: usize, steps: usize, amend: bool) -> Result<Value> {
    ensure!(n >= 8 && h >= 1 && steps >= 1, "bad fixture");
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let hub = Repo::init(root.join("hub"))?;
    let mut expected = files(&[
        ("docs/a.md", "![photo](photo)"),
        ("docs/b.md", "note"),
        ("docs/photo", "picture"),
        ("docs/deps.list", "config\n"),
        ("docs/config", "shared"),
        ("peer", "initial"),
        ("old", "history-0"),
    ]);
    expected.insert(
        "large".into(),
        File {
            data: vec![11; large],
            executable: true,
        },
    );
    for i in 8..n {
        expected.insert(
            format!("unrelated/{i:06}"),
            File::plain(i.to_le_bytes().to_vec()),
        );
    }
    let old = put(&hub, "work", "seed", &expected)?;
    let mut base = old.clone();
    for i in 1..=h {
        let key = format!("history-{i}");
        let f = files(&[("old", &key)]);
        base = put(&hub, "work", &key, &f)?;
        expected.extend(f);
    }
    hub.take_stats();
    let start = Instant::now();
    let adopted = accept(&hub, &base, "base")?;
    let mut output = json!({"mode":mode,"n":n,"large":large,"h":h,"steps":steps,"amend":amend,
        "basis":{"us":start.elapsed().as_micros(),"hub":hub.take_stats(),"head":base.head}});
    ensure!(adopted.head == base.head, "unexpected basis");
    let mut hub_peak = size(&root.join("hub"));
    drop(Repo::init(root.join("c"))?);
    let c = inventory(&root.join("c"))?;
    let mut originals = vec![];
    output["c"] = c.clone();
    for who in ["a", "b"] {
        let db = root.join(who);
        let dev = Repo::init(&db)?;
        let mut log = json!({"empty":inventory(&db)?});
        section(&hub, &dev, &mut log, "fetch", || {
            if who == "b" {
                dev.fetch_paths(&hub, &base.head, &["peer".into()])?;
                return Ok(1);
            }
            let mut d = Discovery::new(
                &dev,
                &base.head,
                "docs",
                &["docs/a.md".into(), "docs/b.md".into()],
            )?;
            while !d.step(&dev, &hub)? {}
            ensure!(d.paths()?.len() == 5, "discovery mismatch");
            Ok(d.rounds())
        })?;
        ensure!(
            dev.read(&base.head, "large").is_err() && dev.commit(&old.head).is_err(),
            "terminal not sparse"
        );
        section(&hub, &dev, &mut log, "branch", || {
            dev.branch("job", &base.head)
        })?;
        log["initial"] = inventory(&db)?;
        let mut tip = base.clone();
        let mut records = vec![];
        let mut peak = size(&db);
        for i in 1..=if who == "a" { steps } else { 1 } {
            let key = format!("{who}-{i}");
            let patch = if who == "a" {
                // Same final snapshot at every granularity.
                let i = if i == steps { 0 } else { i };
                files(&[
                    ("docs/a.md", &format!("![photo](photo)\nrevision {i}")),
                    ("docs/b.md", &format!("note {i}")),
                ])
            } else {
                files(&[("peer", "independent")])
            };
            let parent = tip.head.clone();
            let mut row = json!({});
            tip = section(&hub, &dev, &mut row, "put", || {
                put(&dev, "job", &key, &patch)
            })?;
            records.push(row["put"].take());
            peak = peak.max(size(&db));
            ensure!(dev.commit(&tip.head)?.parents == [parent], "wrong parent");
            expected.extend(patch);
            originals.push((tip.head.clone(), dev.commit(&tip.head)?));
        }
        log["records"] = json!(records);
        if amend && who == "a" {
            tip = section(&hub, &dev, &mut log, "amend", || {
                dev.rewrite(
                    "job",
                    &tip,
                    "amend",
                    Edit::Amend {
                        message: "revised".into(),
                        draft: None,
                    },
                )
            })?;
            originals.push((tip.head.clone(), dev.commit(&tip.head)?));
        }
        log["record_peak"] = json!(peak.max(size(&db)));
        log["offline"] = inventory(&db)?;
        output[who] = log;
    }
    // A is disconnected until B is durable on main.
    for id in ["b", "a"] {
        let db = root.join(id);
        let terminal = Repo::open(&db)?;
        let head = terminal.tip("job")?;
        let report = &mut output[id];
        let previous = hub.tip("main")?;
        if mode == "p8" {
            let fill = section(&hub, &terminal, report, "fill", || {
                terminal.sync_from(&hub, &base.head, "fill", None)
            });
            match fill {
                Err(e) if n == 400_000 && e.to_string() == "bundle too large" => {
                    ensure!(
                        id == "b" && hub.tip("main")? == previous,
                        "unexpected publication"
                    );
                    ensure!(
                        inventory(&db)?["objects"] == report["offline"]["objects"],
                        "partial fill"
                    );
                    output["failed"] = json!("b.fill");
                    return Ok(output);
                }
                other => ensure!(other?.complete, "incomplete basis"),
            }
            report["ready"] = inventory(&db)?;
            let transfer = section(&hub, &terminal, report, "transfer", || {
                hub.sync_from(&terminal, &head.head, id, None)
            })?;
            ensure!(transfer.complete, "incomplete transfer");
        } else {
            let transfer = section(&hub, &terminal, report, "transfer", || {
                hub.sync_since(&terminal, &base.head, &head.head, id, None)
            })?;
            ensure!(transfer.complete && !transfer.replay, "incomplete series");
        }
        hub_peak = hub_peak.max(size(&root.join("hub")));
        ensure!(hub.tip("main")? == previous, "transfer published");
        let result = section(&hub, &terminal, report, "publication", || {
            accept(&hub, &head, id)
        })?;
        hub_peak = hub_peak.max(size(&root.join("hub")));
        ensure!(
            hub.status("main", id)?.unwrap().adopted == Some(result.clone()),
            "wrong receipt"
        );
        report["end"] = inventory(&db)?;
        if mode == "p9" {
            ensure!(
                report["offline"]["objects"] == report["end"]["objects"]
                    && terminal.read(&base.head, "large").is_err()
                    && terminal.commit(&old.head).is_err(),
                "terminal filled"
            );
        } else {
            ensure!(
                terminal.read(&base.head, "large")? == expected["large"]
                    && terminal.commit(&old.head).is_ok(),
                "missing full basis"
            );
        }
    }
    output["hub_peak"] = json!(hub_peak);
    let tip = hub.tip("main")?;
    ensure!(inventory(&root.join("c"))? == c, "offline C changed");
    let snapshot = hub.commit(&tip.head)?;
    ensure!(
        snapshot.parents
            == [
                output["b"]["publication"]["result"]["head"]
                    .as_str()
                    .unwrap(),
                output["a"]["transfer"]["result"]["head"].as_str().unwrap()
            ],
        "missing merge parent"
    );
    output["snapshot"] = json!(snapshot.snapshot);
    hub.audit_full(&tip.head)?;
    check_files(&hub, &tip.head, &expected)?;
    for (id, commit) in &originals {
        ensure!(hub.commit(id)? == *commit, "changed commit");
    }
    output["checked"] = json!(true);
    if std::env::var_os("P9_ARCHIVE_LOCAL").is_some() {
        // Separate, explicitly requested experiment. Never retry a failed
        // bundle automatically. No terminal database can be consulted here.
        ensure!(mode == "p9", "local archive is not a P8 operation");
        for terminal in ["a", "b"] {
            std::fs::remove_file(root.join(terminal))?;
        }
        let path = root.join("archive");
        hub.take_stats();
        let start = Instant::now();
        let objects = hub.archive_local(&tip.head, &path)?;
        output["archive"] = json!({"us":start.elapsed().as_micros(),"objects":objects,"hub":hub.take_stats(),"bytes":size(&path)});
        drop(hub);
        let fresh = Repo::open(path)?;
        ensure!(
            fresh.tip("main")?.generation == 0,
            "archive published a ref"
        );
        fresh.audit_full(&tip.head)?;
        check_files(&fresh, &tip.head, &expected)?;
        for (id, commit) in originals {
            ensure!(fresh.commit(&id)? == commit, "changed restored commit");
        }
        // Reconstruct the original seed without consulting the hub.
        expected.extend(files(&[
            ("docs/a.md", "![photo](photo)"),
            ("docs/b.md", "note"),
            ("peer", "initial"),
            ("old", "history-0"),
        ]));
        check_files(&fresh, &old.head, &expected)?;
        output["restored"] = json!(true);
        return Ok(output);
    }
    let fresh = Repo::init(root.join("fresh"))?;
    let restore = section(&hub, &fresh, &mut output, "restore", || {
        let mut bundle = vec![];
        hub.send(&tip.head, &mut bundle)?;
        let head = fresh.receive(&bundle[..], "restore")?;
        Ok(json!({"head":head,"bytes":bundle.len()}))
    });
    match restore {
        Err(e) if n == 400_000 && e.to_string() == "bundle too large" => return Ok(output),
        other => ensure!(other?["head"] == tip.head, "wrong restore"),
    }
    fresh.audit_full(&tip.head)?;
    check_files(&fresh, &tip.head, &expected)?;
    for (id, commit) in originals {
        ensure!(fresh.commit(&id)? == commit, "changed restored commit");
    }
    output["restored"] = json!(true);
    Ok(output)
}
fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    ensure!(matches!(mode.as_str(), "p8" | "p9"), "expected p8 or p9");
    let args = args
        .map(|s| s.parse::<usize>())
        .collect::<Result<Vec<_>, _>>()?;
    let [n, large, h, steps, amend] = args[..] else {
        anyhow::bail!("p8|p9 N LARGE_BYTES HISTORY STEPS AMEND")
    };
    println!("{}", trial(&mode, n, large, h, steps, amend != 0)?);
    Ok(())
}
