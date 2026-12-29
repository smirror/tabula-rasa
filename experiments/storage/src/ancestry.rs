//! Hold the final tree shape fixed and grow only the target history. Compare
//! the same already-created candidate with and without Repo's ancestry cache.
use anyhow::{Result, ensure};
use serde_json::json;
use std::time::Instant;
use tabula_rasa::{Change, File, Repo, Tip};

fn append(repo: &Repo, task: &str, old: &Tip, step: usize) -> Result<Tip> {
    let request = format!("{task}-{step:04}");
    let file = File::plain(request.as_bytes().to_vec());
    repo.record_fast(
        task,
        old,
        vec![Change::Put(task.into(), file.clone())],
        &request,
        "measure",
        |_| Ok(file.clone()),
    )
}

pub fn run() -> Result<()> {
    let tmp = crate::scratch()?;
    let db = tmp.path().join("repo");
    let repo = Repo::init(&db)?;
    let mut target = repo.tip("work")?;
    let side = repo.branch("side", &target.head)?;
    let source = append(&repo, "side", &side, 1)?;
    for wave in 1..=448 {
        for slot in 0..4 {
            target = append(&repo, "work", &target, 4 * (wave - 1) + slot)?;
        }
        // Neither timed path pays for the first insertion of this candidate.
        let expected = repo.propose("work", &source.head)?;
        if wave > 32 && wave <= 416 {
            continue;
        }
        let fresh = Repo::open(&db)?;
        let mut order = [("warm", &repo), ("fresh", &fresh)];
        if wave % 2 == 0 {
            order.reverse();
        }
        for (mode, r) in order {
            r.take_stats();
            let start = Instant::now();
            let id = r.propose("work", &source.head)?;
            let elapsed = start.elapsed();
            let stats = r.take_stats();
            ensure!(id == expected && r.candidate(&id)?.expected == target);
            println!(
                "{}",
                json!({"wave":wave,"depth":4*wave,"mode":mode,
                "us":elapsed.as_secs_f64()*1e6,"commit_reads":stats.commit_reads,
                "node_reads":stats.node_reads,"rows_written":stats.rows_written,"verified":true})
            );
        }
    }
    drop(repo);
    tmp.close()?;
    Ok(())
}
