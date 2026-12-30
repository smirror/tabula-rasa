//! Each CLI step opens its own process and DB connection.
mod p9_support;

use anyhow::Result;
use p9_support::{Expected, Model};
use rocksdb::{DB, IteratorMode, Options};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
};
use tabula_rasa::{File, Repo};

fn cli(root: &Path) -> impl Fn(&str, &[&str], bool) -> Value {
    let root = root.canonicalize().unwrap();
    move |db, args, ok| {
        let out = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
            .current_dir(&root)
            .env("TMPDIR", &root)
            .args(["--db", db])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{db} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if out.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&out.stdout).unwrap()
        }
    }
}

#[test]
fn scoped_work_to_restored_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let run = cli(root);
    let hub = |args: &[&str]| run("hub", args, true);
    let dev = |args: &[&str]| run("dev", args, true);
    let save = |name: &str, v: Value| fs::write(root.join(name), serde_json::to_vec(&v).unwrap());
    let initial = hub(&["init"]);
    dev(&["init"]);
    fs::create_dir_all(root.join("start/docs"))?;
    for (p, data) in [
        ("docs/a.md", "![pic](pic)"),
        ("docs/b.md", "old"),
        ("docs/pic", "binary"),
        ("other", "unrelated"),
    ] {
        fs::write(root.join("start").join(p), data)?;
    }
    save(
        "plan",
        hub(&[
            "check",
            "work",
            "start",
            "docs/a.md",
            "docs/b.md",
            "docs/pic",
            "other",
        ]),
    )?;
    let base = hub(&["record", "plan", "start", "seed", "initial"]);
    let id = base["head"].as_str().unwrap();
    let set = dev(&["discover", "hub", id, "docs", "docs/a.md", "docs/b.md"]);
    assert_eq!(set["paths"].as_array().unwrap().len(), 3);
    dev(&["branch", "task", id]);
    dev(&[
        "view",
        "task",
        "local",
        "docs/a.md",
        "docs/b.md",
        "docs/pic",
    ]);
    assert!(!root.join("local/other").exists());
    fs::write(root.join("local/docs/a.md"), "new ![pic](pic)")?;
    fs::write(root.join("local/docs/b.md"), "changed")?;
    save(
        "edit",
        dev(&[
            "check",
            "task",
            "local",
            "--at",
            "0",
            "docs/a.md",
            "docs/b.md",
        ]),
    )?;
    let updated = dev(&["record", "edit", "local", "pair", "two-docs"]);
    let head = updated["head"].as_str().unwrap();
    run("hub", &["sync", "dev", head, "pull"], false); // source still missing the other subtree
    assert!(
        dev(&["sync", "hub", id, "fill"])["complete"]
            .as_bool()
            .unwrap()
    );
    let paused = run(
        "hub",
        &["sync", "dev", head, "pull", "--max-objects", "1"],
        false,
    );
    assert_eq!(paused["complete"], false);
    assert_eq!(paused["transferred"], 1);
    run("hub", &["submit", "main", head, "entry"], false);
    assert_eq!(hub(&["sync", "dev", head, "pull"])["complete"], true);
    assert_eq!(hub(&["sync", "dev", head, "pull"])["payload_bytes"], 0);
    assert!(hub(&["status", "main", "entry"]).is_null());
    let received = hub(&["submit", "main", head, "entry"]);
    assert!(received["adopted"].is_null());
    assert_eq!(hub(&["status", "main", "entry"]), received);
    let batch = hub(&["batch", "main"]);
    let candidate = batch["candidate"].as_str().unwrap();
    run(
        "hub",
        &["verify", candidate, "docs/a.md", "--", "/usr/bin/false"],
        false,
    );
    assert_eq!(hub(&["tip", "main"]), initial);
    let proof = hub(&[
        "verify",
        candidate,
        "docs/a.md",
        "docs/b.md",
        "docs/pic",
        "--",
        "/bin/sh",
        "-ec",
        r#"grep -q '^new ' docs/a.md && grep -qx changed docs/b.md && test -s docs/pic"#,
    ]);
    let publish = ["adopt", proof.as_str().unwrap(), "release-pair"];
    let result = hub(&publish);
    assert_eq!(result["head"], head);
    assert_eq!(hub(&publish), result);
    assert_eq!(hub(&["status", "main", "entry"])["adopted"], result);
    run("clean", &["init"], true);
    run("clean", &["sync", "hub", head, "copy"], true);
    run("clean", &["audit", head], true);
    run("clean", &["restore-all", head, "restored"], true);
    run("clean", &["restore-all", id, "restored"], false);
    run("clean", &["restore-all", id, "original"], true);
    for p in ["docs/a.md", "docs/b.md", "docs/pic", "other"] {
        let expected = if p == "other" { "start" } else { "local" };
        assert_eq!(
            fs::read(root.join(expected).join(p))?,
            fs::read(root.join("restored").join(p))?
        );
        assert_eq!(
            fs::read(root.join("start").join(p))?,
            fs::read(root.join("original").join(p))?
        );
    }
    assert_eq!(run("clean", &["tip", "main"], true), initial);
    Ok(())
}

