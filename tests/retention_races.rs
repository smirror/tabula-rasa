use anyhow::Result;
use std::{fs, path::Path, sync::Barrier, thread, time::Duration};
use tabula_rasa::{Change, File, Repo, Tip, retention::Scope};

fn record(repo: &Repo, request: &str, files: &[(&str, &str)]) -> Result<Tip> {
    let file = |text: &str| File::plain(text.as_bytes().to_vec());
    repo.record_fast(
        "work",
        &repo.tip("work")?,
        files
            .iter()
            .map(|(p, s)| Change::Put((*p).into(), file(s)))
            .collect(),
        request,
        request,
        |path| Ok(file(files.iter().find(|(p, _)| *p == path).unwrap().1)),
    )
}

fn source(root: &Path) -> Result<(Repo, String)> {
    let repo = Repo::init(root.join("source"))?;
    let tip = record(
        &repo,
        "seed",
        &[
            ("a", "shared"),
            ("b", "spare"),
            ("keep", "active"),
            ("old", "before"),
            ("new", "after"),
        ],
    )?;
    Ok((repo, tip.head))
}

fn race<T, U: Send>(local: impl FnOnce() -> T, other: impl FnOnce() -> U + Send) -> (T, U) {
    let gate = Barrier::new(2);
    thread::scope(|s| {
        let worker = s.spawn(|| {
            gate.wait();
            other()
        });
        gate.wait();
        (local(), worker.join().unwrap())
    })
}

#[test]
fn interrupted_transfer_blocks_even_a_matching_restore_until_reconnect() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = source(root)?;
    let db = root.join("terminal");
    let repo = Repo::init_offline(&db)?;
    let partial = repo.sync_from(&source, &head, "pull", Some(1))?;
    assert!(!partial.complete && partial.remaining > 0);
    drop(repo);
    let repo = Repo::open(db)?;
    let plan = |name: &str| {
        let archive = root.join(name);
        let proof = archive.with_extension("proof");
        let digest = repo.backup(&archive)?.digest;
        Repo::restore_backup(&archive, &digest, &proof)?;
        repo.reclaim_plan(&archive, &digest, &proof)
    };
    assert!(
        plan("partial")
            .unwrap_err()
            .to_string()
            .contains("unresolved transfer")
    );
    assert!(repo.sync_from(&source, &head, "pull", None)?.complete);
    plan("complete")?;
    assert_eq!(repo.read(&head, "b")?.data, b"spare");
    Ok(())
}

