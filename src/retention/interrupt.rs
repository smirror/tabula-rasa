//! Kill the writer without unwinding or closing RocksDB. Only the parent owns
//! the temporary directory, including any unpublished restore stages.
use super::Scope;
use crate::{Change, File, Repo};
use anyhow::Result;
use std::{env, fs, path::Path, process::Command, thread, time::Duration};

fn writer() -> Result<()> {
    let digest = env::var("TABULA_P26_TEST_DIGEST")?;
    let archive = Path::new("archive");
    let proof = Path::new("proof");
    match env::var("TABULA_P26_TEST_STOP")?.as_str() {
        "restore" => {
            Repo::restore_backup(archive, &digest, proof)?;
        }
        "before" | "after" => {
            let token = env::var("TABULA_P26_TEST_TOKEN")?;
            Repo::open("terminal")?.reclaim_apply(archive, &digest, proof, &token)?;
        }
        _ => panic!("unexpected stop"),
    }
    panic!("writer missed interruption")
}

fn interrupt(root: &Path, stage: &str, digest: &str, token: &str) -> Result<()> {
    let output = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "retention::interrupt::interrupted_restore_and_reclaim_recover_atomically",
            "--nocapture",
        ])
        .current_dir(root)
        .env("TABULA_P26_TEST_STOP", stage)
        .env("TABULA_P26_TEST_DIGEST", digest)
        .env("TABULA_P26_TEST_TOKEN", token)
        .output()?;
    assert_eq!(output.status.code(), Some(86), "{stage}: {output:?}");
    Ok(())
}

#[test]
fn interrupted_restore_and_reclaim_recover_atomically() -> Result<()> {
    if env::var_os("TABULA_P26_TEST_STOP").is_some() {
        return writer();
    }
    let tmp = tempfile::tempdir()?;
    let root = &tmp.path().canonicalize()?;
    let terminal = root.join("terminal");
    let archive = root.join("archive");
    let proof = root.join("proof");
    let before = {
        let source = Repo::init(root.join("source"))?;
        let file = File::plain(b"recover me".to_vec());
        let tip = source.record_fast(
            "work",
            &source.tip("work")?,
            vec![Change::Put("a".into(), file.clone())],
            "seed",
            "seed",
            |_| Ok(file.clone()),
        )?;
        let repo = Repo::init_offline(&terminal)?;
        repo.pin_offline(&source, "pin", &tip.head, &Scope::Snapshot)?;
        repo.release_pin("pin", Some(1))?;
        repo.backup(&archive)?
    };
    let digest = &before.digest;
    for _ in 0..2 {
        interrupt(root, "restore", digest, "")?;
        assert_eq!(
            proof.symlink_metadata().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
    assert_eq!(Repo::restore_backup(&archive, digest, &proof)?, before);

    // The last protected Unix second is inclusive.
    thread::sleep(Duration::from_millis(2200));
    let plan = Repo::open(&terminal)?.reclaim_plan(&archive, digest, &proof)?;
    assert!(!plan.candidates.is_empty());
    assert_eq!(plan.candidates.len(), plan.objects_before);
    for _ in 0..2 {
        interrupt(root, "before", digest, &plan.token)?;
        let repo = Repo::open(&terminal)?;
        assert_eq!(repo.verify_backup(&archive, digest)?, before);
        assert_eq!(repo.holdings()?.generation, plan.generation);
    }

    interrupt(root, "after", digest, &plan.token)?;
    let post = root.join("post");
    let repo = Repo::open(&terminal)?;
    let holds = repo.holdings()?;
    assert_eq!(holds.generation, plan.generation + 1);
    assert!(holds.deadlines.is_empty());
    let after = repo.backup(&post)?;
    assert_eq!(after.epoch, before.epoch + 1);
    let receipt = repo.reclaim_apply(&archive, digest, &proof, &plan.token)?;
    assert!(receipt.replay);
    assert_eq!(receipt.token, plan.token);
    assert_eq!(receipt.generation, holds.generation);
    assert_eq!(receipt.removed, plan.candidates);
    assert_eq!(receipt.bytes, plan.bytes);
    assert_eq!(repo.verify_backup(&post, &after.digest)?, after);
    drop(repo);

    let recovered = root.join("recovered");
    assert_eq!(
        Repo::restore_backup(&post, &after.digest, &recovered)?,
        after
    );
    let recovered = Repo::open(&recovered)?;
    assert!(recovered.holdings()?.deadlines.is_empty());
    assert!(recovered.restore_pin("pin", &root.join("gone")).is_err());
    let original = Repo::open(&proof)?;
    assert_eq!(original.verify_backup(&archive, digest)?, before);
    original.restore_pin("pin", &root.join("saved"))?;
    assert_eq!(fs::read(root.join("saved/a"))?, b"recover me");
    Ok(())
}
