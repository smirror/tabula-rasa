//! Contracts shared by the reference model and the persistent implementation.
#[cfg(test)]
extern crate self as tabula_rasa;
mod cert;
mod closed;
mod diagnostics;
mod diff;
mod discovery;
mod error;
mod kv;
mod migration;
mod pins;
#[cfg(test)]
#[path = "../tests/internal/mod.rs"]
mod storage_tests;
pub use closed::{Checked, Rule};
mod file_log;
mod gap;
mod gc;
mod identity;
#[cfg(feature = "model-lab")]
#[doc(hidden)]
pub mod model_lab;
pub mod retention;
mod retry;
pub use diff::{ContentDelta, PathDelta, WorkState, WorkStatus};
pub use discovery::Discovery;
pub use error::{ErrorCode, RetryPolicy, classify_error};
pub use file_log::{FileCursor, FileEvent, FileLog};
pub use gc::GcPlan;
pub use identity::{FileIdentity, IdentityStep};
mod fetch;
mod history;
pub mod hub;
mod integrate;
mod queue;
mod resolve;
mod revert;
mod sync;
pub use history::{Edit, Rewrite};
pub use queue::{Batch, Retirement, Submission, SubmissionStatus};
pub use resolve::{Answer, Conflict, ConflictKind, ConflictPath};
pub use sync::{SeriesReport, SyncReport, net};
mod view;
pub use integrate::{Candidate, PhaseStats, Verification};
pub use view::View;
mod record;
pub mod reference;
mod store;
mod tree;
pub mod work;
pub mod workspace;
pub use record::Plan;
pub use store::{Commit, Id, Origin, Repo, Stats, Tip};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct File<T> {
    pub data: T,
    pub executable: bool,
}

impl<T> File<T> {
    pub fn plain(data: T) -> Self {
        Self {
            data,
            executable: false,
        }
    }
}

/// A rename is indivisible. Each endpoint may occur once per operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Change<T> {
    Put(String, File<T>),
    Delete(String),
    Rename(String, String),
}

pub fn check_path(path: &str) -> Result<()> {
    // A deliberately portable subset; avoid case-folding aliases on macOS.
    ensure!(!path.is_empty() && path.len() <= 240, "invalid path length");
    for part in path.split('/') {
        ensure!(
            !matches!(part, "" | "." | ".." | ".git" | ".tabula")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b)),
            "unsupported path: {path}"
        );
    }
    Ok(())
}

pub fn scope<T>(changes: &[Change<T>]) -> Result<BTreeSet<&str>> {
    ensure!(!changes.is_empty(), "empty selection");
    let mut paths = BTreeSet::new();
    let mut insert = |path| -> Result<()> {
        check_path(path)?;
        ensure!(paths.insert(path), "duplicate endpoint: {path}");
        Ok(())
    };
    for change in changes {
        match change {
            Change::Put(p, _) | Change::Delete(p) => insert(p.as_str())?,
            Change::Rename(a, b) => {
                insert(a.as_str())?;
                insert(b.as_str())?;
            }
        }
    }
    for p in &paths {
        for (end, _) in p.match_indices('/') {
            ensure!(!paths.contains(&p[..end]), "overlapping endpoints: {p}");
        }
    }
    Ok(paths)
}
