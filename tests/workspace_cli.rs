use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Cli {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
}

struct Version {
    head: String,
    generation: i64,
}

impl Version {
    fn json(&self) -> Value {
        json!({"head": self.head, "generation": self.generation})
    }
}

impl Cli {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let cwd = fs::canonicalize(dir.path())?;
        Ok(Self { _dir: dir, cwd })
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.cwd.join(relative)
    }

    fn put(&self, relative: &str, body: &str) -> Result<()> {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().context("no parent")?)?;
        fs::write(path, body)?;
        Ok(())
    }

    fn text(&self, relative: &str) -> Result<String> {
        Ok(fs::read_to_string(self.path(relative))?)
    }

    fn run(&self, db: &str, args: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(&self.cwd)
            .arg("--db")
            .arg(db)
            .args(args)
            .output()?)
    }

    fn ok(&self, db: &str, args: &[&str]) -> Result<Vec<u8>> {
        let output = self.run(db, args)?;
        ensure!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    fn json(&self, db: &str, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_slice(&self.ok(db, args)?)?)
    }

    fn fail(&self, db: &str, args: &[&str]) -> Result<()> {
        let output = self.run(db, args)?;
        ensure!(!output.status.success(), "unexpected success: {args:?}");
        ensure!(output.stdout.is_empty(), "stdout on failure: {args:?}");
        Ok(())
    }

    fn tip(&self, db: &str, task: &str) -> Result<Version> {
        let value = self.json(db, &["tip", task])?;
        Ok(Version {
            head: value["head"].as_str().context("head")?.to_owned(),
            generation: value["generation"].as_i64().context("generation")?,
        })
    }

    fn record(
        &self,
        db: &str,
        task: &str,
        root: &str,
        request: &str,
        paths: &[&str],
    ) -> Result<Version> {
        let before = self.tip(db, task)?;
        let generation = before.generation.to_string();
        let mut args = vec![
            "record-fast",
            task,
            &before.head,
            &generation,
            root,
            request,
            request,
        ];
        args.extend_from_slice(paths);
        self.ok(db, &args)?;
        let after = self.tip(db, task)?;
        ensure!(after.head != before.head, "tip did not advance");
        ensure!(after.generation > before.generation, "generation");
        Ok(after)
    }

    fn bind(
        &self,
        db: &str,
        operation: &str,
        root: &str,
        task: &str,
        tip: &Version,
        paths: &[&str],
    ) -> Result<Value> {
        let generation = tip.generation.to_string();
        let mut args = vec!["workspace", operation, root, task, &tip.head, &generation];
        args.extend_from_slice(paths);
        self.json(db, &args)
    }

    fn status(&self, db: &str, root: &str) -> Result<Value> {
        self.json(db, &["workspace", "status", root])
    }

    fn plan(&self, db: &str, root: &str, tip: &Version, file: &str) -> Result<Value> {
        let generation = tip.generation.to_string();
        let bytes = self.ok(db, &["workspace", "plan", root, &tip.head, &generation])?;
        fs::write(self.path(file), &bytes)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn fail_plan(&self, db: &str, root: &str, tip: &Version) -> Result<()> {
        let generation = tip.generation.to_string();
        self.fail(db, &["workspace", "plan", root, &tip.head, &generation])
    }

    fn apply(&self, db: &str, root: &str, file: &str, request: &str) -> Result<Value> {
        self.json(db, &["workspace", "apply", root, file, request])
    }

    fn fail_apply(&self, db: &str, root: &str, file: &str, request: &str) -> Result<()> {
        self.fail(db, &["workspace", "apply", root, file, request])
    }
}

