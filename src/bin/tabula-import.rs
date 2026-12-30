//! Offline, one-way import. The legacy reader lives outside the product build.
use anyhow::{Context, Result, ensure};
use std::{env, io, path::Path};
use tabula_rasa::Repo;

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let dest = args
        .next()
        .context("use tools/migrate_v2.py with a new destination")?;
    ensure!(args.next().is_none(), "expected a single destination");
    Repo::import_v2(io::stdin().lock(), Path::new(&dest))
}
