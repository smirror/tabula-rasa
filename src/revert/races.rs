use crate::{Change, File, Repo};
use anyhow::Result;
use std::cell::RefCell;

thread_local! {
    static DURING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

fn race(action: impl FnOnce() + 'static) {
    DURING.with(|slot| assert!(slot.replace(Some(Box::new(action))).is_none()));
}

pub(super) fn during_plan() {
    if let Some(f) = DURING.take() {
        f();
    }
}

fn seed(path: &std::path::Path) -> Result<(Repo, Repo)> {
    let repo = Repo::init(path)?;
    repo.enable_cancellation()?;
    let file = File::plain(b"check".to_vec());
    let change = repo.record_fast(
        "work",
        &repo.tip("work")?,
        vec![Change::Put("a".into(), file.clone())],
        "first",
        "first",
        |_| Ok(file.clone()),
    )?;
    repo.submit("main", &change.head, "job", &[])?;
    let candidate = repo.batch("main", 1)?.candidate.unwrap();
    let proof = repo.verify(&candidate, &["a".into()], &["/usr/bin/true".into()])?;
    repo.adopt(&proof, "publish")?;
    let other = Repo::open(path)?;
    other.db.refuse_contention();
    Ok((repo, other))
}

#[test]
fn plan_rechecks_generation_epoch_stage_and_rewrites() -> Result<()> {
    for what in ["generation", "epoch", "stage", "rewrite"] {
        let tmp = tempfile::tempdir()?;
        let (repo, other) = seed(&tmp.path().join("db"))?;
        let head = repo.tip("main")?;
        race(move || {
            let tx = other.write().unwrap();
            match what {
                "generation" => {
                    other.advance("main", &head, &head.head).unwrap();
                }
                "epoch" => {
                    let id = other.put(crate::store::BLOB, b"temporary").unwrap();
                    assert!(other.db.remove_object(&id).unwrap());
                }
                "stage" => {
                    assert!(other.db.delete("adopted_stages", &["main", "job"]).unwrap());
                }
                _ => {
                    other.put(crate::history::REWRITE, b"invalid").unwrap();
                }
            }
            tx.commit().unwrap();
        });
        assert!(repo.revert("main", "job", "undo").is_err(), "{what}");
        DURING.with(|slot| assert!(slot.borrow().is_none()));
        assert!(repo.status("main", "undo")?.is_none());
        assert!(!repo.db.contains("inverse_intents", &["main", "undo"])?);
    }
    Ok(())
}

#[test]
fn another_writer_can_finish_the_same_request_or_withdraw_during_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let (repo, other) = seed(&path)?;
    race(move || {
        other.revert("main", "job", "undo").unwrap();
    });
    let queued = repo.revert("main", "job", "undo")?;
    DURING.with(|slot| assert!(slot.borrow().is_none()));
    assert_eq!(repo.status("main", "undo")?, Some(queued.clone()));
    let before = repo.tip("main")?;
    let id = repo.batch("main", 1)?.candidate.unwrap();
    let proof = repo.verify(&id, &[], &["/usr/bin/true".into()])?;
    let other = Repo::open(&path)?;
    other.db.refuse_contention();
    race(move || {
        other.withdraw("main", "undo").unwrap();
    });
    assert!(repo.adopt(&proof, "remove").is_err());
    DURING.with(|slot| assert!(slot.borrow().is_none()));
    assert_eq!(repo.tip("main")?, before);
    assert!(repo.status("main", "undo")?.unwrap().retired.is_some());
    assert!(repo.propose("main", &queued.submission.source).is_err());
    Ok(())
}

