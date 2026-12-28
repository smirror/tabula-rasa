//! Intentionally slow oracle: no object IDs, sharing, index or workspace I/O.
use crate::{scope, Change, File};
use anyhow::{ensure, Result};
use std::collections::{BTreeMap, BTreeSet};

pub type Snapshot = BTreeMap<String, File<Vec<u8>>>;

/// `visible` is the set of paths with complete namespace proofs, including
/// proven absences. The oracle can see the other entries only for inheritance.
pub fn apply(
    parent: &Snapshot,
    changes: &[Change<Vec<u8>>],
    visible: Option<&BTreeSet<String>>,
) -> Result<Snapshot> {
    for p in scope(changes)? {
        ensure!(visible.is_none_or(|v| v.contains(p)), "missing proof: {p}");
        let prefix = format!("{p}/");
        ensure!(
            !parent
                .keys()
                .any(|k| k.starts_with(&prefix) || p.starts_with(&format!("{k}/"))),
            "file/directory collision: {p}"
        );
    }
    let mut next = parent.clone();
    for change in changes {
        match change {
            Change::Put(p, file) => {
                next.insert(p.clone(), file.clone());
            }
            Change::Delete(p) => {
                ensure!(next.remove(p).is_some(), "absent: {p}");
            }
            Change::Rename(a, b) => {
                ensure!(!parent.contains_key(b), "occupied: {b}");
                let old = next
                    .remove(a)
                    .ok_or_else(|| anyhow::anyhow!("absent: {a}"))?;
                next.insert(b.clone(), old);
            }
        }
    }
    Ok(next)
}

pub fn fixture(n: usize) -> Snapshot {
    (0..n)
        .map(|i| {
            (
                format!("docs/{i:06}"),
                File::plain(format!("document {i}\n").into_bytes()),
            )
        })
        .collect()
}
