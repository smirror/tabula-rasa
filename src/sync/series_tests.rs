use super::*;
use crate::{Change, File};

pub(super) fn stop(stage: &str) {
    if std::env::var("P9_SERIES_STOP").as_deref() == Ok(stage) {
        std::process::exit(84)
    }
}

#[test]
fn compatibility_series_requires_lossless_encoding() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let base = r.tip("work")?.head;
    let mut child = r.commit(&base)?;
    child.parents = vec![base.clone()];
    child.operation = "legacy".into();
    let raw = serde_json::to_vec_pretty(&child)?;
    let head = r.put(COMMIT, &raw)?;
    let error = r.describe_series(&base, &head).err().expect("lossy series");
    assert_eq!(
        crate::classify_error(&error),
        crate::ErrorCode::UnsupportedFormat
    );
    let mut bytes = Vec::new();
    r.send(&head, &mut bytes)?;
    let target = Repo::init(tmp.path().join("target"))?;
    assert_eq!(target.receive(&bytes[..], "legacy")?, head);
    assert_eq!(target.get(COMMIT, &head)?, raw);
    Ok(())
}

#[test]
fn interrupted_push_keeps_only_verified_bodies_and_releases_writer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = Repo::init(tmp.path().join("source"))?;
    let path = tmp.path().join("hub");
    let hub = Repo::init(&path)?;
    let other = Repo::open(&path)?;
    other.db.refuse_contention();
    let base = source.tip("work")?.head;
    let files = (0..8)
        .map(|i| {
            let name = format!("file{i}");
            Change::Put(name.clone(), File::plain(name.into_bytes()))
        })
        .collect();
    let plan = source.confirm("work", files)?;
    let head = source
        .record(&plan, &[], "edit", "eight", |p| {
            Ok(File::plain(p.as_bytes().to_vec()))
        })?
        .head;
    let mut calls = 0;
    let result = hub.receive_series(
        Delivery {
            sender: &source.actor,
            base: &base,
            head: &head,
            request: "push",
            max_blobs: None,
        },
        || source.describe_series(&base, &head),
        |id| {
            other.write()?.commit()?;
            calls += 1;
            ensure!(calls != 6, "interrupted");
            source.get(BLOB, id)
        },
    );
    assert_eq!(result.unwrap_err().root_cause().to_string(), "interrupted");
    assert!(hub.commit(&head).is_err());
    drop(other);
    drop(hub);
    let hub = Repo::open(&path)?;
    let retry = hub.sync_since(&source, &base, &head, "push", None)?;
    assert!(retry.complete && !retry.replay);
    assert_eq!(retry.blobs, 3);
    hub.audit_full(&head)?;
    Ok(())
}

#[test]
fn admission_crash_and_lost_response() -> Result<()> {
    if let Some(root) = std::env::var_os("P9_SERIES_CHILD") {
        let root = std::path::Path::new(&root);
        let sender = Repo::open(root.join("sender"))?;
        let hub = Repo::open(root.join("hub"))?;
        hub.sync_since(
            &sender,
            &hub.tip("work")?.head,
            &sender.tip("job")?.head,
            "pull",
            None,
        )?;
        panic!("did not stop")
    }
    for stage in ["before", "after"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let hub = Repo::init(root.join("hub"))?;
        let sender = Repo::init(root.join("sender"))?;
        let file = File::plain(vec![9]);
        let plan = hub.confirm("work", vec![Change::Put("private".into(), file.clone())])?;
        let base = hub.record(&plan, &[], "seed", "seed", |_| Ok(file.clone()))?;
        sender.fetch_paths(&hub, &base.head, &["x".into()])?;
        sender.branch("job", &base.head)?;
        let file = File::plain(vec![11]);
        let plan = sender.confirm("job", vec![Change::Put("x".into(), file.clone())])?;
        let head = sender.record(&plan, &[], "one", "one", |_| Ok(file.clone()))?;
        drop(sender);
        drop(hub);
        let rc = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "sync::series::tests::admission_crash_and_lost_response",
            ])
            .env("P9_SERIES_CHILD", root)
            .env("P9_SERIES_STOP", stage)
            .status()?;
        assert_eq!(rc.code(), Some(84));
        let hub = Repo::open(root.join("hub"))?;
        let sender = Repo::open(root.join("sender"))?;
        assert_eq!(hub.commit(&head.head).is_ok(), stage == "after");
        assert!(hub.status("main", "pull")?.is_none());
        let report = hub.sync_since(&sender, &base.head, &head.head, "pull", None)?;
        assert!(report.complete && report.blobs == 0);
        assert_eq!(report.replay, stage == "after");
        hub.audit_full(&head.head)?;
    }
    Ok(())
}

