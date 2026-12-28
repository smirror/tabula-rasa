//! Reuse the P9 workload and independent post-adoption oracle, adding phase costs.
#[allow(dead_code)]
#[path = "p9_batch.rs"]
mod fixture;
#[path = "common/meters.rs"]
mod meters;
use anyhow::Result;
use meters::{cpu_ns, vfs};
use serde::Serialize;
use std::time::Instant;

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
}
impl fixture::Strategy for Run {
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
    for mode in ["ordinary", "race", "burst", "mixed"] {
        let mut run = Run::default();
        let mut result = fixture::trial(16, mode, &mut run)?;
        result["stages"] = serde_json::to_value(run.stages)?;
        println!("{result}");
    }
    Ok(())
}
