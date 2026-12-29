//! Instrumented trial binaries only. Never select a gate from a wire request.
#[path = "../../examples/common/meters.rs"]
mod meters;
pub(crate) mod prepare;
use crate::Repo;
use meters::{cpu_ns, vfs};
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

pub fn install() -> anyhow::Result<()> {
    if std::env::var_os("TABULA_TRIAL_STATS").is_some() {
        vfs::install()?;
    }
    Ok(())
}

pub struct Trace<'a> {
    repo: &'a Repo,
    operation: &'static str,
    start: Instant,
    cpu: Option<u64>,
}
impl<'a> Trace<'a> {
    pub fn begin(repo: &'a Repo, operation: &'static str) -> Option<Self> {
        std::env::var_os("TABULA_TRIAL_STATS")?;
        repo.take_stats();
        vfs::take();
        let detail =
            operation == "prepare" && std::env::var("TABULA_PREPARE_DETAIL").as_deref() == Ok("1");
        let start = Instant::now();
        if detail {
            repo.prepare.start(start);
        }
        Some(Self {
            repo,
            operation,
            start,
            cpu: cpu_ns(),
        })
    }
}
impl Drop for Trace<'_> {
    fn drop(&mut self) {
        let end = Instant::now();
        let wall = (end - self.start).as_nanos();
        let cpu = cpu_ns().zip(self.cpu).map(|(a, b)| a - b);
        let mut row = serde_json::json!({"op":self.operation,"wall_ns":wall,"cpu_ns":cpu,"vfs":vfs::take(),"stats":self.repo.take_stats()});
        if self.operation == "prepare"
            && let Some(detail) = self.repo.prepare.finish(end)
        {
            row["prepare_detail"] = detail;
        }
        let _ = writeln!(std::io::stderr().lock(), "{row}");
    }
}

pub(crate) fn gate(point: &str) {
    static USED: AtomicBool = AtomicBool::new(false);
    if std::env::var("TABULA_HUB_GATE").as_deref() != Ok(point) || USED.swap(true, Ordering::SeqCst)
    {
        return;
    }
    println!("{}", serde_json::json!({"gate":point}));
    std::io::stdout().flush().expect("signal test parent");
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .expect("trial control");
    if line.trim() != "continue" {
        std::process::exit(85);
    }
}