#[test]
fn series_limit_counts_steps_edits_and_distinct_outputs_on_each_side() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut sender = Repo::init(tmp.path().join("sender"))?;
    let base = sender.tip("work")?.head;
    let file = File::plain(vec![11]);
    let changes = ["x", "y"].map(|path| Change::Put(path.into(), file.clone()));
    let plan = sender.confirm("work", changes.into())?;
    let tip = sender.record(&plan, &[], "both", "both", |_| Ok(file.clone()))?;
    let head = sender
        .rewrite(
            "work",
            &tip,
            "split",
            Edit::Split {
                first: vec!["x".into()],
            },
        )?
        .head;
    let blob = sender.index(&head)?["x"].data.clone();
    // Original plus two split commits, one edit, one body shared by both paths.
    let default_limit = sender.transfer_limit;
    for cap_sender in [true, false] {
        for limit in [4, 5, 6] {
            let mut hub = Repo::init(tmp.path().join(format!("hub-{cap_sender}-{limit}")))?;
            sender.transfer_limit = if cap_sender { limit } else { default_limit };
            if !cap_sender {
                hub.transfer_limit = limit;
            }
            let result = hub.sync_since(&sender, &base, &head, "fetch", Some(1));
            if limit < 5 {
                let err = result.unwrap_err();
                assert!(format!("{err:#}").contains("too many objects in series"));
                assert!(!hub.db.contains("objects", &[&blob])?);
                assert!(hub.commit(&head).is_err());
            } else {
                let report = result?;
                assert!(report.complete);
                assert_eq!((report.commits, report.edits, report.blobs), (3, 1, 1));
            }
        }
    }
    Ok(())
}

#[test]
fn delivery_rejects_an_unrelated_branch_before_fetching_bodies() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let source = Repo::init(tmp.path().join("source"))?;
    let base = source.tip("work")?.head;
    let make_branch = |name: &str| -> Result<Id> {
        source.branch(name, &base)?;
        let file = File::plain(name.as_bytes().to_vec());
        let plan = source.confirm(name, vec![Change::Put(name.into(), file.clone())])?;
        Ok(source
            .record(&plan, &[], name, name, |_| Ok(file.clone()))?
            .head)
    };
    let head = make_branch("job")?;
    let other = make_branch("other")?;
    let mut combined = source.describe_series(&base, &head)?;
    combined
        .steps
        .extend(source.describe_series(&base, &other)?.steps);
    let error = hub
        .receive_series(
            Delivery {
                sender: &source.actor,
                base: &base,
                head: &head,
                request: "fetch",
                max_blobs: None,
            },
            || Ok(combined),
            |_| panic!("membership must be checked before reading content"),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("unrelated branch or rewrite"),
        "{error:#}"
    );
    assert!(hub.commit(&head).is_err() && hub.commit(&other).is_err());
    assert!(
        hub.sync_since(&source, &base, &head, "fetch", None)?
            .complete
    );
    assert!(hub.commit(&other).is_err());
    Ok(())
}

