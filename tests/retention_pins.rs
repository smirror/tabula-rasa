use anyhow::Result;
use serde_json::to_value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tabula_rasa::{Change, File, Repo, retention::Scope};

fn source(root: &Path) -> Result<(Repo, String)> {
    let repo = Repo::init(root.join("source"))?;
    let files = [
        ("d/a", File::plain(b"note".to_vec())),
        (
            "d/sub/tool",
            File {
                data: vec![0, 255, 1],
                executable: true,
            },
        ),
        ("d-alt/x", File::plain(b"outside".to_vec())),
    ];
    let tip = repo.record_fast(
        "work",
        &repo.tip("work")?,
        files
            .iter()
            .map(|(p, f)| Change::Put((*p).into(), f.clone()))
            .collect(),
        "seed",
        "seed files",
        |path| Ok(files.iter().find(|(p, _)| *p == path).unwrap().1.clone()),
    )?;
    Ok((repo, tip.head))
}

#[test]
fn sparse_failure_leaves_no_rows_and_retry_restores_only_pinned_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (full, head) = source(root)?;
    let sparse = Repo::init_terminal(root.join("sparse"))?;
    sparse.fetch_paths(&full, &head, &["d/a".into()])?;
    let scope = Scope::Directory("d".into());
    assert!(
        sparse
            .offline_inventory(&head, &Scope::File("d/a".into()))?
            .ready()
    );
    assert!(!sparse.offline_inventory(&head, &scope)?.ready());
    let path = root.join("terminal");
    let terminal = Repo::init_offline(&path)?;
    let archive = root.join("before");
    let before = terminal.backup(&archive)?;
    assert!(
        terminal
            .pin_offline(&sparse, "tools", &head, &scope)
            .is_err()
    );
    assert_eq!(terminal.verify_backup(&archive, &before.digest)?, before);
    let out = root.join("out");
    assert!(terminal.restore_pin("tools", &out).is_err());
    assert!(!out.exists());

    let expected = full.offline_inventory(&head, &scope)?;
    sparse.fetch_paths(&full, &head, &["d/sub/tool".into()])?;
    assert!(!sparse.offline_inventory(&head, &Scope::Snapshot)?.ready());
    assert_eq!(
        terminal.pin_offline(&sparse, "tools", &head, &scope)?,
        expected
    );
    drop((terminal, sparse, full));
    fs::remove_dir_all(root.join("source"))?;
    fs::remove_dir_all(root.join("sparse"))?;

    let terminal = Repo::open(path)?;
    let ordinary = terminal.offline_inventory(&head, &scope)?;
    assert!(!ordinary.ready());
    assert!(ordinary.objects.is_empty());
    assert!(terminal.read(&head, "d/a").is_err());
    assert_eq!(terminal.restore_pin("tools", &out)?, expected);
    assert_eq!(fs::read(out.join("d/a"))?, b"note");
    assert_eq!(
        fs::metadata(out.join("d/a"))?.permissions().mode() & 0o111,
        0
    );
    let tool = out.join("d/sub/tool");
    assert_eq!(fs::read(&tool)?, [0, 255, 1]);
    assert_ne!(fs::metadata(tool)?.permissions().mode() & 0o111, 0);
    assert!(!out.join("d-alt").exists());
    Ok(())
}

#[test]
fn shared_objects_take_longest_inclusive_deadline_and_indefinite_wins() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (full, head) = source(tmp.path())?;
    let terminal = Repo::init_offline(tmp.path().join("terminal"))?;
    let note = Scope::File("d/a".into());
    let tool = Scope::File("d/sub/tool".into());
    let a = terminal.pin_offline(&full, "note", &head, &note)?;
    let b = terminal.pin_offline(&full, "tool", &head, &tool)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let until = now + 86400;
    let active = terminal.pin_lease("note", "reader", until)?;
    assert!(active.deadlines.values().all(Option::is_none));
    assert!(terminal.pin_lease("note", "reader", until - 1).is_err());
    assert!(terminal.pin_offline(&full, "note", &head, &tool).is_err());
    assert_eq!(to_value(terminal.holdings()?)?, to_value(&active)?);

    let one = terminal.release_pin("note", Some(60))?;
    assert!(one.generation > active.generation);
    assert_eq!(one.deadlines[&head], None);
    assert_eq!(one.deadlines[&a.files["d/a"].data], Some(until));
    let both = terminal.release_pin("tool", Some(120))?;
    let end = both.deadlines[&b.files["d/sub/tool"].data].unwrap();
    let after = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    assert!((now + 120..=after + 120).contains(&end));
    assert_eq!(both.deadlines.len(), a.objects.union(&b.objects).count());
    for id in a.objects.union(&b.objects) {
        assert_eq!(
            both.deadlines[id],
            Some(if a.objects.contains(id) { until } else { end })
        );
    }
    assert!(terminal.pin_lease("note", "late", until + 1).is_err());
    assert!(terminal.release_pin("note", None).is_err());
    assert!(terminal.release_pin("tool", Some(121)).is_err());
    assert_eq!(to_value(terminal.holdings()?)?, to_value(&both)?);

    terminal.pin_offline(&full, "forever", &head, &tool)?;
    let forever = terminal.release_pin("forever", None)?;
    for id in &b.objects {
        assert_eq!(forever.deadlines[id], None);
    }
    assert_eq!(forever.deadlines[&a.files["d/a"].data], Some(until));
    assert!(terminal.pin_lease("forever", "late", until).is_err());
    assert!(terminal.release_pin("forever", Some(60)).is_err());
    Ok(())
}