// Follow only the permitted radix paths in the raw store, not Repo's lookup or
// sync report. The insert counter never decreases, even if a fill is deleted.
fn check_sparse(
    path: &Path,
    history: &[String],
    paths: &[&str],
    versions: &BTreeMap<String, Expected>,
) -> Result<()> {
    let db = DB::open_for_read_only(&Options::default(), path, false)?;
    let mut seen = BTreeSet::new();
    let mut get = |id: &str, kind: &str| -> Result<Vec<u8>> {
        seen.insert(id.to_owned());
        // Object IDs are hex, so no embedded NUL needs escaping.
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let key = format!("objects\0{id}\0\0");
        let value = db.get(key.as_bytes())?.unwrap();
        let prefix = format!("{kind}\0");
        Ok(value.strip_prefix(prefix.as_bytes()).unwrap().to_vec())
    };
    for (i, id) in history.iter().enumerate() {
        let commit: Value = serde_json::from_slice(&get(id, "commit")?)?;
        let root: Value =
            serde_json::from_slice(&get(commit["snapshot"].as_str().unwrap(), "node")?)?;
        if i == 0 {
            continue; // empty init
        }
        for &path in paths {
            let mut node = root.clone();
            for edge in path.bytes() {
                let child = node["children"][edge.to_string()].as_str().unwrap();
                node = serde_json::from_slice(&get(child, "node")?)?;
            }
            let blob = get(node["file"]["data"].as_str().unwrap(), "blob")?;
            assert_eq!(blob, versions[id].files[path].data, "{id}:{path}");
        }
    }
    let mut count = 0;
    for row in db.iterator(IteratorMode::Start) {
        if row?.0.starts_with(b"objects\0") {
            count += 1;
        }
    }
    let bound: usize = serde_json::from_slice(&db.get(b"meta\0bound\0\0")?.unwrap())?;
    assert_eq!((count, bound), (seen.len(), seen.len()), "{path:?}");
    Ok(())
}

fn record(
    root: &Path,
    versions: &mut BTreeMap<String, Expected>,
    db: &str,
    parent: &str,
    key: &str,
    changes: Model,
) -> Result<String> {
    let run = cli(root);
    let view = format!("view-{db}");
    let task = if db == "hub" { "work" } else { "task" };
    let mut args = vec!["check", task, &view];
    for (path, file) in &changes {
        let dest = root.join(&view).join(path);
        fs::write(&dest, &file.data)?;
        if file.executable {
            fs::set_permissions(dest, fs::Permissions::from_mode(0o700))?;
        }
        args.push(path);
    }
    fs::write(
        root.join("plan"),
        serde_json::to_vec(&run(db, &args, true))?,
    )?;
    let tip = run(db, &["record", "plan", &view, key, key], true);
    let head = tip["head"].as_str().unwrap().to_owned();
    let mut files = if versions.is_empty() {
        Model::new()
    } else {
        versions[parent].files.clone()
    };
    files.extend(changes);
    let expected = Expected {
        files,
        parents: vec![parent.into()],
        operation: key.into(),
        renames: Some(vec![]),
    };
    assert!(versions.insert(head.clone(), expected).is_none());
    Ok(head)
}