#[test]
fn forged_path_declarations_or_moves_do_not_install_history() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let sender = Repo::init(tmp.path().join("sender"))?;
    let put = |repo: &Repo, task: &str, request: &str, paths: &[&str]| {
        let file = File::plain(request.as_bytes().to_vec());
        let plan = repo.confirm(
            task,
            paths
                .iter()
                .map(|p| Change::Put(p.to_string(), file.clone()))
                .collect(),
        )?;
        repo.record(&plan, &[], request, request, |_| Ok(file.clone()))
    };
    let base = put(&hub, "work", "seed", &["x", "y", "other"])?.head;
    sender.fetch_paths(&hub, &base, &["x".into(), "y".into()])?;
    sender.branch("job", &base)?;
    let head = put(&sender, "job", "both", &["x", "y"])?.head;
    let mut forged = sender.commit(&head)?;
    forged.renames = Some(vec![("x".into(), "y".into())]);
    let bad = sender.put_json(COMMIT, &forged)?;
    let err = hub
        .sync_since(&sender, &base, &bad, "pull", None)
        .unwrap_err();
    assert!(err.to_string().contains("invalid move"));
    assert!(hub.commit(&bad).is_err());
    for (omit, reason) in [(false, "wrong previous"), (true, "incorrect inherited")] {
        let mut series = sender.describe_series(&base, &head)?;
        let step = series.steps.get_mut(&head).unwrap();
        step.before.remove("x");
        if omit {
            step.after.remove("x");
        }
        let err = hub
            .admit_series(&series, hub.epoch()?, &sender.actor, "pull", &base, &head)
            .unwrap_err();
        assert!(err.to_string().contains(reason), "{err:#}");
        assert!(hub.commit(&head).is_err());
    }
    // A split's first output is not free to move paths to the wrong part.
    let tip = sender.tip("job")?;
    let split = sender.rewrite(
        "job",
        &tip,
        "split",
        Edit::Split {
            first: vec!["x".into()],
        },
    )?;
    hub.sync_since(&sender, &base, &split.head, "valid", None)?;
    let mut event = hub.successors(&head)?.pop().unwrap();
    event.edit = Edit::Split {
        first: vec!["y".into()],
    };
    // Give every altered object its real address. The structural checks
    // (parents, intent, message, final tree) alone would accept the forgery.
    // Exercise the full-transfer validation on an independent complete
    // fixture, not by backfilling the sparse terminal.
    let path = tmp.path().join("forgery");
    hub.archive_local(&split.head, &path)?;
    let sender = Repo::open(path)?;
    // A P8 store can contain a structurally certified but false move.
    // Use an archive without rewrite events so its commit cache is eligible.
    let prior = tmp.path().join("p8");
    hub.archive_local(&head, &prior)?;
    let old = Repo::open(&prior)?;
    let invalid_move = old.put_json(COMMIT, &forged)?;
    old.db.insert(
        "certified",
        &[&invalid_move],
        &(COMMIT, old.epoch()?, Some("")),
    )?;
    drop(old);
    let old = Repo::open(&prior)?;
    assert!(old.submit("main", &invalid_move, "bad-move", &[]).is_err());
    assert!(old.status("main", "bad-move")?.is_none());
    assert!(old.audit_full(&invalid_move).is_err());
    let invalid_move = sender.put_json(COMMIT, &forged)?;
    assert!(
        sender
            .audit_full(&invalid_move)
            .unwrap_err()
            .to_string()
            .contains("invalid move")
    );
    assert!(sender.send(&invalid_move, Vec::new()).is_err());
    let mut first = sender.commit(&event.new[0])?;
    let mut second = sender.commit(&event.new[1])?;
    first.origin = Origin::Rewrite(event.intent()?);
    second.origin = first.origin.clone();
    event.new[0] = sender.put_json(COMMIT, &first)?;
    second.parents[0] = event.new[0].clone();
    event.new[1] = sender.put_json(COMMIT, &second)?;
    event.result.head = event.new[1].clone();
    for id in sender.db.object_ids(Some(REWRITE))? {
        sender.db.remove_object(&id)?;
    }
    sender.put_json(REWRITE, &event)?;
    let bad = &event.result.head;
    let other = Repo::init(tmp.path().join("other"))?;
    other.sync_from(&hub, &base, "seed", None)?;
    let rejected = other
        .sync_since(&sender, &base, bad, "bad", None)
        .unwrap_err();
    assert!(
        rejected.to_string().contains("incorrect split"),
        "{rejected:#}"
    );
    assert!(other.commit(bad).is_err());
    assert!(
        sender
            .audit_full(bad)
            .unwrap_err()
            .to_string()
            .contains("incorrect split")
    );
    assert!(other.sync_from(&sender, bad, "full", None).is_err());
    assert!(sender.send(bad, Vec::new()).is_err());
    assert!(other.successors(&head)?.is_empty());
    hub.audit_full(&split.head)
}
