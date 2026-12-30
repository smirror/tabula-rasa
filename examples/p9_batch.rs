//! One immutable input per receipt. Race timings include the first-attempt inventory.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Barrier,
    thread,
    time::Instant,
};
use tabula_rasa::{Change, File, Repo, Tip};

type Objects = BTreeMap<String, (String, i64)>;
type Counts = BTreeMap<String, [i64; 2]>;

fn save(r: &Repo, name: &str, path: &str, s: &str) -> Result<Tip> {
    let value = File::plain(s.as_bytes().to_vec());
    let plan = r.confirm(name, vec![Change::Put(path.to_string(), value.clone())])?;
    r.record(&plan, &[], name, name, |_| Ok(value.clone()))
}
fn verify(r: &Repo, c: &str) -> Result<String> {
    r.verify(
        c,
        &["check".into()],
        &["/bin/test".into(), "-s".into(), "check".into()],
    )
}
fn versions(repo: &Repo) -> Result<Objects> {
    Ok(repo.diagnostic_inventory()?.0)
}
fn delta(after: &Objects, before: &Objects) -> Objects {
    after
        .iter()
        .filter(|(id, _)| !before.contains_key(*id))
        .map(|(id, entry)| (id.clone(), entry.clone()))
        .collect()
}
fn count(objects: &Objects) -> Counts {
    let mut stats = Counts::new();
    for (kind, size) in objects.values() {
        let slot = stats.entry(kind.clone()).or_default();
        slot[0] += 1;
        slot[1] += size;
    }
    stats
}

