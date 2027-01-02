//! Directories bound to a pinned task. Cooperative single-writer, local Unix only.
use crate::{
    File, Id, Repo, Tip, check_path,
    file_lock::FileLock,
    store::{BLOB, digest},
    work,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

mod protection;
#[cfg(test)]
mod recovery;
pub use protection::WorkspaceEvidence;
mod status;
mod update;
pub use status::{State, Status};

const META: &str = ".tabula";
const STATE: &str = "workspace.json";
const MARKER: &str = "TABULA";
const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub id: String,
    pub task: String,
    pub base: Tip,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub workspace: Workspace,
    pub target: Tip,
    pub changes: BTreeMap<String, Delta>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Delta {
    pub before: Option<File<Id>>,
    pub after: Option<File<Id>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Local {
    version: u32,
    actor: String,
    device: u64,
    inode: u64,
    workspace: Workspace,
    pending: Option<Pending>,
    receipts: BTreeMap<String, Receipt>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    request: String,
    plan: Plan,
    done: usize,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    plan: Plan,
    result: Workspace,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    checksum: Id,
    body: String,
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Absolute form of a user path, refusing `..` and symlinks without following them.
fn real(path: &Path) -> Result<PathBuf> {
    ensure!(!path.as_os_str().is_empty(), "empty workspace path");
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => bail!("parent traversal in workspace path"),
            Component::CurDir => continue,
            other => result.push(other),
        }
        if let Some(meta) = metadata(&result)? {
            ensure!(!meta.is_symlink(), "symlink in workspace path");
        }
    }
    Ok(result)
}

fn lock(root: &Path) -> Result<FileLock> {
    let root = real(root)?;
    let before = root.symlink_metadata()?;
    ensure!(before.is_dir(), "workspace is not a directory");
    let dir = fs::File::open(&root)?;
    let after = dir.metadata()?;
    ensure!(
        before.dev() == after.dev() && before.ino() == after.ino(),
        "workspace directory changed"
    );
    dir.try_lock().context("workspace is busy")?;
    Ok(FileLock(dir))
}

fn check_scope(paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "empty selection");
    ensure!(
        paths.windows(2).all(|pair| pair[0] < pair[1]),
        "paths must be sorted and unique"
    );
    for path in paths {
        check_path(path)?;
        for (end, _) in path.match_indices('/') {
            ensure!(
                paths
                    .binary_search_by(|p| p.as_str().cmp(&path[..end]))
                    .is_err(),
                "path prefix collision: {path}"
            );
        }
    }
    Ok(())
}

fn load(repo: &Repo, root: &Path) -> Result<Local> {
    ensure!(
        repo.session().is_none(),
        "workspace requires a local repository handle"
    );
    let root_meta = root.symlink_metadata()?;
    ensure!(root_meta.is_dir(), "workspace is not a directory");
    let dir = root.join(META);
    ensure!(
        metadata(&dir)?.is_some_and(|m| m.is_dir()) && spelled(root, META)?,
        "not a workspace"
    );
    same_device(root_meta.dev(), dir.symlink_metadata()?.dev(), &dir)?;
    let state = dir.join(STATE);
    let state_meta = state.symlink_metadata()?;
    ensure!(
        state_meta.is_file() && state_meta.nlink() == 1 && spelled(&dir, STATE)?,
        "invalid workspace metadata"
    );
    let envelope: Envelope = serde_json::from_slice(&fs::read(state)?)?;
    ensure!(
        envelope.version == VERSION,
        "unsupported workspace metadata version"
    );
    ensure!(
        digest("workspace", envelope.body.as_bytes()) == envelope.checksum,
        "corrupt workspace metadata"
    );
    let local: Local = serde_json::from_str(&envelope.body)?;
    ensure!(
        local.version == VERSION,
        "unsupported workspace metadata version"
    );
    ensure!(
        local.actor == repo.actor,
        "workspace belongs to another repository"
    );
    ensure!(
        local.device == root_meta.dev() && local.inode == root_meta.ino(),
        "workspace directory was moved or copied"
    );
    ensure!(!is_database(root)?, "workspace inside a database directory");
    if let Some(parent) = real(root)?.parent() {
        check_outside(parent)?;
    }
    check_scope(&local.workspace.paths)?;
    if let Some(pending) = &local.pending {
        ensure!(
            pending
                .plan
                .changes
                .keys()
                .all(|p| local.workspace.paths.binary_search(p).is_ok()),
            "pending change outside workspace scope"
        );
    }
    Ok(local)
}

