//! Contracts shared by the reference model and the persistent implementation.
#[cfg(test)]
extern crate self as tabula_rasa;

mod authority;
mod cert;
mod change;
mod classify;
mod closed;
mod diagnostics;
mod diff;
mod discovery;
mod error;
mod fetch;
mod file_lock;
mod file_log;
mod gap;
mod gc;
mod history;
pub mod hub;
mod identity;
mod integrate;
mod kv;
mod migration;
#[cfg(feature = "model-lab")]
#[doc(hidden)]
pub mod model_lab;
mod pins;
mod queue;
mod record;
pub mod reference;
mod resolve;
pub mod retention;
mod retry;
mod revert;
#[cfg(test)]
#[path = "../tests/internal/mod.rs"]
mod storage_tests;
mod store;
mod sync;
mod tree;
mod view;
pub mod work;
pub mod workspace;

pub use authority::Rule;
pub use change::{Change, File, check_path, scope};
pub use classify::classify_error;
pub use closed::Checked;
pub use diff::{ContentDelta, PathDelta, WorkState, WorkStatus};
pub use discovery::Discovery;
pub use error::{ErrorCode, RetryPolicy};
pub use file_log::{FileCursor, FileEvent, FileLog};
pub use gc::GcPlan;
pub use history::{Edit, Rewrite};
pub use identity::{FileIdentity, IdentityStep};
pub use integrate::{Candidate, PhaseStats, Verification};
pub use queue::{Batch, Retirement, Submission, SubmissionStatus};
pub use record::Plan;
pub use resolve::{Answer, Conflict, ConflictKind, ConflictPath};
pub use store::{Commit, Id, Origin, Repo, Stats, Tip};
pub use sync::{SeriesReport, SyncReport, net};
pub use view::View;
