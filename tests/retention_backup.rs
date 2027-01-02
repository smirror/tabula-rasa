use anyhow::Result;
use std::fs;
use tabula_rasa::{Change, File, Repo};

#[test]
fn standalone_archive_preserves_history_refs_and_replay() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    let archive = tmp.path().join("archive");
    let destination = tmp.path().join("restored");
    let repo = Repo::init(&source)?;
    let base = repo.tip("work")?;
    let tool = File {
        data: vec![0, 255, 1],
        executable: true,
    };
    let note = File::plain(b"first\n".to_vec());
    let seed = |repo: &Repo| {
        repo.record_fast(
            "work",
            &base,
            vec![
                Change::Put("bin/tool".into(), tool.clone()),
                Change::Put("note".into(), note.clone()),
            ],
            "seed",
            "initial files",
            |path| {
                Ok(if path == "bin/tool" {
                    tool.clone()
                } else {
                    note.clone()
                })
            },
        )
    };
    let first = seed(&repo)?;
    let saved = repo.branch("saved", &first.head)?;
    let revised = File::plain(b"second\n".to_vec());
    let latest = repo.record_fast(
        "work",
        &first,
        vec![Change::Put("note".into(), revised.clone())],
        "update",
        "edit note",
        |_| Ok(revised.clone()),
    )?;
    let receipt = repo.submit("main", &latest.head, "offer", &[])?;
    let report = repo.backup(&archive)?;
    assert!(archive.is_file());
    assert!(report.rows > 0 && !report.actor.is_empty() && !report.digest.is_empty());
    assert_eq!((report.pending, report.rewrites), (1, 0));
    assert_eq!(repo.verify_backup(&archive, &report.digest)?, report);
    drop(repo);
    fs::rename(&source, tmp.path().join("offline"))?;

    assert_eq!(
        Repo::restore_backup(&archive, &report.digest, &destination)?,
        report
    );
    let restored = Repo::open(destination)?;
    assert_eq!(restored.verify_backup(&archive, &report.digest)?, report);
    assert_eq!(restored.tip("saved")?, saved);
    assert_eq!(restored.read(&saved.head, "note")?, note);
    assert_eq!(restored.read(&latest.head, "note")?, revised);
    assert_eq!(restored.read(&latest.head, "bin/tool")?, tool);
    assert_eq!(seed(&restored)?, first);
    assert_eq!(restored.tip("work")?, latest);
    assert_eq!(restored.status("main", "offer")?, Some(receipt.clone()));
    assert_eq!(
        restored.submit("main", &latest.head, "offer", &[])?,
        receipt
    );
    assert!(!source.exists());
    Ok(())
}

#[test]
fn verification_rejects_wrong_database_and_stale_snapshot() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("source"))?;
    let other = Repo::init(tmp.path().join("other"))?;
    let archive = tmp.path().join("archive");
    let digest = repo.backup(&archive)?.digest;
    assert!(other.verify_backup(&archive, &digest).is_err());
    repo.branch("later", &repo.tip("work")?.head)?;
    assert!(repo.verify_backup(&archive, &digest).is_err());
    Ok(())
}

#[test]
fn invalid_or_missing_archive_leaves_no_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("source"))?;
    let archive = tmp.path().join("archive");
    let destination = tmp.path().join("destination");
    let digest = repo.backup(&archive)?.digest;
    let reject = |expected: &str| {
        assert!(repo.verify_backup(&archive, expected).is_err());
        assert!(Repo::restore_backup(&archive, expected, &destination).is_err());
        assert!(!destination.exists());
    };
    let mut wrong = digest.clone();
    wrong.replace_range(0..1, if digest.starts_with('0') { "1" } else { "0" });
    reject(&wrong);
    let bytes = fs::read(&archive)?;
    fs::rename(&archive, tmp.path().join("intact"))?;
    fs::write(&archive, &bytes[..bytes.len() / 2])?;
    reject(&digest);
    fs::remove_file(&archive)?;
    reject(&digest);
    Ok(())
}

#[test]
fn destinations_must_be_new_and_not_symlinks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("source"))?;
    let archive = tmp.path().join("archive");
    let digest = repo.backup(&archive)?.digest;
    let bytes = fs::read(&archive)?;
    repo.branch("later", &repo.tip("work")?.head)?;
    assert!(repo.backup(&archive).is_err());
    assert_eq!(fs::read(&archive)?, bytes);
    let destination = tmp.path().join("destination");
    fs::create_dir(&destination)?;
    assert!(Repo::restore_backup(&archive, &digest, &destination).is_err());
    assert!(fs::read_dir(&destination)?.next().is_none());
    let link = tmp.path().join("link");
    let absent = tmp.path().join("absent");
    std::os::unix::fs::symlink(&absent, &link)?;
    assert!(repo.backup(&link).is_err());
    assert!(Repo::restore_backup(&archive, &digest, &link).is_err());
    assert_eq!(fs::read_link(link)?, absent);
    assert!(!absent.exists());
    Ok(())
}
