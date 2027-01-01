use super::*;
use crate::{Change, File};
use std::{env, path::Path, process::Command};

fn interrupt(path: &Path, test: &str, stage: &str, proof: &str) -> Result<Repo> {
    let rc = Command::new(env::current_exe()?)
        .arg("--exact")
        .arg(format!("queue::recovery::{test}"))
        .env("TABULA_QUEUE_DB", path)
        .env("TABULA_QUEUE_STOP", stage)
        .env("TABULA_QUEUE_PROOF", proof)
        .status()?;
    assert_eq!(rc.code(), Some(82), "{stage}");
    Repo::open(path)
}

fn indexed(r: &Repo, request: &str, pending: bool) -> Result<()> {
    let key = ["main", request];
    let index = r.db.get::<i64>("pending_submissions", &key)?;
    assert_eq!(index.is_some(), pending, "{request}");
    if let Some(seq) = index {
        assert_eq!(r.db.required::<Receipt>("submissions", &key)?.2, seq);
    }
    Ok(())
}

#[test]
fn replacement_survives_exit() -> Result<()> {
    let replacement = |r: &Repo| Submission::new(&r.tip("work")?.head, "new", &[]);
    if let Some(path) = env::var_os("TABULA_QUEUE_DB") {
        let r = Repo::open(path)?;
        r.replace("main", "old", &replacement(&r)?)?;
        panic!("stop did not fire");
    }
    for stage in ["before-retire", "after-retire"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("repo");
        let r = Repo::init(&path)?;
        r.enable_cancellation()?;
        let tip = r.tip("main")?;
        let next = replacement(&r)?;
        let old = r.submit("main", &next.source, "old", &[])?;
        let mut retired = old.clone();
        retired.retired = Some(Retirement::Replaced {
            request: "new".into(),
        });
        let new = SubmissionStatus {
            submission: next.clone(),
            ..old.clone()
        };
        drop(r);

        let r = interrupt(&path, "replacement_survives_exit", stage, "")?;
        let committed = stage == "after-retire";
        assert_eq!(r.tip("main")?, tip);
        assert_eq!(
            r.status("main", "old")?.unwrap(),
            if committed { retired.clone() } else { old }
        );
        assert_eq!(r.status("main", "new")?, committed.then_some(new.clone()));
        indexed(&r, "old", !committed)?;
        indexed(&r, "new", committed)?;
        assert_eq!(r.replace("main", "old", &next)?, retired);
        assert_eq!(r.replace("main", "old", &next)?, retired);
        assert_eq!(r.status("main", "new")?, Some(new));
        indexed(&r, "old", false)?;
        indexed(&r, "new", true)?;
        assert_eq!(r.batch("main", 2)?.included, ["new"]);
        assert_eq!(r.tip("main")?, tip);
    }
    Ok(())
}

#[test]
fn publication_evidence_and_inverse_survive_exit() -> Result<()> {
    if let Some(path) = env::var_os("TABULA_QUEUE_DB") {
        let r = Repo::open(path)?;
        if env::var("TABULA_QUEUE_STOP")?.ends_with("adopt") {
            r.adopt(&env::var("TABULA_QUEUE_PROOF")?, "publish")?;
        } else {
            r.revert("main", "entry", "undo")?;
        }
        panic!("stop did not fire");
    }
    for stage in [
        "before-adopt",
        "after-adopt",
        "before-inverse",
        "after-inverse",
    ] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("repo");
        let r = Repo::init(&path)?;
        r.enable_cancellation()?;
        let base = r.tip("main")?;
        let file = File::plain(b"ok".to_vec());
        let source = r.record_fast(
            "work",
            &r.tip("work")?,
            vec![Change::Put("check".into(), file.clone())],
            "edit",
            "edit",
            |_| Ok(file.clone()),
        )?;
        let entry = r.submit("main", &source.head, "entry", &[])?;
        let candidate = r.batch("main", 1)?.candidate.unwrap();
        let proof = r.verify(&candidate, &["check".into()], &["/usr/bin/true".into()])?;
        let published = Tip {
            head: r.candidate(&candidate)?.head,
            generation: base.generation + 1,
        };
        if stage.ends_with("inverse") {
            assert_eq!(r.adopt(&proof, "publish")?, published);
        }
        drop(r);

        let r = interrupt(
            &path,
            "publication_evidence_and_inverse_survive_exit",
            stage,
            &proof,
        )?;
        let adopted = stage != "before-adopt";
        assert_eq!(
            r.tip("main")?,
            if adopted { published.clone() } else { base }
        );
        assert_eq!(
            r.db.contains("adopted_stages", &["main", "entry"])?,
            adopted
        );
        let mut expected = entry;
        expected.adopted = adopted.then_some(published.clone());
        assert_eq!(r.status("main", "entry")?, Some(expected));
        indexed(&r, "entry", !adopted)?;

        let queued = stage == "after-inverse";
        let recovered = r.status("main", "undo")?;
        assert_eq!(recovered.is_some(), queued);
        assert_eq!(r.db.contains("inverse_intents", &["main", "undo"])?, queued);
        indexed(&r, "undo", queued)?;
        assert_eq!(r.adopt(&proof, "publish")?, published);
        let undo = r.revert("main", "entry", "undo")?;
        assert!(undo.is_pending());
        if let Some(saved) = recovered {
            assert_eq!(saved, undo);
        }
        assert_eq!(r.revert("main", "entry", "undo")?, undo);
        assert_eq!(r.db.required::<i64>("meta", &["submission_seq"])?, 2);
        indexed(&r, "undo", true)?;
        assert_eq!(r.batch("main", 2)?.included, ["undo"]);
        assert_eq!(r.tip("main")?, published);
    }
    Ok(())
}
