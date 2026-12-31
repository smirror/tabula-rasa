//! One synthetic RocksDB cell. Run via tools/p23_compare.py.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{env, sync::Barrier, thread, time::Instant};
use tabula_rasa::{Change, File, Repo, Rule, Tip};

fn body(key: &str) -> File<Vec<u8>> {
    File::plain(key.bytes().cycle().take(1024).collect())
}

fn timed<T>(f: impl FnOnce() -> Result<T>) -> Result<(T, u64)> {
    let start = Instant::now();
    let value = f()?;
    Ok((value, start.elapsed().as_nanos() as u64))
}

fn change(repo: &Repo, task: &str, tip: &Tip, key: &str) -> Result<(Tip, u64)> {
    let file = body(key);
    let edits = vec![Change::Put("f0000".into(), file.clone())];
    timed(|| repo.record_fast(task, tip, edits, key, "update", |_| Ok(file.clone())))
}

// Same two branches and total operations in both layouts. Each branch has
// its own handles, but shares both databases with the other branch.
fn pipeline(
    source: Repo,
    dest: Repo,
    task: String,
    mut tip: Tip,
    rounds: usize,
) -> Result<Vec<Value>> {
    let mut rows = vec![];
    for i in 0..rounds {
        let key = format!("{task}-{i:04}");
        dest.take_stats();
        let record;
        (tip, record) = change(&source, &task, &tip, &key)?;
        source.take_stats();
        let (delta, sync) = timed(|| dest.sync_from(&source, &tip.head, &key, None))?;
        ensure!(delta.complete && !delta.replay && delta.transferred > 0 && delta.reused > 0);
        let sender = source.take_stats();
        let receiver = dest.take_stats();
        let (_, submit) = timed(|| dest.submit(&task, &tip.head, &key, &[]))?;
        let admission = dest.take_stats();
        let (batch, prepare) = timed(|| dest.batch(&task, 1))?;
        ensure!(batch.included == std::slice::from_ref(&key));
        let candidate = batch.candidate.context("missing candidate")?;
        let rule = Rule::nonempty("f0000");
        let (checked, verify) = timed(|| dest.verify_rule(&candidate, &rule, None))?;
        let request = format!("publish-{key}");
        let ((published, check, _), adopt) =
            timed(|| dest.measure_adoption(&checked.proof, &request, false))?;
        ensure!(published.head == tip.head);
        ensure!(
            dest.status(&task, &key)?
                .context("missing receipt")?
                .adopted
                == Some(published)
        );
        rows.push(json!({
            "ns": {"record":record,"sync":sync,"submit":submit,"batch":prepare,"verify":verify,"adopt":adopt},
            "delta": delta, "work": {"sender":sender,"receiver":receiver,"submit":admission,"adopt_check":check.stats},
        }));
    }
    ensure!(dest.tip(&task)?.head == tip.head);
    Ok(rows)
}

fn main() -> Result<()> {
    let args = env::args()
        .skip(1)
        .map(|v| v.parse::<usize>())
        .collect::<Result<Vec<_>, _>>()?;
    let [files, history, workers, rounds] = args[..] else {
        anyhow::bail!("use tools/p23_compare.py")
    };
    ensure!(files > 0 && history > 0 && matches!(workers, 1 | 2) && rounds > 0);
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("source");
    let dst = tmp.path().join("dest");
    let source = Repo::init(&src)?;
    let dest = Repo::init(&dst)?;
    let edits = (0..files)
        .map(|i| {
            let path = format!("f{i:04}");
            Change::Put(path.clone(), body(&path))
        })
        .collect();
    let mut base =
        source.record_fast("work", &source.tip("work")?, edits, "seed", "bulk", |p| {
            Ok(body(p))
        })?;
    for i in 1..history {
        base = change(&source, "work", &base, &format!("base-{i:04}"))?.0;
    }
    ensure!(dest.sync_from(&source, &base.head, "seed", None)?.complete);
    let mut jobs = vec![];
    for task in ["lane0", "lane1"] {
        let tip = source.branch(task, &base.head)?;
        dest.branch(task, &base.head)?;
        jobs.push((Repo::open(&src)?, Repo::open(&dst)?, task.to_string(), tip));
    }
    let gate = &Barrier::new(workers);
    let (rows, wall_ns) = timed(|| {
        thread::scope(|scope| -> Result<Vec<Value>> {
            let mut rows = vec![];
            for _ in 0..2 / workers {
                let mut handles = vec![];
                for _ in 0..workers {
                    let (s, d, task, tip) = jobs.pop().unwrap();
                    handles.push(scope.spawn(move || {
                        gate.wait();
                        pipeline(s, d, task, tip, rounds)
                    }));
                }
                for handle in handles {
                    rows.extend(handle.join().expect("pipeline worker")?);
                }
            }
            Ok(rows)
        })
    })?;
    println!(
        "{}",
        json!({"rows":rows,"wall_ns":wall_ns,"debug_assertions":cfg!(debug_assertions)})
    );
    Ok(())
}
