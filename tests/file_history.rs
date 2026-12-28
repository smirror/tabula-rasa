use anyhow::{Result, ensure};
use rusqlite::Connection;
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
    let next = cli(
        root,
        &["fetch-history", "hub", &moved.head, "b", "--depth", "2"],
    )?;
    assert_eq!(next["events"][0]["parent"]["path"], "a");
    assert_eq!(next["events"][0]["version"]["path"], "b");
    assert_eq!(next["events"][1]["operation"], "seed");
    let db = Connection::open(root.join("local"))?;
    let count = || {
        db.query_row("SELECT count(*) FROM objects WHERE kind='blob'", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert_eq!(count()?, 0);
    let stored: i64 = db.query_row(
        "SELECT sum(length(data)) FROM objects WHERE kind IN ('commit','node')",
        [],
        |r| r.get(0),
    )?;
    eprintln!("4k after both pages: {stored} bytes of metadata including init");
    assert!(local.index(&last.head).is_err());
    assert!(local.diff(&first.head, &last.head, &[], false).is_err());
    assert!(
        local
            .diff(&moved.head, &edit.head, &["b".into()], true)
            .is_err()
    );
    let meta = cli(root, &["diff", &moved.head, &edit.head])?;
    assert!(meta["b"].get("content").is_none());
    assert_ne!(meta["b"]["before"], meta["b"]["after"]);
    assert_eq!(count()?, 0);
    for id in [&moved.head, &edit.head] {
        cli(root, &["fetch-body", "hub", id, "b"])?;
    }
    assert_eq!(count()?, 2);
    drop(hub);
    std::fs::remove_file(root.join("hub"))?;
    let log = cli(root, &["file-log", &last.head, "b"])?;
    assert_eq!(log["events"].as_array().unwrap().len(), 3);
    assert_eq!(log["events"][2]["version"]["id"], first.head);
    let diff = cli(root, &["diff", &moved.head, &edit.head, "b", "--text"])?;
    assert_eq!(
        diff["b"]["content"],
        serde_json::json!({"kind":"text","line":2,"removed":"旧\n","added":"新\n"})
    );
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
fn failed_fetch_never_leaves_partial_metadata_or_treats_damage_as_a_delete() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let base = save(&hub, "work", "base", vec![put("x", "1")])?;
    let tip = save(&hub, "work", "next", vec![put("x", "2")])?;
    let local = Repo::init(tmp.path().join("local"))?;
    let db = Connection::open(tmp.path().join("local"))?;
    db.execute_batch("CREATE TRIGGER stop BEFORE INSERT ON objects WHEN NEW.kind='commit' BEGIN SELECT RAISE(ABORT,'stop'); END;")?;
    assert!(local.fetch_history(&hub, &tip.head, "x", 2).is_err());
    assert_eq!(
        db.query_row("SELECT count(*) FROM objects", [], |r| r.get::<_, i64>(0))?,
        2
    );
    db.execute_batch("DROP TRIGGER stop")?;
    local.fetch_history(&hub, &tip.head, "x", 2)?;
    let root = local.commit(&base.head)?.snapshot;
    assert_eq!(
        db.execute("UPDATE objects SET data=x'ff' WHERE id=?", [&root])?,
        1
    );
    assert!(local.file_log(&tip.head, "x", 2).is_err());
    assert!(
        local
            .diff(&base.head, &tip.head, &["x".into()], false)
            .is_err()
    );
    assert!(local.fetch_history(&hub, &tip.head, "x", 2).is_err());
    Ok(())
}
