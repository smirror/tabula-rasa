use super::*;
use crate::Change;
use std::{env, os::unix::fs::PermissionsExt, process::Command};

const DIR: &str = "TABULA_P25_DIR";
const MODE: &str = "TABULA_P25_RECOVER";
const STOP: &str = "TABULA_P25_STOP";
const REQUEST: &str = "update";
// The local task of the sparse replica.
const TASK: &str = "sparse";
const UNRELATED: &str = ".tabula/stage-unrelated";
// The first four entries are in plan order.
const FILES: [&str; 6] = ["a", "b", "dir/c", "e", "keep", "untracked"];

type Snapshot = Vec<Option<(Vec<u8>, bool, u64)>>;

struct Fixture {
    dir: PathBuf,
    root: PathBuf,
    repo: Repo,
    plan: Plan,
    // Declared after `repo` so the repository closes before its directory is removed.
    _temp: tempfile::TempDir,
}

fn put(path: &str, data: &str, executable: bool) -> Change<Vec<u8>> {
    let data = data.as_bytes().to_vec();
    Change::Put(path.into(), File { data, executable })
}

fn record(repo: &Repo, task: &str, request: &str, edits: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    let files: BTreeMap<String, File<Vec<u8>>> = edits
        .iter()
        .filter_map(|edit| match edit {
            Change::Put(path, file) => Some((path.clone(), file.clone())),
            _ => None,
        })
        .collect();
    repo.record_fast(task, &repo.tip(task)?, edits, request, request, |path| {
        files.get(path).cloned().context("unexpected read")
    })
}

fn fixture() -> Result<Fixture> {
    // Locals drop in reverse order, so `repo` closes before `temp` on early errors.
    let temp = tempfile::TempDir::new()?;
    let dir = fs::canonicalize(temp.path())?;
    let root = dir.join("root");
    let source = Repo::init(dir.join("source"))?;
    let full = record(
        &source,
        "work",
        "base",
        vec![
            put("a", "a0", false),
            put("b", "b0", false),
            put("d", "never fetched", false),
            put("dir/c", "c0", false),
            put("keep", "k0", false),
        ],
    )?;
    let repo = Repo::init(dir.join("db"))?;
    let fetched = ["a", "b", "dir/c", "keep"].map(String::from);
    repo.fetch_paths(&source, &full.head, &fetched)?;
    repo.branch(TASK, &full.head)?;
    let base = repo.tip(TASK)?;
    // `keep` is fetched but deliberately not selected.
    let paths: Vec<String> = FILES[..4].iter().map(|path| (*path).into()).collect();
    repo.workspace_create(&root, TASK, &base, &paths)?;
    fs::write(root.join(UNRELATED), "unrelated")?;
    fs::write(root.join("keep"), "local")?;
    fs::set_permissions(root.join("keep"), fs::Permissions::from_mode(0o755))?;
    fs::write(root.join("untracked"), "untracked")?;
    let target = record(
        &repo,
        TASK,
        "next",
        vec![
            put("a", "a1", false),
            put("b", "b0", true),
            Change::Delete("dir/c".into()),
            put("e", "e1", false),
        ],
    )?;
    let plan = repo.workspace_plan(&root, &target)?;
    assert!(plan.changes.keys().eq(FILES[..4].iter()));
    Ok(Fixture {
        dir,
        root,
        repo,
        plan,
        _temp: temp,
    })
}

