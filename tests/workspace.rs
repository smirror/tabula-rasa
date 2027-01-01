use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tabula_rasa::workspace::State;
use tabula_rasa::{Change, File, Repo, Tip};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    dir: PathBuf,
    repo: Repo,
}

fn fixture() -> Result<Fixture> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().canonicalize()?;
    let repo = Repo::init(dir.join("repo.db"))?;
    Ok(Fixture {
        _temp: temp,
        dir,
        repo,
    })
}

/// A fresh store whose `work` task holds `files`.
fn seeded(files: &[(&str, &str)]) -> Result<(Fixture, Tip)> {
    let f = fixture()?;
    let edits = files.iter().map(|(path, data)| put(path, data)).collect();
    let tip = commit(&f.repo, "work", "seed", edits)?;
    Ok((f, tip))
}

/// A seeded store plus a new workspace at `root` bound to `work`.
fn bound(files: &[(&str, &str)], selected: &[&str]) -> Result<(Fixture, Tip, PathBuf)> {
    let (f, base) = seeded(files)?;
    let root = f.dir.join("root");
    f.repo
        .workspace_create(&root, "work", &base, &paths(selected))?;
    Ok((f, base, root))
}

/// A partial store holding only `fetched` on its own `sparse` task.
fn replica(source: &Repo, head: &Tip, fetched: &[&str]) -> Result<(Fixture, Tip)> {
    let f = fixture()?;
    f.repo.fetch_paths(source, &head.head, &paths(fetched))?;
    f.repo.branch("sparse", &head.head)?;
    let base = f.repo.tip("sparse")?;
    Ok((f, base))
}

fn file(data: &str, executable: bool) -> File<Vec<u8>> {
    File {
        data: data.as_bytes().to_vec(),
        executable,
    }
}

fn put(path: &str, data: &str) -> Change<Vec<u8>> {
    Change::Put(path.into(), file(data, false))
}

fn commit(repo: &Repo, task: &str, request: &str, edits: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    let tip = repo.tip(task)?;
    let mut files = BTreeMap::new();
    for edit in &edits {
        match edit {
            Change::Put(path, file) => {
                files.insert(path.clone(), file.clone());
            }
            Change::Rename(from, to) => {
                files.insert(to.clone(), repo.read(&tip.head, from)?);
            }
            Change::Delete(_) => {}
        }
    }
    repo.record_fast(task, &tip, edits, request, request, |path| {
        files.get(path).cloned().context("unexpected read")
    })
}

