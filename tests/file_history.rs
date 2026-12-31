use anyhow::{Result, ensure};
use rocksdb::{DB, IteratorMode, Options};
use serde_json::Value;
use std::{path::Path, process::Command};
use tabula_rasa::{Change, ContentDelta, Edit, File, Repo, Tip};

fn put(path: &str, text: &str) -> Change<Vec<u8>> {
    Change::Put(path.into(), File::plain(text.as_bytes().to_vec()))
}

fn save(repo: &Repo, task: &str, key: &str, ops: Vec<Change<Vec<u8>>>) -> Result<Tip> {
    let plan = repo.confirm(task, ops.clone())?;
    repo.record(&plan, &[], key, key, |p| {
        Ok(ops
            .iter()
            .find_map(|c| match c {
                Change::Put(path, f) if path == p => Some(f.clone()),
                _ => None,
            })
            .unwrap())
    })
}

fn cli(root: &Path, args: &[&str]) -> Result<Value> {
    let result = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .current_dir(root)
        .args(["--db", "local"])
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    if args[0] == "fetch-body" {
        ensure!(result.stdout.is_empty(), "unexpected fetch-body response");
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&result.stdout)?)
}

#[test]
fn history_cli_fetches_no_blobs_and_offline_text_needs_only_two_bodies() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let hub = Repo::init(root.join("hub"))?;
    let mut files = vec![
        put("a", "start\r\n旧\nend"),
        Change::Put("large".into(), File::plain(vec![7; 1024 * 1024])),
    ];
    files.extend((2..4000).map(|i| put(&format!("other/{i}"), "hidden")));
    let first = save(&hub, "work", "seed", files)?;
    let moved = save(
        &hub,
        "work",
        "move",
        vec![Change::Rename("a".into(), "b".into())],
    )?;
    let edit = save(&hub, "work", "edit", vec![put("b", "start\r\n新\nend")])?;
    let last = save(&hub, "work", "other", vec![put("other/3", "unrelated")])?;
    let local = Repo::init(root.join("local"))?;
    let original = local.tip("work")?;
    assert!(local.file_log(&last.head, "b", 1).is_err());
    hub.take_stats();
    let page = local.fetch_history(&hub, &last.head, "b", 2)?;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].operation, "edit");
    assert_eq!(page.next[0].id, moved.head);
    assert_eq!(page.next[0].path, "b");
    let stats = hub.take_stats();
    assert_eq!((stats.blob_bytes_read, stats.paths_enumerated), (0, 0));
    assert!(stats.node_reads < 30);
    assert_eq!(stats.commit_reads, 3);
    eprintln!(
        "4k first page: {} commits, {} nodes, {} logical bytes, {} body bytes",
        stats.commit_reads, stats.node_reads, stats.object_bytes_read, stats.blob_bytes_read
    );
    assert!(local.commit(&first.head).is_err());
    assert!(local.file_log(&last.head, "b", 4).is_err());
    drop(local);
    drop(hub);
    let next = cli(
        root,
        &["fetch-history", "hub", &moved.head, "b", "--depth", "2"],
    )?;
    assert_eq!(next["events"][0]["parent"]["path"], "a");
    assert_eq!(next["events"][0]["version"]["path"], "b");
    assert_eq!(next["events"][1]["operation"], "seed");
    let storage = || -> Result<(usize, usize)> {
        let db = DB::open_for_read_only(&Options::default(), root.join("local"), false)?;
        let (mut blobs, mut metadata) = (0, 0);
        for entry in db.iterator(IteratorMode::Start) {
            let (key, value) = entry?;
            if !key.starts_with(b"objects\0") {
                continue;
            }
            if value.starts_with(b"blob\0") {
                blobs += 1;
            }
            if let Some(data) = value
                .strip_prefix(b"commit\0")
                .or_else(|| value.strip_prefix(b"node\0"))
            {
                metadata += data.len();
            }
        }
        Ok((blobs, metadata))
    };
    let (blobs, stored) = storage()?;
    assert_eq!(blobs, 0);
    eprintln!("4k after both pages: {stored} bytes of metadata including init");
    let local = Repo::open(root.join("local"))?;
    assert!(local.index(&last.head).is_err());
    assert!(local.diff(&first.head, &last.head, &[], false).is_err());
    assert!(
        local
            .diff(&moved.head, &edit.head, &["b".into()], true)
            .is_err()
    );
    drop(local);
    let meta = cli(root, &["diff", &moved.head, &edit.head])?;
    assert!(meta["b"].get("content").is_none());
    assert_ne!(meta["b"]["before"], meta["b"]["after"]);
    assert_eq!(storage()?.0, 0);
    for id in [&moved.head, &edit.head] {
        cli(root, &["fetch-body", "hub", id, "b"])?;
    }
    assert_eq!(storage()?.0, 2);
    std::fs::remove_dir_all(root.join("hub"))?;
    let log = cli(root, &["file-log", &last.head, "b"])?;
    assert_eq!(log["events"].as_array().unwrap().len(), 3);
    assert_eq!(log["events"][2]["version"]["id"], first.head);
    let diff = cli(root, &["diff", &moved.head, &edit.head, "b", "--text"])?;
    assert_eq!(
        diff["b"]["content"],
        serde_json::json!({"kind":"text","line":2,"removed":"旧\n","added":"新\n"})
    );
    let local = Repo::open(root.join("local"))?;
    assert_eq!(local.tip("work")?, original);
    assert_eq!(local.tip("main")?, original);
    Ok(())
}

