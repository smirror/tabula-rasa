//! Replay real object deltas, not Repo's queries, through the P9 durability boundary.
use crate::{
    measure,
    record::{Record, Rows},
    scratch, sizes,
    store::{self, COMPARISON},
};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::time::Instant;
use tabula_rasa::{Change, File, Repo, Tip};

pub mod tree;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Trace {
    pub seed: Record,
    pub branches: Vec<Record>,
    pub changes: Vec<Vec<Record>>,
    pub files: usize,
}

fn path(i: usize) -> String {
    format!("docs/{:03}/{:03}", i / 1000, i % 1000)
}

fn transaction(
    task: &str,
    request: &str,
    old: Option<&Tip>,
    next: &Tip,
    objects: Rows,
) -> Result<Record> {
    Ok(Record {
        objects,
        tip: (format!("tip/{task}"), serde_json::to_vec(next)?),
        receipt: (
            format!("receipt/{request}"),
            serde_json::to_vec(&(old, next))?,
        ),
        expected: old.map(serde_json::to_vec).transpose()?,
    })
}

impl Trace {
    fn generate(files: usize, workers: usize, steps: usize) -> Result<Self> {
        Self::generate_k(files, workers, steps, 2)
    }

    pub(crate) fn generate_k(files: usize, workers: usize, steps: usize, k: usize) -> Result<Self> {
        ensure!(workers * k <= files && files > 0);
        let tmp = scratch()?;
        let path_db = tmp.path().join("source");
        drop(Repo::init(&path_db)?);
        let db = Connection::open(&path_db)?;
        // The private fixture has no operations yet. Remove the random author
        // from commit IDs so a separately prepared matrix slice is identical.
        ensure!(
            db.execute(
                "UPDATE identity SET actor='0123456789abcdef0123456789abcdef'",
                []
            )? == 1
        );
        let repo = Repo::open(&path_db)?;
        // The fixture owns this append-only source. Capture the exact new blob,
        // radix node and commit bytes after each successful core operation.
        let mut high = 0i64;
        let mut delta = || -> Result<Rows> {
            let mut query = db.prepare_cached(
                "SELECT rowid,kind || '/' || id,data FROM objects WHERE rowid > ? ORDER BY rowid",
            )?;
            let mut rows = query.query([high])?;
            let mut objects = Rows::new();
            while let Some(row) = rows.next()? {
                high = row.get(0)?;
                objects.insert(row.get(1)?, row.get(2)?);
            }
            Ok(objects)
        };
        let mut base = repo.tip("work")?;
        for i in 0..32 {
            let value = |p: &str| File::plain(format!("{p}:{i:02}\n").into_bytes());
            let start = if i == 0 { 0 } else { files - 1 };
            let edits = (start..files)
                .map(path)
                .map(|p| Change::Put(p.clone(), value(&p)))
                .collect();
            base = repo.record_fast("work", &base, edits, &format!("seed-{i}"), "seed", |p| {
                Ok(value(p))
            })?;
        }
        let seed = transaction("work", "seed", None, &base, delta()?)?;
        ensure!(
            seed.objects
                .keys()
                .filter(|k| k.starts_with("blob/"))
                .count()
                == files + 31
        );
        let mut branches = vec![];
        let mut changes = vec![];
        for who in 0..workers {
            let task = format!("w{who}");
            let mut tip = repo.branch(&task, &base.head)?;
            branches.push(transaction(&task, &task, None, &tip, Rows::new())?);
            let mut series = Vec::with_capacity(steps);
            for i in 0..steps {
                let value =
                    |p: &str| File::plain(format!("{p}:worker-{who:02}:{i:06}\n").into_bytes());
                let edits = (k * who..k * (who + 1))
                    .map(path)
                    .map(|p| Change::Put(p.clone(), value(&p)))
                    .collect();
                let request = format!("{task}-{i}");
                let next =
                    repo.record_fast(&task, &tip, edits, &request, "measure", |p| Ok(value(p)))?;
                let objects = delta()?;
                ensure!(objects.contains_key(&format!("commit/{}", next.head)));
                series.push(transaction(&task, &request, Some(&tip), &next, objects)?);
                tip = next;
            }
            changes.push(series);
        }
        drop(db);
        drop(repo);
        tmp.close()?;
        Ok(Self {
            seed,
            branches,
            changes,
            files,
        })
    }

    fn cell(&self, mode: &str, w: usize, round: usize) -> Result<Value> {
        let tmp = scratch()?;
        let dir = tmp.path();
        let steps = self.changes[0].len();
        let initial = std::iter::once(&self.seed).chain(&self.branches[..w]);
        let mut seed_writer = store::workers(dir, mode, 1)?.remove(0);
        for record in initial.clone() {
            ensure!(seed_writer.write(record)?);
        }
        drop(seed_writer);
        let writers = store::workers(dir, mode, w)?;
        let mut result = measure(writers, steps, |who, step, writer, _: &mut ()| {
            ensure!(writer.write(&self.changes[who][step])?);
            Ok(())
        })?;
        let (bytes, allocated) = sizes(dir)?;
        // One writer ready to serve a retry. Full audit below is separate.
        let start = Instant::now();
        let mut reopened = store::workers(dir, mode, 1)?.remove(0);
        ensure!(!reopened.write(&self.changes[0][0])?);
        let reopen_us = start.elapsed().as_secs_f64() * 1e6;
        drop(reopened);
        let mut expected = Rows::new();
        for record in initial.chain(self.changes[..w].iter().flatten()) {
            expected.extend(record.rows().map(|(k, v)| (k.clone(), v.clone())));
        }
        let start = Instant::now();
        let actual = store::load(dir, mode, 0)?;
        let load_us = start.elapsed().as_secs_f64() * 1e6;
        ensure!(actual == expected, "{mode}: trace mismatch");
        tmp.close()?;
        result.as_object_mut().unwrap().extend(json!({"mode":mode,"w":w,"k":2,"files":self.files,
            "steps":steps,"round":round,"bytes":bytes,"allocated_bytes":allocated,"reopen_us":reopen_us,
            "load_us":load_us,"verified":true,"rows":expected.len()}).as_object().unwrap().clone());
        Ok(result)
    }
}

pub fn run() -> Result<()> {
    let trace = Trace::generate(40_000, 16, 448)?;
    for round in 1..=3 {
        let mut order = COMPARISON;
        order.rotate_left(round - 1);
        for w in [1, 16] {
            for mode in order {
                println!("{}", trace.cell(mode, w, round)?);
            }
            order.rotate_left(1);
        }
    }
    Ok(())
}

#[test]
fn replay_core_objects() -> Result<()> {
    let trace = Trace::generate(12, 2, 3)?;
    for mode in COMPARISON {
        assert_eq!(trace.cell(mode, 2, 0)?["records"], 6);
    }
    Ok(())
}
