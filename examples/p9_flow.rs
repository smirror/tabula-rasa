//! P8/P9 terminal-to-hub experiment. All checks and SQL inventory queries
//! on the fixture are outside the recorded sections. No network is inferred.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Instant};
use tabula_rasa::{Change, Discovery, File, Repo, Tip};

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
    let bytes = ["", "-wal", "-shm"]
        .iter()
        .filter_map(|suffix| std::fs::metadata(format!("{}{suffix}", path.display())).ok())
        .map(|m| m.len())
        .sum::<u64>();
    Ok(json!({"objects":result,"store_bytes":bytes}))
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
    let result = f()?;
    let elapsed = start.elapsed().as_micros();
    log[key] =
        json!({"us":elapsed,"hub":r.take_stats(),"terminal":peer.take_stats(),"result":result});
    Ok(result)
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
fn trial(n: usize, large: usize, h: usize, steps: usize) -> Result<Value> {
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
    accept(&hub, &base, "base")?;
    let mut output = json!({"n":n,"large":large,"h":h,"steps":steps});
    drop(Repo::init(root.join("c"))?);
    let c = inventory(&root.join("c"))?;
    let mut originals = vec![];
    let mut final_tip = None;
    for who in ["a", "b"] {
        let db = root.join(who);
        let dev = Repo::init(&db)?;
        let mut log = json!({});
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
        dev.branch("job", &base.head)?;
        log["initial"] = inventory(&db)?;
        let mut tip = base.clone();
        let mut times = vec![];
        for i in 1..=if who == "a" { steps } else { 1 } {
            let key = format!("{who}-{i}");
            let patch = if who == "a" {
                files(&[
                    ("docs/a.md", &format!("![photo](photo)\nrevision {i}")),
                    ("docs/b.md", &format!("note {i}")),
                ])
            } else {
                files(&[("peer", "independent")])
            };
            let start = Instant::now();
            tip = put(&dev, "job", &key, &patch)?;
            times.push(start.elapsed().as_micros());
            expected.extend(patch);
            originals.push(tip.head.clone());
        }
        log["record_us"] = json!(times);
        log["offline"] = inventory(&db)?;
        if who == "a" {
            output[who] = log;
            drop(dev);
            continue;
        }
        // A is disconnected until B is durable on main.
        let a = Repo::open(root.join("a"))?;
        for (terminal, id, head, mut report) in [
            (&dev, "b", tip, log),
            (&a, "a", a.tip("job")?, output["a"].take()),
        ] {
            let db = root.join(id);
            let previous = hub.tip("main")?;
            let denied = section(&hub, terminal, &mut report, "without_fill", || {
                Ok(hub.sync_from(terminal, &head.head, "probe", None).is_err())
            })?;
            ensure!(
                denied && hub.tip("main")? == previous,
                "unexpected partial acceptance"
            );
            let fill = section(&hub, terminal, &mut report, "fill", || {
                terminal.sync_from(&hub, &base.head, "fill", None)
            })?;
            ensure!(fill.complete, "incomplete basis");
            report["ready"] = inventory(&db)?;
            let transfer = section(&hub, terminal, &mut report, "transfer", || {
                hub.sync_from(terminal, &head.head, id, None)
            })?;
            ensure!(transfer.complete, "incomplete transfer");
            let result = section(&hub, terminal, &mut report, "publication", || {
                accept(&hub, &head, id)
            })?;
            ensure!(
                hub.status("main", id)?.unwrap().adopted == Some(result.clone()),
                "wrong receipt"
            );
            report["end"] = inventory(&db)?;
            output[id] = report;
            final_tip = Some(result);
        }
    }
    let tip = final_tip.unwrap();
    ensure!(inventory(&root.join("c"))? == c, "offline C changed");
    ensure!(hub.index(&tip.head)?.len() == n, "wrong file count");
    for (name, file) in expected {
        ensure!(hub.read(&tip.head, &name)? == file, "wrong result: {name}");
    }
    for head in originals {
        hub.commit(&head)?;
    }
    hub.audit_full(&tip.head)?;
    output["checked"] = json!(true);
    Ok(output)
}
fn main() -> Result<()> {
    let args = std::env::args()
        .skip(1)
        .map(|s| s.parse::<usize>())
        .collect::<Result<Vec<_>, _>>()?;
    let [n, large, h, steps, reps] = args[..] else {
        anyhow::bail!("N LARGE_BYTES HISTORY STEPS REPS")
    };
    for _ in 0..reps {
        println!("{}", trial(n, large, h, steps)?);
    }
    Ok(())
}
