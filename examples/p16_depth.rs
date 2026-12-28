//! p16_depth [--fast] [N ...] (default: 0 8 64 256). One fresh hub per depth.
//! --fast warms and times ready_batch instead of the full diagnostic batch.
//! The inbox is target-local. Park the other receipts at the same head so
//! every run has the same 256 sources, submission payloads and ticket count.
#[path = "common/meters.rs"]
mod meters;

use anyhow::{Context, Result, ensure};
use meters::{cpu_ns, vfs};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Instant};
use tabula_rasa::{Change, ConflictKind, File, Repo, Stats, Tip};

const JOBS: usize = 256;

fn save(r: &Repo, name: &str, path: &str, body: &str) -> Result<Tip> {
    let file = File::plain(body.as_bytes().to_vec());
    let plan = r.confirm(name, vec![Change::Put(path.into(), file.clone())])?;
    r.record(&plan, &[], name, name, |_| Ok(file.clone()))
}

fn verify(r: &Repo, candidate: &str, path: &str) -> Result<String> {
    r.verify(
        candidate,
        &[path.into()],
        &["/bin/test".into(), "-s".into(), path.into()],
    )
}

fn seed(path: &Path) -> Result<()> {
    let r = Repo::init(path)?;
    let base = save(&r, "work", "shared", "base")?;
    r.branch("winner", &base.head)?;
    let winner = save(&r, "winner", "shared", "winner")?;
    let candidate = r.propose("main", &winner.head)?;
    let main = r.adopt(&verify(&r, &candidate, "shared")?, "publish-winner")?;
    ensure!(main.head == winner.head);
    r.branch("park", &main.head)?;
    for i in 0..JOBS {
        let name = format!("old-{i:03}");
        r.branch(&name, &base.head)?;
        save(&r, &name, "shared", &name)?;
    }
    r.branch("fresh", &base.head)?;
    save(&r, "fresh", "independent", "fresh")?;
    Ok(())
}

fn pending(path: &Path) -> Result<usize> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let count: i64 = db.query_row(
        "SELECT count(*) FROM submissions WHERE target='main' AND adopted IS NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(count.try_into()?)
}

#[derive(Serialize)]
struct Stage {
    #[serde(skip)]
    start: Instant,
    #[serde(skip)]
    end: Instant,
    wall_ns: u64,
    cpu_ns: Option<u64>,
    sqlite_vfs: vfs::Io,
    stats: Stats,
}

fn measure<T>(r: &Repo, work: impl FnOnce() -> Result<T>) -> Result<(T, Stage)> {
    r.take_stats();
    vfs::take();
    let cpu = cpu_ns();
    let start = Instant::now();
    let value = work()?;
    let end = Instant::now();
    let stage = Stage {
        start,
        end,
        wall_ns: (end - start).as_nanos() as u64,
        cpu_ns: cpu_ns().zip(cpu).map(|(end, start)| end - start),
        sqlite_vfs: vfs::take(),
        stats: r.take_stats(),
    };
    Ok((value, stage))
}