#[test]
fn partial_submissions_preserve_both_histories_without_backfill() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let run = cli(root);
    let hub = |args: &[&str]| run("hub", args, true);
    let init = hub(&["init"])["head"].as_str().unwrap().to_owned();
    for db in ["A", "B", "C"] {
        assert_eq!(run(db, &["init"], true)["head"], init);
    }
    fs::rename(root.join("C"), root.join("offline"))?;

    let publish = |head: &str, key: &str, script: &str| {
        let status = ["status", "main", key];
        assert!(hub(&status).is_null());
        let mut receipt = hub(&["submit", "main", head, key]);
        assert_eq!(receipt["submission"]["source"], head);
        assert!(receipt["adopted"].is_null());
        assert_eq!(hub(&status), receipt);
        let batch = hub(&["batch", "main"]);
        assert_eq!(batch["included"], json!([key]));
        let proof = hub(&[
            "verify",
            batch["candidate"].as_str().unwrap(),
            "docs/a.md",
            "docs/b.md",
            "peer",
            "--",
            "/bin/sh",
            "-ec",
            script,
        ]);
        let tip = hub(&["adopt", proof.as_str().unwrap(), &format!("adopt-{key}")]);
        assert_eq!(hub(&["tip", "main"]), tip);
        receipt["adopted"] = tip.clone();
        assert_eq!(hub(&status), receipt);
        tip["head"].as_str().unwrap().to_owned()
    };

    fs::create_dir_all(root.join("view-hub/docs"))?;
    fs::create_dir(root.join("view-hub/u"))?;
    let text = |s: &str| File::plain(s.as_bytes().to_vec());
    let mut seed = Model::from([
        ("docs/a.md".into(), text("old document")),
        ("docs/b.md".into(), text("note")),
        ("docs/pic".into(), File::plain(vec![255, 0, 128])),
        ("docs/deps.list".into(), text("config\n")),
        ("docs/config".into(), text("theme=blue")),
        ("peer".into(), text("old peer")),
        (
            "large".into(),
            File {
                data: vec![11; 1 << 20],
                executable: true,
            },
        ),
    ]);
    for i in seed.len()..4000 {
        seed.insert(format!("u/{i:04}"), File::plain(i.to_le_bytes().to_vec()));
    }
    let mut versions = BTreeMap::new();
    let mut base = record(root, &mut versions, "hub", &init, "seed", seed)?;
    for i in 1..=8 {
        let changes = Model::from([
            ("docs/a.md".into(), text(&format!("base {i} ![pic](pic)"))),
            ("peer".into(), text(&format!("peer {i}"))),
        ]);
        let key = format!("history-{i}");
        base = record(root, &mut versions, "hub", &base, &key, changes)?;
    }
    assert_eq!(publish(&base, "base", "grep -qx 'peer 8' peer"), base);

    let docs = [
        "docs/a.md",
        "docs/b.md",
        "docs/config",
        "docs/deps.list",
        "docs/pic",
    ];
    let found = run(
        "A",
        &["discover", "hub", &base, "docs", "docs/a.md", "docs/b.md"],
        true,
    );
    assert_eq!(found["paths"], json!(docs));
    run("B", &["fetch-paths", "hub", &base, "peer"], true);
    let initial = vec![init, base.clone()];
    for (db, view, paths) in [("A", "view-A", &docs[..]), ("B", "view-B", &["peer"][..])] {
        check_sparse(&root.join(db), &initial, paths, &versions)?;
        run(db, &["branch", "task", &base], true);
        let mut args = vec!["view", "task", view];
        args.extend(paths);
        run(db, &args, true);
    }
    let mut a = initial.clone();
    let mut a_bytes = 0;
    for i in 1..=3 {
        let changes = Model::from([
            ("docs/a.md".into(), text(&format!("edit {i} ![pic](pic)"))),
            ("docs/b.md".into(), text(&format!("note {i}"))),
        ]);
        a_bytes += changes.values().map(|f| f.data.len()).sum::<usize>();
        let key = format!("a-{i}");
        let parent = a.last().unwrap();
        a.push(record(root, &mut versions, "A", parent, &key, changes)?);
        check_sparse(&root.join("A"), &a, &docs, &versions)?;
    }
    let mut b = initial;
    let mut peer = text("independent");
    peer.executable = true;
    let b_bytes = peer.data.len();
    let changes = Model::from([("peer".into(), peer.clone())]);
    b.push(record(root, &mut versions, "B", &base, "b-1", changes)?);

    let mut published = base.clone();
    for (db, history, paths, bytes, script) in [
        (
            "B",
            &b,
            &["peer"][..],
            b_bytes,
            "grep -q '^base 8 ' docs/a.md && test -x peer && grep -qx independent peer",
        ),
        (
            "A",
            &a,
            &docs[..],
            a_bytes,
            "grep -q '^edit 3 ' docs/a.md && grep -qx 'note 3' docs/b.md && test -x peer && grep -qx independent peer",
        ),
    ] {
        let head = history.last().unwrap();
        let sparse = || check_sparse(&root.join(db), history, paths, &versions);
        sparse()?;
        run("hub", &["sync", db, head, "probe"], false);
        assert_eq!(hub(&["tip", "main"])["head"], published);
        sparse()?;
        let key = db.to_ascii_lowercase();
        let sync = ["sync-since", db, &base, head, &key];
        let transfer = hub(&sync);
        assert_eq!(transfer["complete"], true);
        assert_eq!(transfer["replay"], false);
        assert_eq!(transfer["commits"], history.len() - 2);
        assert_eq!(transfer["blob_bytes"], bytes);
        assert!(transfer["manifest_bytes"].as_u64().unwrap() > 0);
        let replay = hub(&sync);
        assert_eq!(replay["complete"], true);
        assert_eq!(replay["replay"], true);
        assert_eq!(replay["blob_bytes"], 0);
        sparse()?;
        assert_eq!(hub(&["tip", "main"])["head"], published);
        published = publish(head, &key, script);
        if db == "B" {
            assert_eq!(&published, head);
        }
        sparse()?;
        fs::remove_dir_all(root.join(db))?;
    }
    let mut files = versions[a.last().unwrap()].files.clone();
    files.insert("peer".into(), peer);
    let merge = Expected {
        files,
        parents: vec![b.last().unwrap().clone(), a.last().unwrap().clone()],
        operation: "merge".into(),
        renames: None,
    };
    assert!(versions.insert(published.clone(), merge).is_none());
    p9_support::check(
        &Repo::open(root.join("hub"))?,
        &Repo::init(root.join("fresh"))?,
        &published,
        &versions,
    )
}