fn paths(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn text(path: &Path) -> Result<String> {
    Ok(fs::read_to_string(path)?)
}

fn chmod(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn snapshot(root: &Path) -> Result<BTreeMap<PathBuf, (Vec<u8>, u32)>> {
    let mut result = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for item in fs::read_dir(dir)? {
            let path = item?.path();
            let meta = fs::symlink_metadata(&path)?;
            let body = if meta.is_dir() {
                pending.push(path.clone());
                Vec::new()
            } else if meta.is_symlink() {
                fs::read_link(&path)?.into_os_string().into_encoded_bytes()
            } else {
                fs::read(&path)?
            };
            result.insert(path, (body, meta.permissions().mode()));
        }
    }
    Ok(result)
}

#[test]
fn workspace_sparse_preserves_local_changes() -> Result<()> {
    let (source, head) = seeded(&[("a", "a1"), ("b", "b1"), ("d", "d1")])?;
    let (replica, base) = replica(&source.repo, &head, &["a", "b"])?;
    let root = replica.dir.join("root");
    let selected = paths(&["a", "b"]);
    let created = replica
        .repo
        .workspace_create(&root, "sparse", &base, &selected)?;
    assert_eq!(created.base, base);
    assert_eq!(created.paths, selected);
    assert!(!root.join("d").exists());

    fs::write(root.join("a"), "local a")?;
    fs::write(root.join("c"), "untracked c")?;
    let target = commit(&replica.repo, "sparse", "next", vec![put("b", "b2")])?;
    let status = replica.repo.workspace_status(&root)?;
    assert_eq!(status.workspace.base, base);

    let plan = replica.repo.workspace_plan(&root, &target)?;
    assert_eq!(plan.changes.keys().cloned().collect::<Vec<_>>(), ["b"]);
    let updated = replica.repo.workspace_apply(&root, &plan, "update")?;
    assert_eq!(updated.base, target);
    assert_eq!(updated.paths, selected);
    assert_eq!(text(&root.join("a"))?, "local a");
    assert_eq!(text(&root.join("b"))?, "b2");
    assert_eq!(text(&root.join("c"))?, "untracked c");
    assert!(!root.join("d").exists());
    assert_eq!(replica.repo.tip("sparse")?, target);
    Ok(())
}

#[test]
fn workspace_preflight_is_non_destructive() -> Result<()> {
    let (f, _, root) = bound(&[("a", "a1"), ("b", "b1")], &["a", "b", "c"])?;
    let edits = vec![put("a", "a2"), put("b", "b2"), put("c", "c2")];
    let target = commit(&f.repo, "work", "next", edits)?;

    let before = snapshot(&root)?;
    let plan = f.repo.workspace_plan(&root, &target)?;
    assert_eq!(snapshot(&root)?, before);
    assert_eq!(f.repo.tip("work")?, target);

    // `a` sorts first and must remain untouched when a later path collides.
    fs::write(root.join("b"), "dirty")?;
    let dirty = snapshot(&root)?;
    assert!(f.repo.workspace_plan(&root, &target).is_err());
    assert!(f.repo.workspace_apply(&root, &plan, "update").is_err());
    assert_eq!(snapshot(&root)?, dirty);
    assert_eq!(f.repo.workspace_status(&root)?.pending, None);

    fs::write(root.join("b"), "b1")?;
    fs::write(root.join("c"), "untracked collision")?;
    let collision = snapshot(&root)?;
    assert!(f.repo.workspace_plan(&root, &target).is_err());
    assert!(f.repo.workspace_apply(&root, &plan, "update").is_err());
    assert_eq!(snapshot(&root)?, collision);

    fs::remove_file(root.join("c"))?;
    f.repo.workspace_apply(&root, &plan, "update")?;
    assert_eq!(text(&root.join("a"))?, "a2");
    assert_eq!(text(&root.join("b"))?, "b2");
    assert_eq!(text(&root.join("c"))?, "c2");
    Ok(())
}

#[test]
fn workspace_binding_and_lock() -> Result<()> {
    let (f, base) = seeded(&[("a", "a1")])?;
    let selected = paths(&["a"]);
    let root = f.dir.join("root");
    fs::create_dir(&root)?;
    fs::write(root.join("a"), "dirty")?;
    fs::write(root.join("extra"), "keep")?;
    let before = snapshot(&root)?;
    assert!(
        f.repo
            .workspace_create(&root, "work", &base, &selected)
            .is_err()
    );
    assert!(
        f.repo
            .workspace_attach(&root, "work", &base, &selected)
            .is_err()
    );
    assert_eq!(snapshot(&root)?, before);

    fs::write(root.join("a"), "a1")?;
    let mut wrong = base.clone();
    wrong.generation += 1;
    assert!(
        f.repo
            .workspace_attach(&root, "work", &wrong, &selected)
            .is_err()
    );
    let attached = f.repo.workspace_attach(&root, "work", &base, &selected)?;
    assert_eq!(text(&root.join("extra"))?, "keep");

    let reopened = Repo::open(f.dir.join("repo.db"))?;
    assert_eq!(reopened.workspace_status(&root)?.workspace, attached);
    let other = fixture()?;
    assert!(other.repo.workspace_status(&root).is_err());

    assert!(
        f.repo
            .workspace_create(&root.join("nested"), "work", &base, &selected)
            .is_err()
    );
    assert!(!root.join("nested").exists());

    let second_root = f.dir.join("second");
    let second = f
        .repo
        .workspace_create(&second_root, "work", &base, &selected)?;
    assert_ne!(second.id, attached.id);

    let held = fs::File::open(&root)?;
    held.try_lock()?;
    assert!(f.repo.workspace_status(&root).is_err());
    assert_eq!(f.repo.workspace_status(&second_root)?.workspace, second);
    drop(held);
    f.repo.workspace_status(&root)?;

    let copy = f.dir.join("copy");
    fs::create_dir_all(copy.join(".tabula"))?;
    fs::copy(root.join("a"), copy.join("a"))?;
    for item in fs::read_dir(root.join(".tabula"))? {
        let item = item?;
        fs::copy(item.path(), copy.join(".tabula").join(item.file_name()))?;
    }
    assert!(f.repo.workspace_status(&copy).is_err());

    for item in fs::read_dir(root.join(".tabula"))? {
        fs::write(item?.path(), "{corrupt")?;
    }
    assert!(f.repo.workspace_status(&root).is_err());
    assert_eq!(text(&root.join("a"))?, "a1");
    Ok(())
}

#[test]
fn workspace_rejects_invalid_selection_and_stale_base() -> Result<()> {
    let (f, base) = seeded(&[("a", "a1")])?;
    let root = f.dir.join("root");
    for invalid in [
        &[][..],
        &["b", "a"],
        &["a", "a"],
        &["a", "a/b"],
        &[".tabula/x"],
        &["../a"],
    ] {
        assert!(
            f.repo
                .workspace_create(&root, "work", &base, &paths(invalid))
                .is_err()
        );
        assert!(!root.exists());
    }
    commit(&f.repo, "work", "next", vec![put("a", "a2")])?;
    assert!(
        f.repo
            .workspace_create(&root, "work", &base, &paths(&["a"]))
            .is_err()
    );
    assert!(!root.exists());
    Ok(())
}

#[test]
fn workspace_status_distinguishes_scope() -> Result<()> {
    let files = [("a", "a1"), ("b", "b1"), ("c", "c1"), ("d", "d1")];
    let (f, _, root) = bound(&files, &["a", "b", "c", "new"])?;
    let clean = f.repo.workspace_status(&root)?;
    for path in ["a", "b", "c"] {
        assert_eq!(clean.files.get(path), Some(&State::Unchanged));
    }
    assert!(!clean.files.contains_key("d"));

    chmod(&root.join("a"), 0o755)?;
    fs::write(root.join("b"), "changed")?;
    fs::remove_file(root.join("c"))?;
    fs::write(root.join("new"), "new")?;
    fs::write(root.join("d"), "d1")?;
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("sub/extra"), "extra")?;
    symlink(root.join("b"), root.join("link"))?;
    let status = f.repo.workspace_status(&root)?;
    for (path, state) in [
        ("a", State::Modified),
        ("b", State::Modified),
        ("c", State::Deleted),
        ("new", State::Added),
        ("d", State::OutsideScope),
        ("sub/extra", State::Untracked),
        ("link", State::Unsupported),
    ] {
        assert_eq!(status.files.get(path), Some(&state), "{path}");
    }

    fs::remove_file(root.join("b"))?;
    symlink(root.join("d"), root.join("b"))?;
    let status = f.repo.workspace_status(&root)?;
    assert_eq!(status.files.get("b"), Some(&State::Unsupported));
    Ok(())
}

