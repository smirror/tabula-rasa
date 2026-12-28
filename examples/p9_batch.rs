//! Count generated merge versions separately from intentional records.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Instant,
};
use tabula_rasa::{Change, File, Repo, Tip};

fn save(r: &Repo, name: &str, path: &str, s: &str) -> Result<Tip> {
    let value = File::plain(s.as_bytes().to_vec());
    let plan = r.confirm(name, vec![Change::Put(path.to_string(), value.clone())])?;
    r.record(&plan, &[], name, name, |_| Ok(value.clone()))
}
fn versions(path: &Path) -> Result<BTreeMap<String, (String, i64)>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut q = db.prepare("SELECT id,kind,length(data) FROM objects")?;
    Ok(
        q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?,
    )
}
fn trial(w: usize, race: bool) -> Result<Value> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("hub");
    let r = Repo::init(&path)?;
    let base = save(&r, "work", "check", "present")?;
    let verify = |c: &str| {
        r.verify(
            c,
            &["check".into()],
            &["/bin/test".into(), "-s".into(), "check".into()],
        )
    };
    r.adopt(&verify(&r.propose("main", &base.head)?)?, "base")?;
    let original = versions(&path)?;
    let mut jobs = BTreeSet::new();
    for i in 0..w {
        let key = format!("job-{i}");
        r.branch(&key, &base.head)?;
        let tip = save(&r, &key, &key, &key)?;
        jobs.insert(tip.head.clone());
        r.submit("main", &tip.head, &key, &[])?;
    }
    let ready = versions(&path)?;
    let timer = Instant::now();
    let batch = r.batch("main", w)?;
    let first_us = timer.elapsed().as_micros();
    ensure!(batch.included.len() == w, "incomplete batch");
    let mut proof = verify(&batch.candidate.unwrap())?;
    let computed = versions(&path)?;
    let mut retry_us = 0;
    if race {
        r.branch("other", &base.head)?;
        let competing = save(&r, "other", "other", "extra")?;
        r.adopt(&verify(&r.propose("main", &competing.head)?)?, "winner")?;
        ensure!(r.adopt(&proof, "batch").is_err(), "stale proof");
        let start = Instant::now();
        let second = r.batch("main", w)?;
        retry_us = start.elapsed().as_micros();
        proof = verify(&second.candidate.unwrap())?;
    }
    let tip = r.adopt(&proof, "batch")?;
    let all = versions(&path)?;
    let mut bundle = vec![];
    r.send(&tip.head, &mut bundle)?;
    let dest = tmp.path().join("peer");
    let peer = Repo::init(&dest)?;
    peer.receive(bundle.as_slice(), "copy")?;
    let reached = versions(&dest)?;
    for key in jobs {
        ensure!(reached.contains_key(&key), "squashed record");
    }
    let summarize = |set: &BTreeMap<String, (String, i64)>,
                     prior: &BTreeMap<String, (String, i64)>,
                     in_snapshot: Option<bool>| {
        let mut stats = BTreeMap::<String, [i64; 2]>::new();
        for (key, (kind, size)) in set {
            if prior.contains_key(key)
                || in_snapshot.is_some_and(|s| reached.contains_key(key) != s)
            {
                continue;
            }
            let slot = stats.entry(kind.clone()).or_default();
            slot[0] += 1;
            slot[1] += size;
        }
        stats
    };
    ensure!(
        r.index(&tip.head)?.len() == w + 1 + usize::from(race),
        "wrong snapshot"
    );
    for i in 0..w {
        let k = format!("job-{i}");
        ensure!(peer.read(&tip.head, &k)?.data == k.as_bytes(), "bad merge");
    }
    Ok(
        json!({"w":w,"race":race,"recorded":summarize(&ready,&original,None),"first":summarize(&computed,&ready,None),"first_us":first_us,"retry_us":retry_us,"not_in_final_history":summarize(&computed,&ready,Some(false)),"final_increment":summarize(&all,&ready,Some(true)),"local_only":summarize(&all,&ready,Some(false)),"bundle_bytes":bundle.len()}),
    )
}
fn main() -> Result<()> {
    for w in [1, 4, 16] {
        for race in [false, true] {
            println!("{}", trial(w, race)?);
        }
    }
    Ok(())
}