#[test]
fn working_status_is_scoped_and_never_converts_an_omitted_file_to_a_delete() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let repo = Repo::init(root.join("local"))?;
    let before = save(
        &repo,
        "work",
        "base",
        vec![
            put("a", "aa"),
            put("b", "bb"),
            put("c", "cc"),
            put("private", "not selected"),
        ],
    )?;
    let view = root.join("view");
    std::fs::create_dir(&view)?;
    for (p, s) in [("a", "aa"), ("b", "new"), ("d", "new")] {
        std::fs::write(view.join(p), s)?;
    }
    drop(repo);
    let status = cli(
        root,
        &[
            "work-status",
            &before.head,
            "view",
            "a",
            "b",
            "c",
            "d",
            "unknown",
            "--text",
        ],
    )?;
    assert_eq!(status["a"]["state"], "unchanged");
    assert_eq!(status["b"]["state"], "modified");
    assert_eq!(status["b"]["content"]["removed"], "bb");
    assert_eq!(status["c"]["state"], "missing_from_view");
    assert!(status["c"].get("content").is_none());
    assert_eq!(status["d"]["state"], "added");
    assert_eq!(status["unknown"]["state"], "absent");
    assert!(status.get("private").is_none());
    let repo = Repo::open(root.join("local"))?;
    assert_eq!(repo.tip("work")?, before);
    assert_eq!(repo.read(&before.head, "c")?.data, b"cc");
    assert!(!view.join("c").exists());
    std::os::unix::fs::symlink(view.join("a"), view.join("link"))?;
    assert!(
        repo.work_status(&before.head, &view, &["link".into()], false)
            .is_err()
    );
    assert!(
        repo.work_status(&before.head, &root.join("missing"), &["a".into()], false)
            .is_err()
    );
    assert!(repo.work_status(&before.head, &view, &[], false).is_err());
    Ok(())
}