fn write_state(dir: &Path, local: &Local) -> Result<()> {
    let body = serde_json::to_string(local)?;
    let envelope = Envelope {
        version: VERSION,
        checksum: digest("workspace", body.as_bytes()),
        body,
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(&envelope)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(STATE))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn save(root: &Path, local: &Local) -> Result<()> {
    let dir = root.join(META);
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid workspace metadata directory"
    );
    write_state(&dir, local)
}

/// Publish the first metadata directory. The caller owns `root` exclusively.
fn publish_meta(root: &Path, local: &Local) -> Result<()> {
    let tmp = tempfile::tempdir_in(root)?;
    write_state(tmp.path(), local)?;
    let dir = root.join(META);
    ensure!(
        metadata(&dir)?.is_none(),
        "workspace metadata path occupied"
    );
    crate::kv::publish_dir(tmp.path(), &dir)?;
    fs::File::open(root)?.sync_all()?;
    Ok(())
}

/// Whether `dir` lists exactly `name`, rather than only a filesystem alias of it.
fn spelled(dir: &Path, name: &str) -> Result<bool> {
    for child in fs::read_dir(dir)? {
        if child?.file_name() == *name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Renames cannot cross filesystems. Device numbers cannot reveal same-filesystem bind mounts.
fn same_device(root: u64, found: u64, path: &Path) -> Result<()> {
    ensure!(
        root == found,
        "mounted filesystem inside workspace: {}",
        path.display()
    );
    Ok(())
}

fn disk(root: &Path, path: &str) -> Result<Option<File<Id>>> {
    let meta = root.symlink_metadata()?;
    ensure!(meta.is_dir(), "invalid root");
    disk_on(root, meta.dev(), path)
}

fn disk_on(root: &Path, device: u64, path: &str) -> Result<Option<File<Id>>> {
    check_path(path)?;
    let mut full = root.to_owned();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let next = full.join(part);
        let Some(meta) = metadata(&next)? else {
            return Ok(None);
        };
        ensure!(
            spelled(&full, part)?,
            "path spelling differs on disk: {path}"
        );
        same_device(device, meta.dev(), &next)?;
        full = next;
        if parts.peek().is_some() {
            ensure!(meta.is_dir(), "not a directory or symlink above {path}");
            ensure!(
                metadata(&full.join(META))?.is_none(),
                "overlapping workspace above {path}"
            );
            ensure!(!is_database(&full)?, "database directory above {path}");
        } else {
            ensure!(
                meta.is_file() && meta.nlink() == 1,
                "unsupported or aliased file: {path}"
            );
        }
    }
    let file = work::read(root, path)?;
    Ok(Some(File {
        data: digest(BLOB, &file.data),
        executable: file.executable,
    }))
}

fn entry(repo: &Repo, tip: &Tip, path: &str) -> Result<Option<File<Id>>> {
    check_path(path)?;
    let snapshot = repo.commit(&tip.head)?.snapshot;
    let found = repo.lookup(&snapshot, path)?;
    if let Some(file) = &found {
        repo.get(BLOB, &file.data)?;
    }
    Ok(found)
}

fn is_database(dir: &Path) -> Result<bool> {
    const PREFIX: &[u8] = b"Tabula Rasa ";
    let marker = dir.join(MARKER);
    // Only the reserved spelling, as created by `kv`, marks a store.
    if !metadata(&marker)?.is_some_and(|m| m.is_file()) || !spelled(dir, MARKER)? {
        return Ok(false);
    }
    let mut start = Vec::new();
    fs::File::open(marker)?.take(64).read_to_end(&mut start)?;
    Ok(start.starts_with(PREFIX))
}

fn check_outside(path: &Path) -> Result<()> {
    for dir in path.ancestors() {
        ensure!(
            !dir.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(META)),
            "workspace path uses a reserved marker name"
        );
        ensure!(
            metadata(&dir.join(META))?.is_none(),
            "nested workspace or occupied .tabula path"
        );
        ensure!(!is_database(dir)?, "workspace inside a database directory");
    }
    Ok(())
}

