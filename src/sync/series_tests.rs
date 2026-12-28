use super::*;
use crate::{Change, File};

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
    let tx = hub.write()?;
    assert!(hub.validate_transformation(&event).is_err());
    tx.rollback()?;
    hub.audit_full(&split.head)
}
