//! Pinned-version workspace updates with durable, roll-forward recovery.
//!
//! The caller-visible order is: persist intent, change one file, sync, persist
//! progress, and finally publish the new base together with a replay receipt.

use super::{Delta, Local, Pending, Plan, Receipt, Workspace, disk, entry, load, lock, save};
use crate::{
    File, Repo, Tip, check_path,
    error::{ErrorCode, failure},
    store::{BLOB, digest},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

const STAGE_PREFIX: &str = "stage-";

impl Repo {
    pub fn workspace_plan(&self, root: &Path, target: &Tip) -> Result<Plan> {
        let _lock = lock(root)?;
        let local = load(self, root)?;
        prepare(self, root, &local, target)
    }

    pub fn workspace_apply(&self, root: &Path, plan: &Plan, request: &str) -> Result<Workspace> {
        check_path(request)?;
        let _lock = lock(root)?;
        let mut local = load(self, root)?;
        if let Some(receipt) = local.receipts.get(request) {
            if receipt.plan != *plan {
                return Err(conflict(format!(
                    "request {request} was already used for a different plan"
                )));
            }
            return Ok(receipt.result.clone());
        }
        if let Some(pending) = &local.pending {
            if pending.request != request || pending.plan != *plan {
                return Err(conflict(format!(
                    "workspace has pending request {}; cannot apply {request}",
                    pending.request
                )));
            }
        } else {
            if plan.workspace != local.workspace {
                return Err(conflict(format!(
                    "stale plan: expected workspace {:?}, current {:?}",
                    plan.workspace, local.workspace
                )));
            }
            if prepare(self, root, &local, &plan.target)? != *plan {
                return Err(conflict("plan does not match the recomputed update"));
            }
            stop("before-intent");
            let current = self.tip(&local.workspace.task)?;
            if current != plan.target {
                return Err(conflict(format!(
                    "task tip changed: expected {:?}, current {current:?}",
                    plan.target
                )));
            }
            local.pending = Some(Pending {
                request: request.to_owned(),
                plan: plan.clone(),
                done: 0,
            });
            save(root, &local)?;
            stop("after-intent");
        }
        resume(self, root, &mut local)
    }

    pub fn workspace_recover(&self, root: &Path, request: &str) -> Result<Workspace> {
        check_path(request)?;
        let _lock = lock(root)?;
        let mut local = load(self, root)?;
        if let Some(receipt) = local.receipts.get(request) {
            return Ok(receipt.result.clone());
        }
        if !local
            .pending
            .as_ref()
            .is_some_and(|pending| pending.request == request)
        {
            return Err(failure(
                ErrorCode::NotFound,
                format!("no pending or completed request {request}"),
            ));
        }
        resume(self, root, &mut local)
    }
}

fn conflict(message: impl Into<String>) -> anyhow::Error {
    failure(ErrorCode::Conflict, message)
}

fn changes(repo: &Repo, workspace: &Workspace, target: &Tip) -> Result<BTreeMap<String, Delta>> {
    let mut result = BTreeMap::new();
    for path in &workspace.paths {
        check_path(path)?;
        let before = entry(repo, &workspace.base, path)
            .with_context(|| format!("reading base entry {path}"))?;
        let after =
            entry(repo, target, path).with_context(|| format!("reading target entry {path}"))?;
        if before != after {
            result.insert(path.clone(), Delta { before, after });
        }
    }
    Ok(result)
}

fn prepare(repo: &Repo, root: &Path, local: &Local, target: &Tip) -> Result<Plan> {
    if let Some(pending) = &local.pending {
        return Err(conflict(format!(
            "workspace has pending request {}",
            pending.request
        )));
    }
    let current = repo.tip(&local.workspace.task)?;
    if current != *target {
        return Err(conflict(format!(
            "task tip changed: expected {target:?}, current {current:?}"
        )));
    }
    let changes = changes(repo, &local.workspace, target)?;
    for (path, delta) in &changes {
        expect(root, path, &delta.before)?;
    }
    Ok(Plan {
        workspace: local.workspace.clone(),
        target: target.clone(),
        changes,
    })
}

/// Read a work file, rejecting file/directory namespace collisions first.
fn observe(root: &Path, path: &str) -> Result<Option<File<String>>> {
    let mut location = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        location.push(part);
        match location.symlink_metadata() {
            Ok(metadata) => {
                let blocked = if parts.peek().is_some() {
                    !metadata.is_dir()
                } else {
                    metadata.is_dir()
                };
                if blocked {
                    return Err(conflict(format!(
                        "{path}: file/directory or symlink conflict"
                    )));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => break,
            Err(error) => return Err(error).with_context(|| format!("inspecting {path}")),
        }
    }
    disk(root, path).with_context(|| format!("reading work file {path}"))
}

fn expect(root: &Path, path: &str, expected: &Option<File<String>>) -> Result<()> {
    let current = observe(root, path)?;
    if current != *expected {
        return Err(conflict(format!(
            "{path}: expected {expected:?}, current {current:?}"
        )));
    }
    Ok(())
}

fn verify(root: &Path, changes: &BTreeMap<String, Delta>, done: usize) -> Result<()> {
    for (index, (path, delta)) in changes.iter().enumerate() {
        if index < done {
            expect(root, path, &delta.after)?;
        } else if index > done || observe(root, path)? != delta.after {
            // The in-flight step may already have reached the filesystem.
            expect(root, path, &delta.before)?;
        }
    }
    Ok(())
}

fn resume(repo: &Repo, root: &Path, local: &mut Local) -> Result<Workspace> {
    let mut pending = local.pending.clone().context("missing pending update")?;
    check_path(&pending.request)?;
    ensure!(
        !local.receipts.contains_key(&pending.request)
            && pending.plan.workspace == local.workspace
            && pending.done <= pending.plan.changes.len()
            && changes(repo, &local.workspace, &pending.plan.target)? == pending.plan.changes,
        "invalid pending update"
    );
    verify(root, &pending.plan.changes, pending.done)?;

    for (index, (path, delta)) in pending.plan.changes.iter().enumerate().skip(pending.done) {
        if observe(root, path)? != delta.after {
            replace(repo, root, path, delta, &pending.plan.target)?;
            stop("after-file");
        }
        // Also required when resuming a change made just before an interruption.
        sync_parents(root, path, false)?;
        pending.done = index + 1;
        local.pending = Some(pending.clone());
        save(root, local)?;
        stop("after-progress");
    }

    verify(root, &pending.plan.changes, pending.plan.changes.len())?;
    local.workspace.base = pending.plan.target.clone();
    let result = local.workspace.clone();
    local.receipts.insert(
        pending.request,
        Receipt {
            plan: pending.plan,
            result: result.clone(),
        },
    );
    local.pending = None;
    stop("before-finish");
    save(root, local)?;
    stop("after-finish");
    Ok(result)
}

fn replace(repo: &Repo, root: &Path, path: &str, delta: &Delta, target: &Tip) -> Result<()> {
    let destination = root.join(path);
    let Some(after) = &delta.after else {
        expect(root, path, &delta.before)?;
        return fs::remove_file(destination).with_context(|| format!("removing {path}"));
    };
    let body = repo
        .read(&target.head, path)
        .with_context(|| format!("reading target body {path}"))?;
    ensure!(
        digest(BLOB, &body.data) == after.data && body.executable == after.executable,
        "target body does not match its entry: {path}"
    );
    let mut staged = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempfile_in(root.join(".tabula"))?;
    staged.write_all(&body.data)?;
    let mode = if body.executable { 0o700 } else { 0o600 };
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    staged.as_file().sync_all()?;
    // Revalidate before creating ancestors, then again immediately before publication.
    expect(root, path, &delta.before)?;
    sync_parents(root, path, true)?;
    expect(root, path, &delta.before)?;
    if delta.before.is_some() {
        staged
            .persist(destination)
            .with_context(|| format!("replacing {path}"))?;
    } else {
        // An atomic no-replace rename never leaves the file linked at both names.
        crate::kv::publish_dir(staged.path(), &destination)
            .with_context(|| format!("adding {path}"))?;
    }
    Ok(())
}

/// Sync the existing ancestor chain, optionally creating missing directories.
fn sync_parents(root: &Path, path: &str, create: bool) -> Result<()> {
    let mut directory = root.to_path_buf();
    fs::File::open(&directory)?.sync_all()?;
    let Some((parents, _)) = path.rsplit_once('/') else {
        return Ok(());
    };
    for part in parents.split('/') {
        let parent = directory.clone();
        directory.push(part);
        match directory.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(conflict(format!(
                    "{path}: ancestor is not a real directory"
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !create {
                    return Ok(());
                }
                fs::create_dir(&directory).with_context(|| format!("creating parent of {path}"))?;
                fs::File::open(parent)?.sync_all()?;
            }
            Err(error) => return Err(error).with_context(|| format!("inspecting {path}")),
        }
        fs::File::open(&directory)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
fn stop(label: &str) {
    if std::env::var("TABULA_P25_STOP").is_ok_and(|value| value == label) {
        std::process::exit(82);
    }
}

#[cfg(not(test))]
fn stop(_: &str) {}
