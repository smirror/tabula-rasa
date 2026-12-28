//! Separate metadata-enumeration and publication costs. No network I/O.
#[path = "incremental/phases.rs"]
mod phases;
use anyhow::{Result, ensure};
use serde_json::json;
use std::time::Instant;
use tabula_rasa::{Change, File, Repo, Tip};

fn put(r: &Repo, name: &str, key: &str, paths: Vec<String>) -> Result<Tip> {
    let value = |p: &str| File::plain(format!("{key}:{p}").into_bytes());
    let plan = r.confirm(
        name,
        paths
            .into_iter()
            .map(|p| Change::Put(p.clone(), value(&p)))
            .collect(),
    )?;
    r.record(&plan, &[], key, key, |p| Ok(value(p)))
}
fn measure<T>(r: &Repo, n: usize, h: usize, op: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    r.take_stats();
    let start = Instant::now();
    let result = f()?;
    let us = start.elapsed().as_micros();
    println!(
        "{}",
        json!({"n":n,"h":h,"op":op,"us":us,"stats":r.take_stats()})
    );
    Ok(result)
}
fn trial(n: usize, h: usize) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let r = Repo::init(&path)?;
    let mut head = put(
        &r,
        "work",
        "seed",
        (0..n).map(|i| format!("docs/{i:06}")).collect(),
    )?;
    for i in 1..h {
        head = put(
            &r,
            "work",
            &format!("extra-{i}"),
            vec!["docs/000002".into()],
        )?;
    }
    let cmd = ["/usr/bin/true".into()];
    let c = r.propose("main", &head.head)?;
    let v = r.verify(&c, &["docs/000000".into()], &cmd)?;
    measure(&r, n, h, "cold_adopt", || r.adopt(&v, "first"))?;
    r.branch("right", &head.head)?;
    put(&r, "work", "left", vec!["docs/000000".into()])?;
    let b = put(&r, "right", "right", vec!["docs/000001".into()])?;
    drop(r);
    let r = Repo::open(&path)?;
    let inc = measure(&r, n, h, "incremental_merge", || r.propose("work", &b.head))?;
    drop(r);
    let r = Repo::open(&path)?;
    let full = measure(&r, n, h, "full_merge", || r.propose_full("work", &b.head))?;
    ensure!(inc == full, "comparison mismatch");
    let candidate = r.candidate(&inc)?;
    let c = r.propose("main", &candidate.head)?;
    let proof = r.verify(&c, &["docs/000000".into(), "docs/000001".into()], &cmd)?;
    let result = measure(&r, n, h, "warm_adopt", || r.adopt(&proof, "next"))?;
    ensure!(result.head == candidate.head, "wrong target");
    measure(&r, n, h, "full_audit", || r.audit_full(&result.head))?;
    Ok(())
}
fn main() -> Result<()> {
    for (n, h) in [(4000, 1), (4000, 32), (4000, 128), (40000, 1), (400000, 1)] {
        if std::env::args().any(|arg| arg == "--phases") {
            phases::trial(n, h)?;
        } else {
            trial(n, h)?;
        }
    }
    Ok(())
}
