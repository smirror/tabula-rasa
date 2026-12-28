//! Shared-target comparison. Run from a disposable parent (TMPDIR); stdout is JSONL.
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    path::Path,
    sync::{Barrier, mpsc},
    thread,
    time::Instant,
};
use tabula_rasa::{Change, File, Repo, Tip};

fn key(i: usize) -> String {
    format!("docs/{i:06}")
}
fn value(i: usize, round: usize) -> File<Vec<u8>> {
    File::plain(format!("{i}:{round}").into_bytes())
}
fn save(r: &Repo, task: &str, start: usize, n: usize, round: usize) -> Result<Tip> {
    let edits = (start..start + n)
        .map(|i| Change::Put(key(i), value(i, round)))
        .collect();
    let plan = r.confirm(task, edits)?;
    r.record(&plan, &[], &format!("edit-{task}-{round}"), "update", |p| {
        Ok(value(p[5..].parse()?, round))
    })
}
fn verify(r: &Repo, id: &str) -> Result<String> {
    r.verify(id, &[key(0)], &["/bin/test".into(), "-s".into(), key(0)])
}
#[derive(Clone, Copy, serde::Serialize)]
struct Cell<'a> {
    n: usize,
    k: usize,
    w: usize,
    target: &'a str,
    queued: bool,
    prebuilt: bool,
}