#[test]
fn ordinary_guard_cache_respects_legacy_guards_and_object_loss() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let (repo, other) = seed(&path)?;
    let head = repo.tip("main")?.head;
    let parent = repo.commit(&head)?.parents[0].clone();
    repo.revert("main", "job", "undo")?;
    repo.submit("main", &head, "warm", &[])?;
    let repo = Repo::open(&path)?;
    repo.take_stats();
    repo.submit("main", &head, "again", &[])?;
    assert_eq!(repo.take_stats().commit_reads, 0);
    other
        .db
        .insert("inverse_sources", &[&parent], &["main", "legacy"])?;
    assert!(repo.submit("main", &head, "blocked", &[]).is_err());
    assert!(repo.propose("main", &head).is_err());
    assert!(other.db.delete("inverse_sources", &[&parent])?);
    assert!(other.db.remove_object(&parent)?);
    assert!(repo.require_ordinary_source(&head).is_err());
    Ok(())
}

#[test]
fn fixed_guards_bind_clean_ancestry_to_commit_identity_and_epoch() -> Result<()> {
    use crate::store::COMMIT;

    let tmp = tempfile::tempdir()?;
    let (repo, other) = seed(&tmp.path().join("db"))?;
    let head = repo.tip("main")?.head;
    let inverse = repo.revert("main", "job", "undo")?.submission.source;
    repo.submit("main", &head, "warm", &[])?;
    let proof = || {
        repo.db
            .required::<(i64, String)>("inverse_checked", &[&head])
    };
    let (epoch, stamp) = proof()?;
    assert_eq!(epoch, repo.epoch()?);

    // Changing just the parent creates a different object, not a new edge on head.
    let original = other.get(COMMIT, &head)?;
    let mut changed = other.commit(&head)?;
    changed.parents = vec![inverse];
    let bytes = serde_json::to_vec(&changed)?;
    let alias = other.put(COMMIT, &bytes)?;
    assert_ne!(alias, head);
    assert_eq!(other.epoch()?, epoch);
    repo.require_ordinary_source(&head)?;
    let err = repo.require_ordinary_source(&alias).unwrap_err();
    assert!(err.to_string().contains("inverse source"), "{err:#}");

    // Only a destructive test mutation can put those bytes under the old ID.
    other.db.replace_object(&head, COMMIT, &bytes)?;
    assert!(other.epoch()? > epoch);
    let err = repo.require_ordinary_source(&head).unwrap_err();
    assert!(err.to_string().contains("corrupt commit"), "{err:#}");
    other.db.replace_object(&head, COMMIT, &original)?;
    repo.submit("main", &head, "revalidated", &[])?;
    assert_eq!(proof()?, (repo.epoch()?, stamp));
    Ok(())
}

#[test]
fn logical_restore_rebuilds_clean_guard_without_blessing_amend_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, _) = seed(&tmp.path().join("db"))?;
    let head = repo.tip("main")?.head;
    let inverse = repo.revert("main", "job", "undo")?.submission.source;
    repo.submit("main", &head, "warm", &[])?;
    assert!(repo.db.contains("inverse_checked", &[&head])?);
    let mut aliases = Vec::new();
    for (task, old, draft) in [
        ("old", &inverse, None),
        ("draft", &head, Some(inverse.clone())),
    ] {
        let tip = repo.branch(task, old)?;
        let edit = crate::Edit::Amend {
            message: "alias".into(),
            draft,
        };
        let alias = repo.rewrite(task, &tip, task, edit)?.head;
        assert!(!repo.commit(&alias)?.parents.contains(&inverse));
        aliases.push((task, alias));
    }

    let archive = tmp.path().join("backup");
    let restored = tmp.path().join("restored");
    let report = repo.backup(&archive)?;
    Repo::restore_backup(&archive, &report.digest, &restored)?;
    let restored = Repo::open(restored)?;
    assert!(restored.db.contains("inverse_sources", &[&inverse])?);
    assert!(!restored.db.contains("inverse_checked", &[&head])?);
    restored.submit("main", &head, "rebuild", &[])?;
    assert!(restored.db.contains("inverse_checked", &[&head])?);
    for (task, alias) in aliases {
        let err = restored.submit("main", &alias, task, &[]).unwrap_err();
        assert!(
            err.to_string().contains("inverse source"),
            "{task}: {err:#}"
        );
        assert!(restored.status("main", task)?.is_none());
        assert!(!restored.db.contains("inverse_checked", &[&alias])?);
    }
    Ok(())
}