#[test]
fn workspace_replay_and_stale_plans() -> Result<()> {
    let (f, base, root) = bound(&[("a", "a1")], &["a"])?;
    let second = f.dir.join("second");
    f.repo
        .workspace_create(&second, "work", &base, &paths(&["a"]))?;
    let target = commit(&f.repo, "work", "next", vec![put("a", "a2")])?;
    assert!(f.repo.workspace_plan(&root, &base).is_err());
    let plan = f.repo.workspace_plan(&root, &target)?;

    assert!(f.repo.workspace_apply(&second, &plan, "wrong").is_err());
    let mut tampered = plan.clone();
    tampered
        .changes
        .get_mut("a")
        .context("missing delta")?
        .after = None;
    assert!(f.repo.workspace_apply(&root, &tampered, "tamper").is_err());
    assert_eq!(text(&root.join("a"))?, "a1");
    assert_eq!(text(&second.join("a"))?, "a1");

    let result = f.repo.workspace_apply(&root, &plan, "update")?;
    assert_eq!(text(&second.join("a"))?, "a1");
    fs::write(root.join("a"), "local")?;
    assert_eq!(f.repo.workspace_apply(&root, &plan, "update")?, result);
    assert_eq!(f.repo.workspace_recover(&root, "update")?, result);
    assert!(f.repo.workspace_recover(&root, "unknown").is_err());
    assert_eq!(text(&root.join("a"))?, "local");

    let later = commit(&f.repo, "work", "later", vec![put("a", "a3")])?;
    assert_eq!(f.repo.workspace_apply(&root, &plan, "update")?, result);
    assert!(f.repo.workspace_apply(&second, &plan, "stale").is_err());
    assert_eq!(text(&second.join("a"))?, "a1");

    fs::write(root.join("a"), "a2")?;
    let next = f.repo.workspace_plan(&root, &later)?;
    assert!(f.repo.workspace_apply(&root, &next, "update").is_err());
    assert_eq!(text(&root.join("a"))?, "a2");
    assert_eq!(f.repo.workspace_status(&root)?.workspace.base, target);
    Ok(())
}