#[test]
fn modes_binary_absence_and_recreation_are_distinct() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("repo"))?;
    let a = save(
        &repo,
        "work",
        "add",
        vec![
            put("x", "same"),
            put("raw", ""),
            put("text", "a\nb"),
            put("gone", "bye\n"),
        ],
    )?;
    let b = save(
        &repo,
        "work",
        "mode",
        vec![
            Change::Put(
                "x".into(),
                File {
                    data: b"same".to_vec(),
                    executable: true,
                },
            ),
            put("raw", "\0"),
            put("text", "a\nb\n"),
            Change::Delete("gone".into()),
            put("empty", ""),
        ],
    )?;
    let paths = ["x", "raw", "text", "gone", "empty"].map(str::to_owned);
    assert!(repo.diff(&a.head, &b.head, &[], true).is_err());
    assert_eq!(
        repo.diff(&a.head, &b.head, &[], false)?,
        repo.diff(&a.head, &b.head, &paths, false)?
    );
    let diff = repo.diff(&a.head, &b.head, &paths, true)?;
    assert_eq!(diff["raw"].content, Some(ContentDelta::Binary));
    assert!(diff["x"].content.is_none() && diff["x"].after.as_ref().unwrap().executable);
    assert!(diff["gone"].after.is_none());
    assert!(diff["empty"].before.is_none() && diff["empty"].after.is_some());
    assert_eq!(
        diff["text"].content,
        Some(ContentDelta::Text {
            line: 2,
            removed: "b".into(),
            added: "b\n".into()
        })
    );
    let del = save(&repo, "work", "remove", vec![Change::Delete("x".into())])?;
    let again = save(&repo, "work", "new", vec![put("x", "same")])?;
    let old = repo.file_log(&del.head, "x", 8)?;
    assert_eq!(old.events.len(), 3);
    assert!(old.events[0].after.is_none());
    let current = repo.file_log(&again.head, "x", 8)?;
    assert_eq!(current.events.len(), 1);
    assert!(current.events[0].before.is_none());
    assert!(current.next.is_empty());
    assert!(repo.file_log(&again.head, "x", 0).is_err());
    assert!(repo.file_log(&again.head, "../x", 2).is_err());
    Ok(())
}

#[test]
fn merge_walk_keeps_both_parent_comparisons_and_visits_common_parent_once() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let base = save(
        &hub,
        "work",
        "seed",
        vec![put("x", "a\nb\nc\n"), put("other", "private")],
    )?;
    hub.branch("side", &base.head)?;
    let left = save(&hub, "work", "left", vec![put("x", "A\nb\nc\n")])?;
    let right = save(&hub, "side", "right", vec![put("x", "a\nb\nC\n")])?;
    let candidate = hub.propose("work", &right.head)?;
    let merged = hub.candidate(&candidate)?.head;
    let local = Repo::init(tmp.path().join("local"))?;
    let log = local.fetch_history(&hub, &merged, "x", 8)?;
    assert_eq!(log.events.len(), 5);
    assert_eq!(log.events[0].parent.id, left.head);
    assert_eq!(log.events[1].parent.id, right.head);
    assert_eq!(log.events[4].version.id, base.head);
    assert_eq!(local.file_log(&merged, "x", 8)?, log);
    assert_eq!(local.take_stats().blob_bytes_written, 0);
    let edited = hub.rewrite(
        "side",
        &right,
        "fix",
        Edit::Amend {
            message: "reword".into(),
            draft: None,
        },
    )?;
    let log = local.fetch_history(&hub, &edited.head, "x", 1)?;
    assert_eq!(log.events[0].parent.id, base.head);
    assert_eq!(log.events[0].version.id, edited.head);
    assert!(local.successors(&right.head)?.is_empty());
    assert!(
        local
            .submit("main", &edited.head, "not-complete", &[])
            .is_err()
    );
    Ok(())
}