#[test]
fn backup_and_checkpoint_preserve_terminal_pins_and_source_restrictions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (full, head) = source(root)?;
    let terminal = Repo::init_offline(root.join("terminal"))?;
    let pinned = terminal.pin_offline(&full, "note", &head, &Scope::File("d/a".into()))?;
    let released = terminal.release_pin("note", Some(3600))?;
    assert!(released.deadlines.values().all(Option::is_some));
    // Supply a complete ordinary snapshot too: missing objects must not explain refusal.
    terminal.fetch_scope(&full, &head, &Scope::Snapshot)?;
    let held = terminal.holdings()?;
    assert_eq!(held.ordinary_overlap, pinned.objects);
    assert!(held.deadlines.values().all(Option::is_none));
    let held = to_value(held)?;
    let sink = Repo::init_terminal(root.join("sink"))?;
    let check = |repo: &Repo| -> Result<()> {
        assert!(repo.offline_inventory(&head, &Scope::Snapshot)?.ready());
        let mut bytes = Vec::new();
        assert!(repo.send(&head, &mut bytes).is_err());
        assert!(bytes.is_empty());
        assert!(sink.sync_from(repo, &head, "sync", None).is_err());
        assert!(sink.fetch_paths(repo, &head, &["d/a".into()]).is_err());
        assert!(sink.fetch_scope(repo, &head, &Scope::Snapshot).is_err());
        Ok(())
    };
    check(&terminal)?;
    let archive = root.join("archive");
    let report = terminal.backup(&archive)?;
    terminal.checkpoint(&root.join("checkpoint"))?;
    drop((full, terminal));
    Repo::restore_backup(&archive, &report.digest, &root.join("restored"))?;
    for name in ["checkpoint", "restored"] {
        let copy = Repo::open(root.join(name))?;
        check(&copy)?;
        assert_eq!(to_value(copy.holdings()?)?, held);
        let out = root.join(format!("{name}-out"));
        assert_eq!(copy.restore_pin("note", &out)?, pinned);
        assert_eq!(fs::read(out.join("d/a"))?, b"note");
        assert!(!out.join("d/sub").exists());
    }
    Ok(())
}

#[test]
fn pinning_requires_a_new_opted_in_terminal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (full, head) = source(root)?;
    for (name, repo) in [
        ("regular", Repo::init(root.join("regular"))?),
        ("legacy", Repo::init_terminal(root.join("legacy"))?),
    ] {
        assert!(
            repo.pin_offline(&full, "all", &head, &Scope::Snapshot)
                .is_err()
        );
        drop(repo);
        assert!(Repo::init_offline(root.join(name)).is_err());
        assert!(
            Repo::open(root.join(name))?
                .pin_offline(&full, "all", &head, &Scope::Snapshot)
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn rollback_keeps_full_recovery_and_projects_only_ordinary_state() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (source, head) = source(root)?;
    let term = Repo::init_offline(root.join("device"))?;
    term.pin_offline(&source, "private", &head, &Scope::Snapshot)?;
    let base = term.tip("work")?;
    let file = File::plain(b"local".to_vec());
    let local = term.record_fast(
        "work",
        &base,
        vec![Change::Put("notes".into(), file.clone())],
        "req",
        "local",
        |_| Ok(file.clone()),
    )?;
    let archive = root.join("full");
    let report = term.backup(&archive)?;
    let proof = root.join("verified");
    let dest = root.join("legacy");
    assert!(
        term.export_ordinary(&archive, &report.digest, &proof, &dest)
            .is_err()
    );
    assert!(!dest.exists());
    Repo::restore_backup(&archive, &report.digest, &proof)?;
    let exported = term.export_ordinary(&archive, &report.digest, &proof, &dest)?;
    assert!(!exported.offline && !exported.delivery);
    assert_eq!(exported.actor, report.actor);
    let ordinary = Repo::open(&dest)?;
    assert_eq!(ordinary.tip("work")?, local);
    assert_eq!(ordinary.read(&local.head, "notes")?, file);
    assert!(!ordinary.offline_inventory(&head, &Scope::Snapshot)?.ready());
    assert!(ordinary.holdings().is_err());
    assert_eq!(ordinary.backup(&root.join("export.dump"))?, exported);
    assert_eq!(term.verify_backup(&archive, &report.digest)?, report);
    Repo::open(proof)?.restore_pin("private", &root.join("check"))?;
    assert_eq!(fs::read(root.join("check/d/a"))?, b"note");
    Ok(())
}

#[test]
fn legacy_marker_cannot_downgrade_an_offline_checkpoint() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let legacy = root.join("legacy");
    drop(Repo::init_terminal(&legacy)?);
    let checkpoint = root.join("checkpoint");
    Repo::init_offline(root.join("terminal"))?.checkpoint(&checkpoint)?;
    fs::copy(legacy.join("TABULA"), checkpoint.join("TABULA"))?;
    assert!(Repo::open(checkpoint).is_err());
    Ok(())
}