#[test]
fn expired_batch_races_writers_and_workspace_update() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let (source, head) = source(&root)?;
    let db = root.join("terminal");
    let repo = Repo::init_offline(&db)?;
    let old = repo.pin_offline(&source, "expired", &head, &Scope::Snapshot)?;
    let shared = source.offline_inventory(&head, &Scope::File("a".into()))?;
    repo.pin_offline(&source, "active", &head, &Scope::File("keep".into()))?;
    repo.release_pin("expired", Some(1))?;
    let base = record(&repo, "base", &[("edit", "before"), ("local", "original")])?;
    let ws = root.join("workspace");
    repo.workspace_create(&ws, "work", &base, &["edit".into(), "local".into()])?;
    fs::write(ws.join("local"), "unsaved")?;
    let target = record(&repo, "target", &[("edit", "after")])?;
    let update = repo.workspace_plan(&ws, &target)?;
    let archive = root.join("archive");
    let digest = repo.backup(&archive)?.digest;
    let proof = root.join("proof");
    Repo::restore_backup(&archive, &digest, &proof)?;
    // All independent contenders inherit the same inclusive one-second deadline.
    thread::sleep(Duration::from_millis(2200));

    for op in ["pin", "record", "transfer"] {
        for ordered in [true, false] {
            let dir = root.join(format!("{op}-{ordered}"));
            Repo::restore_backup(&archive, &digest, &dir)?;
            let writer = Repo::open(&dir)?;
            let collector = Repo::open(&dir)?;
            let plan = collector.reclaim_plan(&archive, &digest, &proof)?;
            assert!(plan.candidates.iter().any(|c| c.id == old.files["a"].data));
            let out = dir.with_extension("out");
            let write = || -> Result<()> {
                match op {
                    "pin" => {
                        writer.pin_offline(&source, "new", &head, &Scope::File("a".into()))?;
                    }
                    "record" => {
                        let put = || record(&writer, "write", &[("a", "shared")]);
                        let tip = match put() {
                            Err(e)
                                if !ordered
                                    && e.to_string()
                                        .contains("object store changed during validation") =>
                            {
                                assert_eq!(writer.tip("work")?, target);
                                put()?
                            }
                            result => result?,
                        };
                        assert_eq!(writer.tip("work")?, tip);
                    }
                    _ => assert!(writer.sync_from(&source, &head, "pull", None)?.complete),
                }
                Ok(())
            };
            // Force commit-before-apply once, then let either transaction win.
            if ordered {
                write()?;
            }
            let (arc, hash, restored, token) = (&archive, &digest, &proof, &plan.token);
            let (written, result) = race(
                || if ordered { Ok(()) } else { write() },
                move || collector.reclaim_apply(arc, hash, restored, token),
            );
            written?;
            let live = Repo::open(&dir)?;
            let holds = live.holdings()?;
            match result {
                Ok(done) => {
                    assert!(!ordered && !done.replay);
                    assert_eq!(done.removed, plan.candidates);
                    // Only a later pin can reacquire a removed offline object.
                    for c in &done.removed {
                        let repinned = op == "pin" && shared.objects.contains(&c.id);
                        assert_eq!(holds.deadlines.contains_key(&c.id), repinned);
                    }
                    assert!(
                        live.reclaim_apply(&archive, &digest, &proof, &plan.token)?
                            .replay
                    );
                }
                Err(e) => {
                    assert!(
                        e.to_string().contains("backup and repository differ"),
                        "{e:#}"
                    );
                    assert!(
                        plan.candidates
                            .iter()
                            .all(|c| holds.deadlines.contains_key(&c.id))
                    );
                }
            }
            match op {
                "pin" => {
                    live.restore_pin("new", &out)?;
                    assert_eq!(fs::read(out.join("a"))?, b"shared");
                }
                "record" => assert_eq!(live.read(&live.tip("work")?.head, "a")?.data, b"shared"),
                _ => assert!(live.offline_inventory(&head, &Scope::Snapshot)?.ready()),
            }
            let active = dir.with_extension("active");
            live.restore_pin("active", &active)?;
            assert_eq!(fs::read(active.join("keep"))?, b"active");
        }
    }

    // Workspace metadata changes on disk, not in the DB. Both operations must succeed.
    let other = Repo::open(&db)?;
    let workspace = &ws;
    let (collected, updated) = race(
        || -> Result<()> {
            let plan = repo.reclaim_plan(&archive, &digest, &proof)?;
            assert!(!plan.candidates.is_empty());
            for name in ["old", "new"] {
                assert!(!plan.candidates.iter().any(|c| c.id == old.files[name].data));
            }
            repo.reclaim_apply(&archive, &digest, &proof, &plan.token)?;
            Ok(())
        },
        move || other.workspace_apply(workspace, &update, "update"),
    );
    collected?;
    assert_eq!(updated?.base, target);
    assert_eq!(repo.workspace_status(&ws)?.workspace.base, target);
    assert_eq!(fs::read(ws.join("local"))?, b"unsaved");
    assert_eq!(fs::read(ws.join("edit"))?, b"after");
    assert_eq!(repo.read(&base.head, "edit")?.data, b"before");
    assert_eq!(repo.read(&target.head, "edit")?.data, b"after");
    Ok(())
}
