//! Reuse the P9 workload and independent post-adoption oracle, adding phase costs.
#[allow(dead_code)]
#[path = "p9_batch.rs"]
mod fixture;
#[path = "common/meters.rs"]
mod meters;
use anyhow::{Result, ensure};
use meters::{cpu_ns, vfs};
use serde::Serialize;
use std::time::Instant;
use tabula_rasa::{Batch, Repo, Rule};

#[derive(Serialize)]
struct Phase {
    phase: String,
    wall_ns: u64,
    cpu_ns: Option<u64>,
    io: vfs::Io,
}

#[derive(Default)]
struct Run {
    clock: Option<(Instant, Option<u64>)>,
    stages: Vec<Phase>,
    closed: bool,
    reuse_batch: bool,
    reuse_check: bool,
    prior: Option<String>,
    joins_saved: usize,
    checks_saved: usize,
}
impl fixture::Strategy for Run {
    fn prepare(&mut self, r: &Repo, w: usize) -> Result<Batch> {
        if self.reuse_batch
            && let Some(prior) = &self.prior
        {
            let batch = r
                .retry_batch(prior)?
                .ok_or_else(|| anyhow::anyhow!("expected a retry hit"))?;
            self.joins_saved += batch.included.len() - 1;
            return Ok(batch);
        }
        r.batch("main", w)
    }
    fn check(&mut self, r: &Repo, c: &str) -> Result<String> {
        let proof = if self.closed {
            let prior = if self.reuse_check {
                self.prior.as_deref()
            } else {
                None
            };
            let outcome = r.verify_rule(c, &Rule::nonempty("check"), prior)?;
            ensure!(outcome.reused == prior.is_some());
            self.checks_saved += usize::from(outcome.reused);
            outcome.proof
        } else {
            r.verify(
                c,
                &["check".into()],
                &["/bin/test".into(), "-s".into(), "check".into()],
            )?
        };
        self.prior = Some(proof.clone());
        Ok(proof)
    }
    fn sample(&mut self, phase: &str) {
        let now = Instant::now();
        let cpu = cpu_ns();
        let io = vfs::take();
        if phase != "start" {
            let (start, before) = self.clock.unwrap();
            self.stages.push(Phase {
                phase: phase.to_owned(),
                wall_ns: (now - start).as_nanos() as u64,
                cpu_ns: cpu.zip(before).map(|(end, begin)| end - begin),
                io,
            });
        }
        self.clock = Some((now, cpu));
    }
}

fn main() -> Result<()> {
    vfs::install()?;
    let choice = std::env::args().nth(1).unwrap_or_else(|| "full".into());
    ensure!(matches!(
        choice.as_str(),
        "full" | "calc" | "closed-full" | "closed-calc" | "closed-reuse"
    ));
    for mode in ["ordinary", "race", "burst", "mixed"] {
        let mut run = Run {
            closed: choice.starts_with("closed-"),
            reuse_batch: !choice.ends_with("full"),
            reuse_check: choice == "closed-reuse",
            ..Run::default()
        };
        let mut result = fixture::trial(16, mode, &mut run)?;
        if run.reuse_batch && mode == "race" {
            ensure!(
                result["retry"]["commit"][0] == 1
                    && result["stale"].get("commit").is_none()
                    && result["stale"].get("node").is_none()
            );
        }
        result["strategy"] = serde_json::json!({"name":choice,"joins_saved":run.joins_saved,"checks_saved":run.checks_saved});
        result["stages"] = serde_json::to_value(run.stages)?;
        println!("{result}");
    }
    Ok(())
}
