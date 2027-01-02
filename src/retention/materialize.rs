//! Ordinary local fetch and offline restore. Neither operation grants GC permission.
use super::Inventory;
use super::Scope;
use crate::{File, Repo, gap::Missing, kv, store::BLOB, work, workspace::fresh_destination};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

impl Repo {
    /// Fill missing proofs and bodies from another local repository without
    /// copying siblings, moving refs, or requiring the full history. Bytes from
    /// the source are always rechecked against the requested immutable ID.
    pub fn fetch_scope(&self, source: &Repo, head: &str, scope: &Scope) -> Result<Inventory> {
        ensure!(
            source.hub_guard.get().is_none() && self.hub_guard.get().is_none(),
            "local handles required"
        );
        source.require_source()?;
        ensure!(source.actor != self.actor, "expected independent stores");
        let tx = self.write()?;
        let mut bytes = 0usize;
        let result = self.inspect_with(head, scope, |kind, id| match self.get(kind, id) {
            Err(e) if e.is::<Missing>() => {
                let body = source.get(kind, id)?;
                bytes = bytes
                    .checked_add(body.len())
                    .context("scope size overflow")?;
                ensure!(
                    bytes <= 256 * 1024 * 1024,
                    "scope batch too large; fetch smaller ranges first"
                );
                ensure!(self.put(kind, &body)? == id, "fetched object mismatch");
                Ok(body)
            }
            other => other,
        })?;
        // A missing dependency on both sides must roll back the whole batch.
        if let Some(gap) = result.missing.first() {
            return Err(Missing::new(&gap.kind, &gap.id)).context("incomplete source scope");
        }
        tx.commit()?;
        Ok(result)
    }

    /// Materialize a complete selected snapshot into a new directory only.
    pub fn restore_scope(&self, head: &str, scope: &Scope, dest: &Path) -> Result<Inventory> {
        let _gate = self.db.unchecked_transaction()?;
        let inv = self.inventory_locked(head, scope)?;
        materialize(&inv, dest, |id| self.get(BLOB, id))?;
        Ok(inv)
    }
}

const MAX_FILES: usize = 100_000;
const MAX_EXPANDED: u64 = 2 * 1024 * 1024 * 1024;

/// Bound logical expansion, not just the bytes of distinct stored blobs.
pub(super) fn check_expansion(
    inv: &Inventory,
    mut body_size: impl FnMut(&str) -> Result<u64>,
) -> Result<()> {
    ensure!(inv.files.len() <= MAX_FILES, "too many files in scope");
    let mut remaining = MAX_EXPANDED;
    let mut sizes = std::collections::BTreeMap::new();
    for file in inv.files.values() {
        let size = match sizes.get(&file.data) {
            Some(&size) => size,
            None => {
                let size = body_size(&file.data)?;
                sizes.insert(&file.data, size);
                size
            }
        };
        remaining = remaining
            .checked_sub(size)
            .context("oversize scope expansion")?;
    }
    Ok(())
}

pub(super) fn materialize(
    inv: &Inventory,
    dest: &Path,
    mut body: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<()> {
    ensure!(inv.ready(), "incomplete snapshot; inspect before restoring");
    let dest = fresh_destination(dest)?;
    let parent = dest.parent().context("missing destination parent")?;
    let temp = tempfile::tempdir_in(parent)?;
    let mut expanded = 0u64;
    for (path, file) in &inv.files {
        let data = body(&file.data)?;
        expanded = expanded
            .checked_add(data.len() as u64)
            .context("scope expansion overflow")?;
        ensure!(
            expanded <= MAX_EXPANDED && inv.files.len() <= MAX_FILES,
            "oversize scope expansion"
        );
        ensure!(
            crate::store::digest(BLOB, &data) == file.data,
            "incorrect restore body"
        );
        work::restore(
            temp.path(),
            path,
            &File {
                data,
                executable: file.executable,
            },
        )?;
    }
    kv::publish_dir(temp.path(), &dest)?;
    let _ = temp.keep();
    fs::File::open(parent)?
        .sync_all()
        .context("published; verify destination")?;
    Ok(())
}