fn names(root: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for item in fs::read_dir(root)? {
        let name = item?.file_name().to_string_lossy().into_owned();
        if name != ".tabula" {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[test]
fn workspace_cli_round_trip() -> Result<()> {
    let cli = Cli::new()?;
    let db = "db.rocks";
    cli.ok(db, &["init"])?;
    cli.put("source/a", "a1\n")?;
    cli.put("source/b", "b1\n")?;
    let first = cli.record(db, "work", "source", "seed", &["a", "b"])?;

    let paths = ["a", "b", "new"];
    let stale = Version {
        head: first.head.clone(),
        generation: first.generation + 1000,
    };
    let generation = stale.generation.to_string();
    cli.fail(
        db,
        &[
            "workspace",
            "create",
            "stale",
            "work",
            &stale.head,
            &generation,
            "a",
        ],
    )?;
    assert!(!cli.path("stale").exists());

    let created = cli.bind(db, "create", "ws", "work", &first, &paths)?;
    assert_eq!(created["task"], "work");
    assert_eq!(created["base"], first.json());
    assert_eq!(created["paths"], json!(paths));
    assert_eq!(names(&cli.path("ws"))?, ["a", "b"]);

    cli.put("attached/a", "a1\n")?;
    cli.put("attached/b", "b1\n")?;
    cli.put("attached/extra", "mine\n")?;
    let attached = cli.bind(db, "attach", "attached", "work", &first, &paths)?;
    assert_eq!(attached["base"], first.json());
    assert_eq!(cli.text("attached/extra")?, "mine\n");

    let status = cli.status(db, "ws")?;
    assert_eq!(status["pending"], Value::Null);
    for path in paths {
        assert_eq!(status["files"][path], "unchanged");
    }
    cli.put("ws/.tabula/stage-unrelated", "keep\n")?;

    cli.put("source/a", "a2\n")?;
    fs::set_permissions(cli.path("source/a"), fs::Permissions::from_mode(0o755))?;
    let receipt = cli.ok(db, &["check", "work", "source", "a"])?;
    fs::write(cli.path("receipt.json"), receipt)?;
    let recorded = cli.json(
        db,
        &["record", "receipt.json", "source", "change", "change a"],
    )?;
    let second = cli.tip(db, "work")?;
    assert_eq!(recorded["head"], second.head.as_str());
    assert_ne!(second.head, first.head);

    let status = cli.status(db, "ws")?;
    assert_eq!(status["workspace"]["base"], first.json());
    assert_eq!(status["files"]["a"], "unchanged");
    cli.fail_plan(db, "ws", &first)?;

    let plan = cli.plan(db, "ws", &second, "plan.json")?;
    assert_eq!(plan["target"], second.json());
    assert_eq!(plan["workspace"]["base"], first.json());
    let changes = plan["changes"].as_object().context("changes")?;
    assert_eq!(changes.keys().collect::<Vec<_>>(), ["a"]);
    assert_eq!(plan["changes"]["a"]["after"]["executable"], true);
    assert_eq!(cli.text("ws/a")?, "a1\n");

    let mut wrong = plan.clone();
    wrong["changes"]["a"]["after"]["executable"] = json!(false);
    fs::write(cli.path("wrong.json"), serde_json::to_vec(&wrong)?)?;
    cli.fail_apply(db, "ws", "wrong.json", "wrong")?;
    assert_eq!(cli.text("ws/a")?, "a1\n");

    cli.put("ws/a", "local\n")?;
    cli.fail_plan(db, "ws", &second)?;
    cli.fail_apply(db, "ws", "plan.json", "overlap")?;
    assert_eq!(cli.text("ws/a")?, "local\n");
    assert_eq!(cli.status(db, "ws")?["workspace"]["base"], first.json());
    cli.put("ws/a", "a1\n")?;

    let updated = cli.apply(db, "ws", "plan.json", "update")?;
    assert_eq!(updated["base"], second.json());
    assert_eq!(cli.text("ws/a")?, "a2\n");
    assert_eq!(cli.text("ws/b")?, "b1\n");
    let mode = fs::metadata(cli.path("ws/a"))?.permissions().mode();
    assert_ne!(mode & 0o111, 0);
    assert_eq!(cli.apply(db, "ws", "plan.json", "update")?, updated);
    let recovered = cli.json(db, &["workspace", "recover", "ws", "update"])?;
    assert_eq!(recovered, updated);
    cli.fail(db, &["workspace", "recover", "ws", "unknown"])?;
    assert_eq!(cli.text("ws/.tabula/stage-unrelated")?, "keep\n");
    assert_eq!(cli.tip(db, "work")?.json(), second.json());

    cli.put("ws/a", "edited\n")?;
    fs::remove_file(cli.path("ws/b"))?;
    let status = cli.status(db, "ws")?;
    assert_eq!(status["pending"], Value::Null);
    assert_eq!(status["files"]["a"], "modified");
    assert_eq!(status["files"]["b"], "deleted");

    let missing = cli.run(db, &["workspace", "status", "missing"])?;
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    Ok(())
}

#[test]
fn workspace_cli_case_and_collision() -> Result<()> {
    let cli = Cli::new()?;
    let db = "db.rocks";
    cli.ok(db, &["init"])?;
    cli.put("source/a", "a1\n")?;
    let first = cli.record(db, "work", "source", "seed", &["a"])?;
    cli.bind(db, "create", "ws", "work", &first, &["a", "add"])?;

    cli.put("source/a", "a2\n")?;
    cli.put("source/add", "theirs\n")?;
    let second = cli.record(db, "work", "source", "next", &["a", "add"])?;
    cli.plan(db, "ws", &second, "plan.json")?;

    fs::rename(cli.path("ws/a"), cli.path("ws/A"))?;
    let status = cli.status(db, "ws")?;
    assert_eq!(status["files"]["a"], "deleted");
    assert_eq!(status["files"]["A"], "unsupported");
    cli.fail_plan(db, "ws", &second)?;
    cli.fail_apply(db, "ws", "plan.json", "renamed")?;
    assert_eq!(names(&cli.path("ws"))?, ["A"]);
    assert_eq!(cli.text("ws/A")?, "a1\n");
    fs::rename(cli.path("ws/A"), cli.path("ws/a"))?;

    cli.put("ws/add", "mine\n")?;
    cli.fail_plan(db, "ws", &second)?;
    cli.fail_apply(db, "ws", "plan.json", "collision")?;
    assert_eq!(cli.text("ws/a")?, "a1\n");
    assert_eq!(cli.text("ws/add")?, "mine\n");
    fs::remove_file(cli.path("ws/add"))?;

    cli.put("source/a", "a3\n")?;
    let third = cli.record(db, "work", "source", "later", &["a"])?;
    cli.fail_apply(db, "ws", "plan.json", "stale")?;
    assert_eq!(cli.text("ws/a")?, "a1\n");
    assert!(!cli.path("ws/add").exists());
    assert_eq!(cli.status(db, "ws")?["workspace"]["base"], first.json());

    cli.plan(db, "ws", &third, "fresh.json")?;
    let updated = cli.apply(db, "ws", "fresh.json", "fresh")?;
    assert_eq!(updated["base"], third.json());
    assert_eq!(cli.text("ws/a")?, "a3\n");
    assert_eq!(cli.text("ws/add")?, "theirs\n");
    Ok(())
}

#[test]
fn workspace_cli_sparse_update() -> Result<()> {
    let cli = Cli::new()?;
    let (hub, dev) = ("hub.rocks", "dev.rocks");
    cli.ok(hub, &["init"])?;
    cli.put("source/a", "a1\n")?;
    cli.put("source/b", "b1\n")?;
    cli.put("source/d", "d1\n")?;
    let seed = cli.record(hub, "work", "source", "seed", &["a", "b", "d"])?;

    cli.ok(dev, &["init", "--terminal"])?;
    cli.ok(dev, &["fetch-paths", hub, &seed.head, "a", "b"])?;
    cli.ok(dev, &["branch", "revise", &seed.head])?;
    let first = cli.tip(dev, "revise")?;
    assert_eq!(first.head, seed.head);
    let created = cli.bind(dev, "create", "ws", "revise", &first, &["a", "b"])?;
    assert_eq!(created["base"], first.json());
    assert!(!cli.path("ws/d").exists());

    cli.put("ws/a", "local a\n")?;
    cli.put("ws/c", "untracked c\n")?;
    cli.put("other/b", "b2\n")?;
    let second = cli.record(dev, "revise", "other", "other", &["b"])?;

    let status = cli.status(dev, "ws")?;
    assert_eq!(status["workspace"]["base"], first.json());
    assert_eq!(status["files"]["a"], "modified");
    assert_eq!(status["files"]["b"], "unchanged");

    let plan = cli.plan(dev, "ws", &second, "plan.json")?;
    let changes = plan["changes"].as_object().context("changes")?;
    assert_eq!(changes.keys().collect::<Vec<_>>(), ["b"]);
    let updated = cli.apply(dev, "ws", "plan.json", "update")?;
    assert_eq!(updated["base"], second.json());
    assert_eq!(updated["paths"], json!(["a", "b"]));
    assert_eq!(cli.text("ws/a")?, "local a\n");
    assert_eq!(cli.text("ws/b")?, "b2\n");
    assert_eq!(cli.text("ws/c")?, "untracked c\n");
    assert!(!cli.path("ws/d").exists());
    assert_eq!(cli.tip(dev, "revise")?.json(), second.json());
    assert_eq!(cli.tip(hub, "work")?.json(), seed.json());
    Ok(())
}

#[test]
fn workspace_cli_relative_root_and_marker() -> Result<()> {
    let mut cli = Cli::new()?;
    let db = cli.path("db.rocks");
    let db = db.to_str().context("db path")?;
    cli.ok(db, &["init"])?;
    cli.put("source/tabula", "Tabula Rasa notes\n")?;
    let first = cli.record(db, "work", "source", "seed", &["tabula"])?;
    cli.bind(db, "create", "ws", "work", &first, &["tabula"])?;
    assert_eq!(cli.text("ws/tabula")?, "Tabula Rasa notes\n");

    cli.put("source/tabula", "Tabula Rasa 3; pending-index; sync-wal\n")?;
    let second = cli.record(db, "work", "source", "next", &["tabula"])?;

    cli.cwd = cli.path("ws");
    let root = cli.cwd.clone();
    let root = root.to_str().context("root path")?;
    let status = cli.status(db, ".")?;
    assert_eq!(status, cli.status(db, root)?);
    assert_eq!(status["workspace"]["base"], first.json());
    assert_eq!(status["files"]["tabula"], "unchanged");

    cli.plan(db, ".", &second, "../plan.json")?;
    let updated = cli.apply(db, ".", "../plan.json", "update")?;
    assert_eq!(updated["base"], second.json());
    let recovered = cli.json(db, &["workspace", "recover", ".", "update"])?;
    assert_eq!(recovered, updated);
    assert_eq!(
        cli.text("tabula")?,
        "Tabula Rasa 3; pending-index; sync-wal\n"
    );

    let status = cli.status(db, ".")?;
    assert_eq!(status, cli.status(db, root)?);
    assert_eq!(status["workspace"]["base"], second.json());
    assert_eq!(status["files"]["tabula"], "unchanged");
    Ok(())
}
