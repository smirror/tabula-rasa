//! Instrumented trial binaries only. Never select a gate from a wire request.
#[path = "../../examples/common/meters.rs"]
mod meters;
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
        Some(Self {
            repo,
            operation,
            start: Instant::now(),
            cpu: cpu_ns(),
        })
    }
}
impl Drop for Trace<'_> {
    fn drop(&mut self) {
        let wall = self.start.elapsed().as_nanos();
        let cpu = cpu_ns().zip(self.cpu).map(|(a, b)| a - b);
        let row = serde_json::json!({"op":self.operation,"wall_ns":wall,"cpu_ns":cpu,"vfs":vfs::take(),"stats":self.repo.take_stats()});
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
