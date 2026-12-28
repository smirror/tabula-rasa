//! Emit JSON lines; invoke via tools/measure.py. Scratch stays inside the caller's directory.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Barrier},
    thread,
    time::Instant,
};
use tabula_rasa::{Change, File, Repo, Tip, work};

fn path(i: usize) -> String {
    format!("docs/{:03}/{:03}", i / 1000, i % 1000)
}
fn seed(repo: &Repo, n: usize) -> Result<Tip> {
    let file = |p: &str| File::plain(format!("{p}\n").into_bytes());
    let edits = (0..n)
        .map(|i| {
            let p = path(i);
            let f = file(&p);
            Change::Put(p, f)
        })
        .collect();
    let plan = repo.confirm("work", edits)?;
    repo.record(&plan, &[], "seed", "baseline", |p| Ok(file(p)))
}
fn blocks(root: &Path) -> Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(root)? {
        let p = entry?.path();
        let meta = p.symlink_metadata()?;
        bytes += meta.blocks() * 512;
        if meta.is_dir() {
            bytes += blocks(&p)?;
        }
    }
    Ok(bytes)
}
fn values(prefix: &str, i: usize, p: &str) -> Vec<u8> {
    format!("{prefix}/{i}/{p}\n").into_bytes()
}

fn matrix(root: &Path, repo: &Repo, base: &Tip, n: usize, k: usize, w: usize) -> Result<()> {
    let before = blocks(root)?;
    let barrier = Arc::new(Barrier::new(w + 1));
    let mut workers = vec![];
    // Complete all fallible setup before starting any barrier participant.
    for who in 0..w {
        let name = format!("w{w}-k{k}-{who}");
        let paths = (who * k..(who + 1) * k).map(path).collect::<Vec<_>>();
        let dir = root.join(&name);
        let start = Instant::now();
        let r = Repo::open(root.join("db"))?;
        r.branch(&name, &base.head)?;
        r.view(&name)?.expand(&r, &dir, &paths)?;
        let startup = start.elapsed().as_micros();
        let stats = r.take_stats();
        ensure!(
            fs::read_dir(dir.join("docs/000"))?.count() == k,
            "wrong materialization count"
        );
        println!(
            "{}",
            json!({"op":"view","n":n,"k":k,"w":w,"who":who,"us":startup,"stats":stats})
        );
        workers.push((r, dir, paths, name));
    }
    let mut threads = vec![];
    for (who, (r, dir, paths, name)) in workers.into_iter().enumerate() {
        let start_line = barrier.clone();
        threads.push(thread::spawn(move || -> Result<(Tip, Vec<Value>)> {
            let mut rows = vec![];
            start_line.wait();
            let mut previous = r.tip(&name)?;
            for i in 0..=20 {
                for p in &paths {
                    fs::write(dir.join(p), values(&name, i, p))?;
                }
                let key = format!("{name}-{i}");
                let start = Instant::now();
                let changes = paths
                    .iter()
                    .map(|p| Ok(Change::Put(p.clone(), work::read(&dir, p)?)))
                    .collect::<Result<Vec<_>>>()?;
                let plan = r.confirm(&name, changes)?;
                let tip = r.record(&plan, &[], &key, "measure", |p| work::read(&dir, p))?;
                let us = start.elapsed().as_micros();
                let stats = r.take_stats();
                ensure!(
                    plan.expected == previous && tip.generation == i as i64 + 1,
                    "lost update"
                );
                previous = tip;
                rows.push(
                    json!({"op":"record","n":n,"k":k,"w":w,"who":who,"i":i,"us":us,"stats":stats}),
                );
            }
            Ok((previous, rows))
        }));
    }
    let start = Instant::now();
    barrier.wait();
    let mut done = vec![];
    for t in threads {
        done.push(t.join().expect("worker panicked")?);
    }
    let batch_us = start.elapsed().as_micros();
    let delta = blocks(root)? as i64 - before as i64;
    for (who, (tip, rows)) in done.into_iter().enumerate() {
        let name = format!("w{w}-k{k}-{who}");
        ensure!(repo.tip(&name)? == tip, "lost tip");
        // Verify each round in reverse outside the timed section; also inspect a neighbor.
        let mut head = tip.head;
        for i in (0..=20).rev() {
            for index in who * k..(who + 1) * k {
                let p = path(index);
                ensure!(
                    repo.read(&head, &p)?.data == values(&name, i, &p),
                    "mixed edit"
                );
            }
            let other = path(((who + 1) % w) * k + if w == 1 { k } else { 0 });
            ensure!(
                repo.read(&head, &other)?.data == format!("{other}\n").as_bytes(),
                "foreign edit"
            );
            head = repo.commit(&head)?.parents[0].clone();
        }
        ensure!(head == base.head, "wrong baseline");
        for row in rows {
            println!("{row}");
        }
    }
    println!(
        "{}",
        json!({"op":"batch","n":n,"k":k,"w":w,"us":batch_us,"allocated_delta":delta,"retries":0})
    );
    Ok(())
}
fn main() -> Result<()> {
    let n: usize = std::env::args().nth(1).unwrap().parse()?;
    let tmp = tempfile::tempdir_in(".")?;
    let root = tmp.path();
    let repo = Repo::init(root.join("db"))?;
    let start = Instant::now();
    let base = seed(&repo, n)?;
    println!(
        "{}",
        json!({"op":"seed","n":n,"us":start.elapsed().as_micros(),"stats":repo.take_stats(),"allocated":blocks(root)?})
    );
    let partial = Repo::init(root.join("partial"))?;
    let selected = [path(0), path(n - 1)];
    let start = Instant::now();
    partial.fetch_paths(&repo, &base.head, &selected)?;
    println!(
        "{}",
        json!({"op":"fetch","n":n,"us":start.elapsed().as_micros(),"stats":repo.take_stats()})
    );
    for p in &selected {
        ensure!(
            partial.read(&base.head, p)? == repo.read(&base.head, p)?,
            "partial mismatch"
        );
    }
    for k in [1, 2, 10] {
        for w in [1, 4, 16] {
            matrix(root, &repo, &base, n, k, w)?;
        }
    }
    let c = repo.propose("main", &base.head)?;
    let proof = repo.verify(
        &c,
        &selected,
        &["/bin/test".into(), "-s".into(), selected[0].clone()],
    )?;
    repo.take_stats();
    let start = Instant::now();
    let adopted = repo.adopt(&proof, "adopt")?;
    let us = start.elapsed().as_micros();
    ensure!(adopted.head == base.head, "wrong publication");
    println!(
        "{}",
        json!({"op":"adopt","n":n,"us":us,"stats":repo.take_stats()})
    );
    Ok(())
}