/// Reserve no names here. The caller still publishes with no-replace semantics.
pub(crate) fn fresh_destination(path: &Path) -> Result<PathBuf> {
    let path = real(path)?;
    let parent = path.parent().context("missing destination parent")?;
    ensure!(
        parent.symlink_metadata()?.is_dir(),
        "invalid destination parent"
    );
    ensure!(metadata(&path)?.is_none(), "destination already exists");
    check_outside(&path)?;
    Ok(path)
}

fn check_descendants(root: &Path) -> Result<()> {
    let device = root.symlink_metadata()?.dev();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for child in fs::read_dir(dir)? {
            let child = child?;
            ensure!(
                !child.file_name().eq_ignore_ascii_case(META),
                "overlapping workspace"
            );
            if child.file_type()?.is_dir() {
                let path = child.path();
                same_device(device, child.metadata()?.dev(), &path)?;
                ensure!(!is_database(&path)?, "database directory inside workspace");
                pending.push(path);
            }
        }
    }
    Ok(())
}

fn sync_tree(path: &Path) -> Result<()> {
    if path.symlink_metadata()?.is_dir() {
        for child in fs::read_dir(path)? {
            sync_tree(&child?.path())?;
        }
    }
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

fn prepare(repo: &Repo, task: &str, expected: &Tip, paths: &[String]) -> Result<Workspace> {
    ensure!(
        repo.session().is_none(),
        "workspace requires a local repository handle"
    );
    check_scope(paths)?;
    ensure!(repo.tip(task)? == *expected, "task tip changed");
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(|e| anyhow!("random source failed: {e}"))?;
    Ok(Workspace {
        id: format!("{:032x}", u128::from_ne_bytes(random)),
        task: task.to_owned(),
        base: expected.clone(),
        paths: paths.to_vec(),
    })
}

fn binding(repo: &Repo, root: &Path, workspace: &Workspace) -> Result<Local> {
    let meta = root.symlink_metadata()?;
    Ok(Local {
        version: VERSION,
        actor: repo.actor.clone(),
        device: meta.dev(),
        inode: meta.ino(),
        workspace: workspace.clone(),
        pending: None,
        receipts: BTreeMap::new(),
    })
}

impl Repo {
    /// Materialize the selected files of `expected` into a new directory.
    pub fn workspace_create(
        &self,
        root: &Path,
        task: &str,
        expected: &Tip,
        paths: &[String],
    ) -> Result<Workspace> {
        let root = fresh_destination(root)?;
        let parent = root.parent().context("workspace root has no parent")?;
        let workspace = prepare(self, task, expected, paths)?;
        let stage = tempfile::tempdir_in(parent)?;
        for path in paths {
            if let Some(file) = entry(self, expected, path)? {
                let body = File {
                    data: self.get(BLOB, &file.data)?,
                    executable: file.executable,
                };
                work::restore(stage.path(), path, &body)?;
            }
        }
        for path in paths {
            ensure!(
                disk(stage.path(), path)? == entry(self, expected, path)?,
                "selected paths alias each other: {path}"
            );
        }
        publish_meta(stage.path(), &binding(self, stage.path(), &workspace)?)?;
        sync_tree(stage.path())?;
        ensure!(self.tip(task)? == *expected, "task tip changed");
        crate::kv::publish_dir(stage.path(), &root)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(workspace)
    }

    /// Bind an existing directory whose selected files exactly match `expected`.
    pub fn workspace_attach(
        &self,
        root: &Path,
        task: &str,
        expected: &Tip,
        paths: &[String],
    ) -> Result<Workspace> {
        let root = real(root)?;
        let _lock = lock(&root)?;
        check_outside(&root)?;
        check_descendants(&root)?;
        let workspace = prepare(self, task, expected, paths)?;
        for path in paths {
            ensure!(
                disk(&root, path)? == entry(self, expected, path)?,
                "selected path differs from task: {path}"
            );
        }
        let local = binding(self, &root, &workspace)?;
        ensure!(self.tip(task)? == *expected, "task tip changed");
        publish_meta(&root, &local)?;
        Ok(workspace)
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    #[test]
    fn foreign_device_is_rejected_above_an_absent_leaf() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("sub"))?;
        let device = root.path().symlink_metadata()?.dev();
        assert!(disk_on(root.path(), device, "sub/absent")?.is_none());
        assert!(disk_on(root.path(), !device, "sub/absent").is_err());
        Ok(())
    }
}