fn trial(seed: &Path, n: usize, fast: bool) -> Result<Value> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("hub");
    // Copy only the closed seed, keeping even actor-dependent commit IDs fixed.
    fs::copy(seed, &path)?;
    let r = Repo::open(&path)?;
    let main = r.tip("main")?;
    let park = r.tip("park")?;
    let base = r.tip("work")?;
    let fresh = r.tip("fresh")?;
    let mut older = Vec::new();
    for i in 0..JOBS {
        let target = if i < n { "main" } else { "park" };
        let name = format!("old-{i:03}");
        let source = r.tip(&name)?;
        let receipt = r.submit(target, &source.head, &name, &[])?;
        ensure!(receipt.adopted.is_none());
        older.push(receipt);
    }
    let pick = if fast { Repo::ready_batch } else { Repo::batch };
    let parked = pick(&r, "park", 1)?;
    let warm = pick(&r, "main", 1)?;
    for (pack, count) in [(&parked, JOBS - n), (&warm, n)] {
        ensure!(pack.candidate.is_none() && pack.included.is_empty());
        ensure!(pack.conflicts.len() == count && pack.details.len() == count);
        ensure!(
            pack.rows_decoded == count && pack.rows_compared == count && pack.rows_suppressed == 0
        );
    }
    for old in &older {
        let pack = if old.target == "main" { &warm } else { &parked };
        let ticket = &pack.details[&old.submission.request];
        ensure!(ticket.base == base.head && ticket.left == main.head);
        ensure!(ticket.right == old.submission.source && ticket.paths.len() == 1);
        ensure!(ticket.paths["shared"].kind == ConflictKind::Content);
    }
    let before = pending(&path)?;
    ensure!(before == n && r.tip("main")? == main);

    // No probe between submit and batch. The single new pending row follows
    // all old rows; the baseline SELECT loads them all even with limit one.
    let (receipt, submit) = measure(&r, || r.submit("main", &fresh.head, "fresh", &[]))?;
    let (pack, batch) = measure(&r, || pick(&r, "main", 1))?;
    let candidate = pack
        .candidate
        .as_deref()
        .context("no independent candidate")?;
    let (proof, check) = measure(&r, || verify(&r, candidate, "independent"))?;
    let (tip, adopt) = measure(&r, || r.adopt(&proof, "publish-fresh"))?;

    ensure!(receipt.adopted.is_none() && pack.included == ["fresh"]);
    ensure!(pack.waiting.is_empty() && pack.deferred.is_empty() && pack.reused.is_empty());
    ensure!(pack.rows_suppressed == if fast { n } else { 0 });
    ensure!(pack.rows_decoded + pack.rows_suppressed == before + 1);
    ensure!(pack.rows_compared == pack.rows_decoded);
    if fast {
        ensure!(pack.conflicts.is_empty() && pack.details.is_empty());
    } else {
        ensure!(pack.conflicts == warm.conflicts && pack.details.len() == n);
        for (name, ticket) in &warm.details {
            ensure!(pack.details[name].id == ticket.id, "changed ticket: {name}");
        }
    }
    drop(r);
    let r = Repo::open(&path)?;
    ensure!(r.tip("main")? == tip && tip.generation == main.generation + 1);
    ensure!(r.tip("park")? == park && pending(&path)? == before);
    let status = r
        .status("main", "fresh")?
        .context("missing fresh receipt")?;
    ensure!(status.submission == receipt.submission && status.adopted.as_ref() == Some(&tip));
    r.audit_full(&tip.head)?;
    ensure!(r.commit(&tip.head)?.parents == [main.head.as_str(), fresh.head.as_str()]);
    ensure!(r.index(&tip.head)?.len() == 2);
    for (key, body) in [("shared", "winner"), ("independent", "fresh")] {
        ensure!(r.read(&tip.head, key)? == File::plain(body.as_bytes().to_vec()));
    }
    for old in &older {
        let name = &old.submission.request;
        ensure!(r.status(&old.target, name)?.as_ref() == Some(old));
        ensure!(r.tip(name)?.head == old.submission.source);
        ensure!(r.read(&old.submission.source, "shared")? == File::plain(name.as_bytes().to_vec()));
    }

    Ok(json!({
        "fast": fast, "n": n, "parked": JOBS - n, "main_before": main, "main_after": tip,
        "pending_before_submit": before, "pending_before_batch": before + 1,
        "rows_decoded": pack.rows_decoded, "rows_compared": pack.rows_compared,
        "rows_suppressed": pack.rows_suppressed,
        "conflicts_reevaluated": pack.rows_compared - pack.included.len(),
        "receipt_us": (submit.end - submit.start).as_micros(),
        "after_receipt_us": (adopt.end - submit.end).as_micros(),
        "batch_verify_adopt_us": (adopt.end - batch.start).as_micros(),
        "elapsed_us": (adopt.end - submit.start).as_micros(),
        "submit": submit, "batch": batch, "verify": check, "adopt": adopt,
    }))
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let fast = args.next_if(|arg| arg == "--fast").is_some();
    let mut depths = args
        .map(|s| s.parse::<usize>())
        .collect::<Result<Vec<_>, _>>()?;
    if depths.is_empty() {
        depths = vec![0, 8, 64, JOBS];
    }
    ensure!(depths.iter().all(|&n| n <= JOBS), "expected depths 0..=256");
    vfs::install()?;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("seed");
    seed(&path)?;
    for n in depths {
        println!("{}", trial(&path, n, fast)?);
    }
    Ok(())
}