fn snapshot(root: &Path) -> Result<Snapshot> {
    FILES
        .iter()
        .map(|name| {
            let path = root.join(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) => Ok(Some((
                    fs::read(&path)?,
                    meta.mode() & 0o111 != 0,
                    meta.ino(),
                ))),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
        .collect()
}

fn assert_applied(files: &Snapshot, applied: usize) {
    let file = |data: &str, executable| Some((data.as_bytes().to_vec(), executable));
    let before = [
        file("a0", false),
        file("b0", false),
        file("c0", false),
        None,
    ];
    let after = [file("a1", false), file("b0", true), None, file("e1", false)];
    let mut expected: Vec<_> = (0..4)
        .map(|i| {
            if i < applied {
                after[i].clone()
            } else {
                before[i].clone()
            }
        })
        .collect();
    expected.extend([file("local", true), file("untracked", false)]);
    let actual: Vec<_> = files
        .iter()
        .map(|entry| {
            entry
                .as_ref()
                .map(|(data, executable, _)| (data.clone(), *executable))
        })
        .collect();
    assert_eq!(actual, expected);
}

fn child(dir: &Path) -> Result<()> {
    let repo = Repo::open(dir.join("db"))?;
    let root = dir.join("root");
    if env::var_os(MODE).is_some() {
        repo.workspace_recover(&root, REQUEST)?;
    } else {
        let task = repo.workspace_status(&root)?.workspace.task;
        let plan = repo.workspace_plan(&root, &repo.tip(&task)?)?;
        repo.workspace_apply(&root, &plan, REQUEST)?;
    }
    panic!("stop did not fire");
}

fn interrupt(fixture: &Fixture, test: &str, stage: &str, recover: bool) -> Result<()> {
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("--exact")
        .arg(format!("workspace::recovery::{test}"))
        .env(DIR, &fixture.dir)
        .env(STOP, stage);
    if recover {
        command.env(MODE, "1");
    }
    assert_eq!(command.status()?.code(), Some(82), "{stage}");
    Ok(())
}

fn assert_unrelated(root: &Path) -> Result<()> {
    assert_eq!(fs::read_to_string(root.join(UNRELATED))?, "unrelated");
    Ok(())
}

fn assert_unfetched(fixture: &Fixture) {
    assert!(!fixture.root.join("d").exists());
    for tip in [&fixture.plan.workspace.base, &fixture.plan.target] {
        assert!(fixture.repo.read(&tip.head, "d").is_err());
    }
}

fn assert_state(fixture: &Fixture, stage: &str, applied: usize) -> Result<()> {
    assert_unfetched(fixture);
    let status = fixture.repo.workspace_status(&fixture.root)?;
    let pending = !matches!(stage, "before-intent" | "after-finish");
    assert_eq!(status.pending.as_deref(), pending.then_some(REQUEST));
    let base = if stage == "after-finish" {
        &fixture.plan.target
    } else {
        &fixture.plan.workspace.base
    };
    assert_eq!(&status.workspace.base, base, "{stage}");
    let evidence = fixture.repo.workspace_evidence(&fixture.root)?;
    assert_eq!(evidence.workspace, status.workspace);
    assert_eq!(
        evidence.pending.as_ref(),
        pending.then_some(&fixture.plan.target)
    );
    assert_eq!(
        evidence.receipts.contains_key(REQUEST),
        stage == "after-finish"
    );
    assert_applied(&snapshot(&fixture.root)?, applied);
    assert_unrelated(&fixture.root)?;
    Ok(())
}

fn assert_complete(fixture: &Fixture, result: &Workspace) -> Result<()> {
    let Fixture {
        repo, root, plan, ..
    } = fixture;
    assert_eq!(result.base, plan.target);
    let status = repo.workspace_status(root)?;
    assert_eq!(status.workspace, *result);
    assert_eq!(status.pending, None);
    let evidence = repo.workspace_evidence(root)?;
    assert_eq!(evidence.pending, None);
    assert_eq!(
        evidence.receipts[REQUEST],
        [plan.workspace.base.clone(), plan.target.clone()]
    );
    let files = snapshot(root)?;
    assert_applied(&files, 4);
    assert_eq!(repo.workspace_recover(root, REQUEST)?, *result);
    assert_eq!(repo.workspace_apply(root, plan, REQUEST)?, *result);
    assert!(repo.workspace_apply(root, plan, "stale").is_err());
    assert_eq!(snapshot(root)?, files);
    assert_unrelated(root)?;
    assert_unfetched(fixture);
    Ok(())
}

#[test]
fn workspace_update_survives_exit() -> Result<()> {
    if let Some(dir) = env::var_os(DIR) {
        return child(Path::new(&dir));
    }
    let test = "workspace_update_survives_exit";
    for (stage, applied) in [
        ("before-intent", 0),
        ("after-intent", 0),
        ("after-file", 1),
        ("after-progress", 1),
        ("before-finish", 4),
        ("after-finish", 4),
    ] {
        let f = fixture()?;
        interrupt(&f, test, stage, false)?;
        assert_state(&f, stage, applied)?;
        let stopped = snapshot(&f.root)?;
        let result = if stage == "before-intent" {
            assert!(f.repo.workspace_recover(&f.root, REQUEST).is_err());
            f.repo.workspace_apply(&f.root, &f.plan, REQUEST)?
        } else {
            if stage != "after-finish" {
                assert!(f.repo.workspace_apply(&f.root, &f.plan, "other").is_err());
                assert!(f.repo.workspace_recover(&f.root, "missing").is_err());
                assert_eq!(snapshot(&f.root)?, stopped);
            }
            record(&f.repo, TASK, "later", vec![put("a", "a2", false)])?;
            f.repo.workspace_recover(&f.root, REQUEST)?
        };
        let finished = snapshot(&f.root)?;
        assert_eq!(finished[..applied], stopped[..applied], "{stage}");
        assert_eq!(finished[4..], stopped[4..], "{stage}");
        assert_complete(&f, &result)?;
    }

    let f = fixture()?;
    interrupt(&f, test, "after-file", false)?;
    let first = snapshot(&f.root)?;
    record(&f.repo, TASK, "later", vec![put("a", "a2", false)])?;
    for (stage, applied) in [
        ("after-progress", 1),
        ("after-file", 2),
        ("before-finish", 4),
        ("after-finish", 4),
    ] {
        interrupt(&f, test, stage, true)?;
        assert_state(&f, stage, applied)?;
        assert_eq!(snapshot(&f.root)?[0], first[0]);
    }
    let result = f.repo.workspace_recover(&f.root, REQUEST)?;
    assert_complete(&f, &result)
}

#[test]
fn workspace_lock_ends_even_if_a_spawn_still_references_the_descriptor() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let held = lock(&root)?;
    // Simulate a concurrent spawn retaining the same open file description
    // between fork and exec, even though the descriptor is close-on-exec.
    let inherited = held.0.try_clone()?;
    assert!(lock(&root).is_err());
    drop(held);
    let next = lock(&root)?;
    drop(inherited);
    assert!(lock(&root).is_err());
    drop(next);
    lock(&root)?;
    Ok(())
}

#[test]
fn workspace_recovery_preserves_intervening_edits() -> Result<()> {
    if let Some(dir) = env::var_os(DIR) {
        return child(Path::new(&dir));
    }
    let test = "workspace_recovery_preserves_intervening_edits";
    for (stage, path) in [
        ("after-intent", "e"),
        ("after-file", "a"),
        ("after-progress", "a"),
        ("after-progress", "b"),
        ("after-progress", "dir/c"),
        ("after-progress", "e"),
        ("before-finish", "b"),
    ] {
        let f = fixture()?;
        interrupt(&f, test, stage, false)?;
        fs::write(f.root.join(path), "mine")?;
        let edited = snapshot(&f.root)?;
        let err = f.repo.workspace_recover(&f.root, REQUEST).unwrap_err();
        assert_eq!(
            crate::classify_error(&err),
            crate::ErrorCode::Conflict,
            "{stage} {path}: {err:#}"
        );
        assert_eq!(snapshot(&f.root)?, edited, "{stage} {path}");
        let status = f.repo.workspace_status(&f.root)?;
        assert_eq!(status.pending.as_deref(), Some(REQUEST));
        assert_eq!(status.workspace.base, f.plan.workspace.base);
    }

    // A mode-only edit to a completed path must also be preserved.
    let f = fixture()?;
    interrupt(&f, test, "after-progress", false)?;
    fs::set_permissions(f.root.join("a"), fs::Permissions::from_mode(0o755))?;
    let edited = snapshot(&f.root)?;
    let err = f.repo.workspace_recover(&f.root, REQUEST).unwrap_err();
    assert_eq!(
        crate::classify_error(&err),
        crate::ErrorCode::Conflict,
        "{err:#}"
    );
    assert_eq!(snapshot(&f.root)?, edited);
    Ok(())
}
