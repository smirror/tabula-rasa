//! Immutable remote receipts live in the same transaction as the new task.
use crate::{Repo, Tip, check_path, hub::short};
use anyhow::{Context, Result, ensure};

type Pin = (String, String, String, i64);

impl Repo {
    /// A pinned label stays bound even if its profile is lost and recreated.
    pub fn check_remote_peer(&self, label: &str, peer: &str) -> Result<()> {
        short(label)?;
        for (_, (name, pinned, _, _)) in self.db.scan::<Pin>("remote_pins", &[])? {
            ensure!(
                name != label || pinned == peer,
                "label pinned to a different server leaf"
            );
        }
        Ok(())
    }

    /// Preflight before fetching. The transactional insert checks again.
    pub fn ensure_new_task(&self, task: &str) -> Result<()> {
        check_path(task)?;
        ensure!(!self.db.contains("refs", &[task])?, "task already exists");
        Ok(())
    }

    pub fn pin_remote(&self, label: &str, task: &str, peer: &str, tip: &Tip) -> Result<()> {
        check_path(task)?;
        let tx = self.write()?;
        self.commit(&tip.head)?;
        self.check_remote_peer(label, peer)?;
        self.db.insert(
            "refs",
            &[task],
            &Tip {
                head: tip.head.clone(),
                generation: 0,
            },
        )?;
        self.db.insert(
            "remote_pins",
            &[task],
            &(label, peer, &tip.head, tip.generation),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remote_pin(&self, label: &str, task: &str) -> Result<(String, Tip)> {
        short(label)?;
        check_path(task)?;
        let (_, peer, head, generation) = self
            .db
            .get::<Pin>("remote_pins", &[task])?
            .filter(|(name, ..)| name == label)
            .context("no pin for that connection and task")?;
        Ok((peer, Tip { head, generation }))
    }
}

#[test]
fn pin_and_task_are_published_together() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("local");
    let repo = Repo::init(&path)?;
    let mut remote = repo.tip("main")?;
    remote.generation = 7;
    repo.db.fail_next("remote_pins");
    assert!(repo.pin_remote("hub", "job", "peer", &remote).is_err());
    repo.ensure_new_task("job")?;
    assert!(repo.remote_pin("hub", "job").is_err());
    repo.pin_remote("hub", "job", "peer", &remote)?;
    drop(repo);
    let repo = Repo::open(path)?;
    assert_eq!(repo.tip("job")?.generation, 0);
    assert_eq!(repo.remote_pin("hub", "job")?, ("peer".into(), remote));
    assert!(repo.remote_pin("other", "job").is_err());
    assert!(repo.check_remote_peer("hub", "other").is_err());
    Ok(())
}
