//! Matched copies start with the same unverified objects and actor. No live
//! DB is copied and the two benchmark databases never exchange any data.
use super::put;
use anyhow::{Result, ensure};
use serde_json::json;
use std::{path::Path, time::Instant};
use tabula_rasa::{PhaseStats, Repo, Tip};

fn timed<T>(repo: &Repo, op: impl FnOnce() -> Result<T>) -> Result<(T, PhaseStats)> {
    repo.take_stats();
    let start = Instant::now();
    let value = op()?;
    Ok((
        value,
        PhaseStats {
            us: start.elapsed().as_micros(),
            stats: repo.take_stats(),
        },
    ))
}

type Record = (String, String, Tip);
fn run(
    path: &Path,
    left: &Tip,
    right: &Tip,
    full: bool,
) -> Result<(Vec<Record>, Vec<serde_json::Value>)> {
    let mut results = vec![];
    let mut rows = vec![];
    for (round, source) in [("cold", left), ("warm", right)] {
        let r = Repo::open(path)?;
        let (candidate, proposal) = timed(&r, || {
            if full {
                r.propose_full("main", &source.head)
            } else {
                r.propose("main", &source.head)
            }
        })?;
        let paths = ["docs/000000".into(), "docs/000001".into()];
        let cmd = [
            "/bin/sh".into(),
            "-ec".into(),
            "test -s docs/000000 && test -s docs/000001".into(),
        ];
        let (proof, verify) = timed(&r, || r.verify(&candidate, &paths, &cmd))?;
        let (tip, complete, publish) = r.measure_adoption(&proof, round, full)?;
        ensure!(
            tip == r.tip("main")? && tip.head == r.candidate(&candidate)?.head,
            "wrong tip"
        );
        ensure!(
            publish.stats.rows_written == 2 && verify.stats.path_lookups == 4,
            "invalid phase counters"
        );
        r.audit_full(&tip.head)?;
        results.push((candidate, proof, tip));
        rows.push(json!({"round":round,"full":full,"proposal":proposal,"verify":verify,"complete":complete,"publish":publish}));
    }
    Ok((results, rows))
}

pub fn trial(n: usize, h: usize) -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("seed");
    let control = root.path().join("control");
    let (left, right) = {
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
        r.branch("right", &head.head)?;
        (
            put(&r, "work", "left", vec!["docs/000000".into()])?,
            put(&r, "right", "right", vec!["docs/000001".into()])?,
        )
    };
    ensure!(
        !root.path().join("seed-wal").exists(),
        "seed not checkpointed"
    );
    std::fs::copy(&path, &control)?;
    let (inc, mut rows) = run(&path, &left, &right, false)?;
    let (full, other) = run(&control, &left, &right, true)?;
    ensure!(inc == full, "candidate, proof or published version differs");
    rows.extend(other);
    println!("{}", json!({"n":n,"h":h,"matched":true,"rows":rows}));
    Ok(())
}