struct Job {
    name: String,
    path: String,
    head: String,
}
struct Receipt {
    start: Instant,
    accepted: Instant,
    lock_us: u64,
}
fn submit(r: &Repo, job: &Job) -> Result<Receipt> {
    r.take_stats();
    let start = Instant::now();
    r.submit("main", &job.head, &job.name, &[])?;
    Ok(Receipt {
        start,
        accepted: Instant::now(),
        lock_us: r.take_stats().lock_wait_us,
    })
}
fn burst(path: &Path, jobs: &[Job]) -> Result<Vec<Receipt>> {
    let connections = jobs
        .iter()
        .map(|_| Repo::open(path))
        .collect::<Result<Vec<_>>>()?;
    let gate = Barrier::new(jobs.len());
    thread::scope(|scope| {
        let workers: Vec<_> = jobs
            .iter()
            .zip(connections)
            .map(|(job, r)| {
                let gate = &gate;
                scope.spawn(move || {
                    gate.wait();
                    submit(&r, job)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|h| h.join().expect("submitter panicked"))
            .collect()
    })
}

// Optional observers let newer experiments reuse this fixture and oracle.
pub trait Strategy {
    fn sample(&mut self, _phase: &str) {}
    fn prepare(&mut self, r: &Repo, w: usize) -> Result<tabula_rasa::Batch> {
        r.batch("main", w)
    }
    fn check(&mut self, r: &Repo, c: &str) -> Result<String> {
        verify(r, c)
    }
}
struct Original;
impl Strategy for Original {}

pub fn trial(w: usize, mode: &str, strategy: &mut impl Strategy) -> Result<Value> {
    let race = mode == "race";
    let mixed = mode == "mixed";
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("hub");
    let r = Repo::init(&path)?;
    let base = save(&r, "work", "check", "present")?;
    let initial = r.adopt(&verify(&r, &r.propose("main", &base.head)?)?, "base")?;
    ensure!(initial.head == base.head);
    let original = versions(&r)?;
    let mut jobs = Vec::new();
    for i in 0..w {
        let name = format!("job-{i}");
        let path = if mixed && i < w / 2 {
            "check".into()
        } else {
            name.clone()
        };
        r.branch(&name, &base.head)?;
        let head = save(&r, &name, &path, &name)?.head;
        jobs.push(Job { name, path, head });
    }
    let recorded = versions(&r)?;
    // The competing writer has a verified fast-forward ready on the same base.
    let other = if race {
        r.branch("other", &base.head)?;
        let head = save(&r, "other", "other", "extra")?.head;
        Some(verify(&r, &r.propose("main", &head)?)?)
    } else {
        None
    };
    let mut snapshot = None;
    let ready = versions(&r)?;
    let receipts = if mode == "burst" || mixed {
        burst(&path, &jobs)?
    } else {
        jobs.iter()
            .map(|j| submit(&r, j))
            .collect::<Result<Vec<_>>>()?
    };
    let mut attempts = Vec::new();
    let mut winner = None;
    let drain = Instant::now();
    let (tip, end, pack, proof) = loop {
        strategy.sample("start");
        let start = Instant::now();
        let pack = strategy.prepare(&r, w)?;
        let prepared = Instant::now();
        strategy.sample("prepare");
        let proof = strategy.check(&r, pack.candidate.as_deref().context("no candidate")?)?;
        let verified = Instant::now();
        strategy.sample("verify");
        if let Some(other) = &other
            && winner.is_none()
        {
            // Capture the first attempt before the competing adoption.
            snapshot = Some(versions(&r)?);
            winner = Some(r.adopt(other, "winner")?);
        }
        strategy.sample("interruption");
        let adopting = Instant::now();
        let result = r.adopt(&proof, "batch");
        let end = Instant::now();
        strategy.sample("adopt");
        attempts.push(json!({"batch_us":(prepared-start).as_micros(),
            "verify_us":(verified-prepared).as_micros(),"adopt_us":(end-adopting).as_micros()}));
        if race && attempts.len() == 1 {
            ensure!(result.unwrap_err().to_string().starts_with("stale tip:"));
            ensure!(pack.included.len() == w && Some(r.tip("main")?) == winner);
            continue;
        }
        break (result?, end, pack, proof);
    };
    let first = match snapshot {
        Some(first) => first,
        None => versions(&r)?,
    };
    drop(r);
    let r = Repo::open(&path)?;
    ensure!(r.tip("main")? == tip && tip.generation == initial.generation + 1 + i64::from(race));
    let all = versions(&r)?;
    let start = Instant::now();
    let mut bundle = vec![];
    r.send(&tip.head, &mut bundle)?;
    let dest = tmp.path().join("peer");
    let peer = Repo::init(&dest)?;
    ensure!(peer.receive(bundle.as_slice(), "copy")? == tip.head);
    let reached = versions(&peer)?;
    let generated = delta(&all, &ready);
    let first_increment = delta(&first, &ready);
    let stale = if race {
        delta(&first_increment, &reached)
    } else {
        Objects::new()
    };
    let identify_us = start.elapsed().as_micros();
    let competitor = delta(&ready, &recorded);
    let workload = delta(&delta(&all, &original), &competitor);
    let outside = delta(&workload, &reached);
    if race {
        ensure!(stale.keys().all(|id| outside.contains_key(id)));
        ensure!(stale.len() + 2 == outside.len()); // only the successful candidate and proof remain
    }
    peer.audit_full(&tip.head)?;
    check_tree(&peer, &base.head, &BTreeMap::from([("check", "present")]))?;
    let mut expected = BTreeMap::from([("check", "present")]);
    if let Some(winner) = &winner {
        ensure!(winner.generation == initial.generation + 1);
        expected.insert("other", "extra");
        check_tree(&peer, &winner.head, &expected)?;
    }
    let pending = if mixed { w / 2 - 1 } else { 0 };
    ensure!(pack.conflicts.len() == pending && pack.included.len() == w - pending);
    ensure!(pack.deferred.is_empty() && pack.waiting.is_empty());
    let included: BTreeSet<_> = pack.included.iter().collect();
    ensure!(included.len() == w - pending);
    // Derive the expected winner from the durable queue, not the batch report
    // or thread scheduling after commit. All shared edits differ on one line.
    let first_shared = if mixed {
        r.diagnostic_submissions("main")?
            .into_iter()
            .map(|(name, _)| name)
            .find(|name| jobs.iter().any(|j| j.name == *name && j.path == "check"))
    } else {
        None
    };
    let mut rows = Vec::new();
    for (job, receipt) in jobs.iter().zip(&receipts) {
        let adopted = included.contains(&job.name);
        let shared = job.path == "check";
        ensure!(adopted == (!shared || first_shared.as_ref() == Some(&job.name)));
        ensure!(pack.conflicts.contains_key(&job.name) != adopted);
        ensure!(reached.contains_key(&job.head) == adopted);
        let status = r.status("main", &job.name)?.context("missing receipt")?;
        ensure!(
            status.submission.source == job.head
                && status.adopted.as_ref() == adopted.then_some(&tip)
        );
        ensure!(r.read(&job.head, &job.path)? == File::plain(job.name.as_bytes().to_vec()));
        if adopted {
            ensure!(peer.commit(&job.head)?.parents == [base.head.as_str()]);
            ensure!(peer.read(&job.head, &job.path)? == File::plain(job.name.as_bytes().to_vec()));
            expected.insert(&job.path, &job.name);
        }
        rows.push(json!({"job":job.name, "shared":shared,"adopted":adopted,
            "receipt_us":(receipt.accepted-receipt.start).as_micros(),"lock_us":receipt.lock_us,
            "queue_us":(drain-receipt.accepted).as_micros(),
            "after_receipt_us":(end-receipt.accepted).as_micros(),
            "elapsed_us":(end-receipt.start).as_micros()}));
    }
    check_tree(&peer, &tip.head, &expected)?;
    // Do not poll with batch again: it may persist a second conflict ticket.
    // Fault injection is confined to a disposable checkpoint. There is no
    // synchronous compaction stage or physical reclamation claim.
    let recovery = if race {
        ensure!(!stale.is_empty());
        let omitted = stale.keys().map(String::as_str).collect::<Vec<_>>();
        Some(r.diagnostic_recovery(&omitted, |reopened, elapsed| {
            ensure!(versions(reopened)? == delta(&all, &stale));
            reopened.audit_full(&tip.head)?;
            check_tree(reopened, &tip.head, &expected)?;
            ensure!(reopened.adopt(&proof, "batch")? == tip && reopened.tip("main")? == tip);
            for job in &jobs {
                ensure!(
                    reopened
                        .status("main", &job.name)?
                        .unwrap()
                        .adopted
                        .as_ref()
                        == Some(&tip)
                );
            }
            Ok(json!({"delete_us":elapsed.as_micros(), "scope":"disposable_checkpoint"}))
        })?)
    } else {
        None
    };
    let earliest = receipts.iter().map(|r| r.start).min().unwrap();
    let peak = receipts
        .iter()
        .map(|at| {
            receipts
                .iter()
                .filter(|r| r.start <= at.start && at.start < r.accepted)
                .count()
        })
        .max()
        .unwrap();
    Ok(
        json!({"w":w,"mode":mode,"requests":rows,"attempts":attempts,
        "wall_us":(end-earliest).as_micros(),"peak_submits":peak,
        "recorded":count(&delta(&recorded,&original)),
        "competitor":count(&competitor),"first":count(&first_increment),
        "retry":count(&delta(&all,&first)),"generated":count(&generated),
        "retained":count(&delta(&generated,&stale)),"stale":count(&stale),
        "outside_history":count(&outside),"in_history":count(&delta(&workload,&outside)),
        "bundle_bytes":bundle.len(),"identify_us":identify_us,"recovery":recovery}),
    )
}
fn check_tree(peer: &Repo, head: &str, expected: &BTreeMap<&str, &str>) -> Result<()> {
    ensure!(peer.index(head)?.len() == expected.len(), "wrong path set");
    for (key, data) in expected {
        ensure!(
            peer.read(head, key)? == File::plain(data.as_bytes().to_vec()),
            "wrong file {key}"
        );
    }
    Ok(())
}
fn main() -> Result<()> {
    for w in [1, 4, 16] {
        for mode in ["ordinary", "race", "burst", "mixed"] {
            if w > 1 || mode != "mixed" {
                println!("{}", trial(w, mode, &mut Original)?);
            }
        }
    }
    Ok(())
}