#[test]
fn workspace_add_remove_and_rename() -> Result<()> {
    let selected = ["a", "b", "dir/new", "moved"];
    let (f, _, root) = bound(&[("a", "a1"), ("b", "b1")], &selected)?;
    let edits = vec![
        Change::Rename("a".into(), "moved".into()),
        Change::Delete("b".into()),
        put("dir/new", "new"),
    ];
    let target = commit(&f.repo, "work", "next", edits)?;
    let plan = f.repo.workspace_plan(&root, &target)?;
    assert_eq!(plan.changes.keys().cloned().collect::<Vec<_>>(), selected);
    f.repo.workspace_apply(&root, &plan, "update")?;
    assert!(!root.join("a").exists());
    assert!(!root.join("b").exists());
    assert_eq!(text(&root.join("moved"))?, "a1");
    assert_eq!(text(&root.join("dir/new"))?, "new");
    Ok(())
}

#[test]
fn workspace_updates_executable_bit() -> Result<()> {
    let (f, _, root) = bound(&[("a", "a1")], &["a"])?;
    for (request, executable) in [("set", true), ("clear", false)] {
        let edits = vec![Change::Put("a".into(), file("a1", executable))];
        let target = commit(&f.repo, "work", request, edits)?;
        let plan = f.repo.workspace_plan(&root, &target)?;
        f.repo.workspace_apply(&root, &plan, request)?;
        let mode = fs::metadata(root.join("a"))?.permissions().mode();
        assert_eq!(mode & 0o111 != 0, executable);
        assert_eq!(text(&root.join("a"))?, "a1");
    }
    Ok(())
}

#[test]
fn workspace_refuses_file_directory_conflicts_and_symlinks() -> Result<()> {
    let (f, _, root) = bound(&[("keep", "keep")], &["dir/file", "keep"])?;
    let target = commit(&f.repo, "work", "next", vec![put("dir/file", "new")])?;
    let plan = f.repo.workspace_plan(&root, &target)?;

    fs::write(root.join("dir"), "local file")?;
    assert!(f.repo.workspace_apply(&root, &plan, "update").is_err());
    assert_eq!(text(&root.join("dir"))?, "local file");
    fs::remove_file(root.join("dir"))?;

    fs::create_dir_all(root.join("dir/file"))?;
    fs::write(root.join("dir/file/local"), "local")?;
    assert!(f.repo.workspace_apply(&root, &plan, "update").is_err());
    assert_eq!(text(&root.join("dir/file/local"))?, "local");
    fs::remove_dir_all(root.join("dir"))?;

    let outside = f.dir.join("outside");
    fs::create_dir(&outside)?;
    symlink(&outside, root.join("dir"))?;
    assert!(f.repo.workspace_apply(&root, &plan, "update").is_err());
    assert!(!outside.join("file").exists());
    fs::remove_file(root.join("dir"))?;

    f.repo.workspace_apply(&root, &plan, "update")?;
    assert_eq!(text(&root.join("dir/file"))?, "new");
    Ok(())
}

#[test]
fn workspace_missing_data_fails_without_creating_root() -> Result<()> {
    let (source, head) = seeded(&[("a", "a1"), ("b", "b1")])?;
    let (replica, base) = replica(&source.repo, &head, &["a"])?;
    let root = replica.dir.join("root");
    assert!(
        replica
            .repo
            .workspace_create(&root, "sparse", &base, &paths(&["a", "b"]))
            .is_err()
    );
    assert!(!root.exists());
    Ok(())
}
