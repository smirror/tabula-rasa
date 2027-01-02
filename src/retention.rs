//! Local inspection of immutable snapshot dependencies, independent of remote identities.
mod backup;
mod evidence;
mod frame;
pub use backup::BackupReport;
mod index;
#[cfg(test)]
mod interrupt;
mod ledger;
mod materialize;
#[cfg(test)]
mod negative;
mod ordinary;
mod policy;
pub use ledger::Holdings;
mod reclaim;
pub use reclaim::{CandidateObject, Collection, ReclaimPlan};
mod scope;
pub use evidence::{Evidence, Root, Transfer};
pub use scope::{Inventory, MissingInput, Scope};