impl Cell<'_> {
    fn run(self, db: &Path, base: &Tip, rounds: usize, audit: bool) -> Result<()> {
        let Self {
            k,
            w,
            target,
            queued,
            prebuilt,
            ..
        } = self;
        let owner = Repo::open(db)?;
        if target != "main" {
            owner.branch(target, &base.head)?;
        }
        let initial = owner.tip(target)?;
        let gate = Barrier::new(w + 1);
        let mut workers = vec![];
        let mut replies = vec![];
        let (notify, events) = mpsc::channel();
        for who in 0..w {
            let r = Repo::open(db)?;
            let task = format!("job-{who}");
            r.branch(&task, &base.head)?;
            let mut inputs = vec![];
            if prebuilt {
                for i in 1..=rounds {
                    inputs.push(save(&r, &task, who * k, k, i)?);
                }
            }
            let (tx, rx) = mpsc::channel();
            replies.push(tx);
            workers.push((r, who, task, inputs, rx));
        }
        owner.take_stats();
        let mut checks = 0;
        let mut retries = 0;
        let mut wait = 0;
        let mut verify_us = 0;
        let mut preparations = 0;
        let mut publications =
            std::collections::BTreeMap::<i64, (String, Vec<(usize, usize)>)>::new();
        let (start, end, rows) = thread::scope(|scope| -> Result<_> {
            let mut handles = vec![];
            for (r, who, task, inputs, rx) in workers {
                let notify = notify.clone();
                let gate = &gate;
                handles.push(scope.spawn(move||->Result<_>{
        let mut data=Vec::new();r.take_stats();gate.wait();
        for i in 1..=rounds {
            let req=format!("{who}-{i}");let begin=Instant::now();
            let tip=if prebuilt {inputs[i-1].clone()}else{save(&r,&task,who*k,k,i)?};
            let record_lock=r.take_stats().lock_wait_us;
            let submitted=Instant::now();let mut receipt=None;let mut attempts=0;let mut verified=0;let mut prep=0;
            let (finish,published)=if queued {
                r.submit(target,&tip.head,&req,&[])?;receipt=Some(submitted.elapsed().as_micros());notify.send(())?;
                let (round,at)=rx.recv()?;ensure!(round==i,"out-of-order acknowledgement");(at,None)
            }else{loop {
                attempts+=1;ensure!(attempts<=128,"starvation {req}");
                let timer=Instant::now();let c=r.propose(target,&tip.head)?;prep+=timer.elapsed().as_micros();
                let timer=Instant::now();let proof=verify(&r,&c)?;verified+=timer.elapsed().as_micros();
                match r.adopt(&proof,&format!("take-{req}")) {
                  Ok(t)=>break (Instant::now(),Some(t)),Err(e) if e.to_string().starts_with("stale tip")=>continue,Err(e)=>return Err(e)
                }
            }};
            let stats=r.take_stats();data.push((finish, published, json!({"who":who,"round":i,"submit_us":finish.duration_since(submitted).as_micros(),"total_us":finish.duration_since(begin).as_micros(),"receipt_us":receipt,"record_wait_us":record_lock,"lock_us":stats.lock_wait_us,"checks":attempts,"verify_us":verified,"prepare_us":prep})));
        }
        Ok(data)
    }));
            }
            drop(notify);
            let start = Instant::now();
            gate.wait();
            if queued {
                let mut done = 0;
                while done < w * rounds {
                    events
                        .recv()
                        .context("worker disconnected before acceptance")?;
                    let timer = Instant::now();
                    let pack = owner.batch(target, 16)?;
                    preparations += timer.elapsed().as_micros();
                    ensure!(
                        pack.conflicts.is_empty() && pack.waiting.is_empty(),
                        "unexpected blocking"
                    );
                    let Some(id) = pack.candidate else { continue };
                    let timer = Instant::now();
                    let proof = verify(&owner, &id)?;
                    verify_us += timer.elapsed().as_micros();
                    checks += 1;
                    owner.adopt(&proof, &format!("publish-{done}"))?;
                    let at = Instant::now();
                    for name in pack.included {
                        let (who, i) = name.split_once('-').unwrap();
                        replies[who.parse::<usize>()?].send((i.parse::<usize>()?, at))?;
                        done += 1;
                    }
                }
            }
            drop(replies);
            let mut rows = vec![];
            let mut end = start;
            for h in handles {
                for (at, published, row) in h.join().expect("worker panicked")? {
                    end = end.max(at);
                    if audit {
                        let who = row["who"].as_u64().unwrap() as usize;
                        let round = row["round"].as_u64().unwrap() as usize;
                        let tip = match published {
                            Some(t) => t,
                            None => owner
                                .status(target, &format!("{who}-{round}"))?
                                .context("missing entry")?
                                .adopted
                                .context("not published")?,
                        };
                        let (head, changes) = publications
                            .entry(tip.generation)
                            .or_insert_with(|| (tip.head.clone(), vec![]));
                        ensure!(*head == tip.head, "two versions for one generation");
                        changes.push((who, round));
                    }
                    rows.push(row);
                }
            }
            Ok((start, end, rows))
        })?;
        wait += owner.take_stats().lock_wait_us;
        for row in &rows {
            let n = row["checks"].as_u64().unwrap();
            checks += n;
            retries += n.saturating_sub(1);
            wait += row["lock_us"].as_u64().unwrap();
            verify_us += row["verify_us"].as_u64().unwrap() as u128;
            preparations += row["prepare_us"].as_u64().unwrap() as u128;
        }
        ensure!(rows.len() == rounds * w, "unfinished submissions");
        if queued {
            ensure!(owner.batch(target, 16)?.candidate.is_none(), "pending work");
            for who in 0..w {
                for i in 1..=rounds {
                    ensure!(
                        owner
                            .status(target, &format!("{who}-{i}"))?
                            .unwrap()
                            .adopted
                            .is_some(),
                        "missing receipt"
                    );
                }
            }
        }
        // Compare the entire final tree against one independent atomic application.
        owner.branch("oracle", &base.head)?;
        let expected = save(&owner, "oracle", 0, k * w, rounds)?;
        ensure!(
            owner.commit(&owner.tip(target)?.head)?.snapshot
                == owner.commit(&expected.head)?.snapshot,
            "result mismatch"
        );
        if audit {
            // Functional run only. The final history must contain every prior
            // published head. Read every file of each one on a fresh peer.
            let final_tip = owner.tip(target)?;
            let dir = tempfile::tempdir()?;
            let peer = Repo::init(dir.path().join("peer"))?;
            let mut bundle = vec![];
            owner.send(&final_tip.head, &mut bundle)?;
            peer.receive(bundle.as_slice(), "transfer")?;
            let mut model: Vec<_> = (0..self.n).map(|i| value(i, 0)).collect();
            let mut last = vec![0; w];
            let mut generation = initial.generation;
            for (g, (head, changes)) in &publications {
                generation += 1;
                ensure!(*g == generation, "skipped publication");
                for &(who, round) in changes {
                    ensure!(last[who] + 1 == round, "lost or repeated change");
                    last[who] = round;
                    for (offset, file) in model[who * k..(who + 1) * k].iter_mut().enumerate() {
                        *file = value(who * k + offset, round);
                    }
                }
                ensure!(
                    peer.index(head)?.len() == model.len(),
                    "unexpected path set"
                );
                for (i, file) in model.iter().enumerate() {
                    ensure!(
                        peer.read(head, &key(i))? == *file,
                        "restoration mismatch at {g}/{i}"
                    );
                }
            }
            ensure!(
                generation == final_tip.generation
                    && publications[&generation].0 == final_tip.head
                    && last == vec![rounds; w],
                "incomplete history"
            );
        }
        println!(
            "{}",
            json!({"cell":self,"restored_publications":publications.len(),"wall_us":end.duration_since(start).as_micros(),"checks":checks,"retries":retries,"lock_us":wait,"verify_us":verify_us,"prepare_us":preparations,"failed":0,"pending":0,"rows":rows})
        );
        Ok(())
    }
}
fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let n: usize = args.first().context("N required")?.parse()?;
    let small = args.iter().any(|s| s == "pilot");
    let smoke = args.iter().any(|s| s == "smoke");
    let audit = args.iter().any(|s| s == "audit");
    let root = tempfile::tempdir()?;
    let seed = root.path().join("seed");
    let base = {
        let r = Repo::init(&seed)?;
        let head = save(&r, "work", 0, n, 0)?;
        let c = r.propose("main", &head.head)?;
        r.adopt(&verify(&r, &c)?, "init-main")?;
        r.branch("baseline", &head.head)?;
        head
    };
    ensure!(
        !root.path().join("seed-wal").exists(),
        "uncheckpointed seed"
    );
    let mut flip = false;
    for k in [1, 2, 10] {
        for w in [1, 4, 16] {
            if (small || smoke) && (k != 2 || w != 4) {
                continue;
            }
            for target in ["feature", "main"] {
                for prebuilt in [true, false] {
                    for queued in [flip, !flip] {
                        let temp = tempfile::tempdir_in(root.path())?;
                        let db = temp.path().join("store");
                        std::fs::copy(&seed, &db)?;
                        Cell {
                            n,
                            k,
                            w,
                            target,
                            prebuilt,
                            queued,
                        }
                        .run(
                            &db,
                            &base,
                            if smoke { 2 } else { 21 },
                            audit,
                        )?;
                    }
                    flip = !flip;
                }
            }
        }
    }
    Ok(())
}