#[test]
fn reworded_move_preserves_cli_history_and_sparse_resume() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    cli(root, &["init"])?;
    std::fs::create_dir_all(root.join("view/docs"))?;
    let record = |key: &str, args: &[&str]| -> Result<String> {
        let tip = cli(root, &["tip", "work"])?;
        let generation = tip["generation"].to_string();
        let mut cmd = vec![
            "record-fast",
            "work",
            tip["head"].as_str().unwrap(),
            &generation,
            "view",
            key,
            key,
        ];
        cmd.extend_from_slice(args);
        Ok(cli(root, &cmd)?["head"].as_str().unwrap().to_owned())
    };
    std::fs::write(root.join("view/docs/a"), "one")?;
    let first = record("create", &["docs/a"])?;
    std::fs::write(root.join("view/docs/a"), "two")?;
    let edit = record("edit", &["docs/a"])?;
    let moved = record("move", &["--rename", "docs/a:docs/b"])?;
    let before = cli(root, &["file-log", &moved, "docs/b"])?;
    let original = cli(root, &["file-id", &moved, "docs/b"])?;
    let amended = cli(
        root,
        &["rewrite", "work", &moved, "3", "fix", "amend", "reword"],
    )?;
    let head = amended["head"].as_str().unwrap();
    let identity = cli(root, &["file-id", head, "docs/b"])?;
    assert_eq!(identity["file_id"], original["file_id"]);
    assert_eq!(identity["birth"], original["birth"]);
    let log = cli(root, &["file-log", head, "docs/b"])?;
    let events = log["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(before["events"].as_array().unwrap()[1..], events[1..]);
    assert_eq!(before["events"][0]["parent"], events[0]["parent"]);
    assert_eq!(events[0]["version"]["id"], head);
    assert_eq!(events[0]["version"]["path"], "docs/b");
    assert_eq!(events[0]["parent"]["id"], edit);
    assert_eq!(events[0]["parent"]["path"], "docs/a");
    assert!(!events[0]["before"].is_null());
    assert_eq!(events[0]["before"], events[0]["after"]);
    assert_eq!(events[1]["operation"], "edit");
    assert_eq!(events[2]["version"]["id"], first);
    assert_eq!(events[2]["version"], identity["birth"]);

    std::fs::rename(root.join("local"), root.join("hub"))?;
    cli(root, &["init"])?;
    let page = cli(
        root,
        &["fetch-history", "hub", head, "docs/b", "--depth", "1"],
    )?;
    assert_eq!(page["events"][0], events[0]);
    assert_eq!(page["next"][0], events[0]["parent"]);
    assert_eq!(
        cli(root, &["file-log", head, "docs/b", "--depth", "1"])?,
        page
    );
    assert!(Repo::open(root.join("local"))?.commit(&first).is_err());
    let rest = cli(
        root,
        &["fetch-history", "hub", &edit, "docs/a", "--depth", "2"],
    )?;
    assert_eq!(rest["events"].as_array().unwrap(), &events[1..]);
    assert_eq!(cli(root, &["file-log", head, "docs/b"])?, log);
    assert_eq!(cli(root, &["file-id", head, "docs/b"])?, identity);
    assert_eq!(cli(root, &["successors", &moved])?, serde_json::json!([]));
    Ok(())
}

#[test]
fn reword_does_not_turn_combined_moves_into_direct_edges() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("hub"))?;
    let sparse = Repo::init(tmp.path().join("local"))?;
    let first = save(&repo, "work", "create", vec![put("a", "same")])?;
    let moved = save(
        &repo,
        "work",
        "move",
        vec![Change::Rename("a".into(), "b".into())],
    )?;
    repo.branch("side", &moved.head)?;
    let again = save(
        &repo,
        "side",
        "move-again",
        vec![Change::Rename("b".into(), "c".into())],
    )?;
    let squash = Edit::Squash {
        message: "combine".into(),
    };
    let combined = repo.rewrite("side", &again, "chain", squash.clone())?;
    let log = repo.file_log(&combined.head, "c", 8)?;
    assert_eq!(log.events.len(), 1);
    assert!(log.events[0].before.is_none());
    assert!(repo.file_log(&combined.head, "b", 8)?.events.is_empty());

    // A single surviving a→b hint and identical bytes, but a different birth.
    save(&repo, "work", "delete", vec![Change::Delete("b".into())])?;
    let new = save(&repo, "work", "recreate", vec![put("b", "same")])?;
    let replacement = repo.rewrite("work", &new, "replace", squash.clone())?;
    let net = repo.rewrite("work", &replacement, "net", squash)?;
    let amended = repo.rewrite(
        "work",
        &net,
        "fix",
        Edit::Amend {
            message: "reword".into(),
            draft: None,
        },
    )?;
    assert_ne!(
        repo.file_identity(&first.head, "a")?.file_id,
        repo.file_identity(&amended.head, "b")?.file_id
    );
    let log = sparse.fetch_history(&repo, &amended.head, "b", 8)?;
    assert_eq!(log.events.len(), 1);
    assert!(log.events[0].before.is_none() && log.next.is_empty());
    assert_eq!(sparse.file_log(&amended.head, "b", 8)?, log);
    Ok(())
}
