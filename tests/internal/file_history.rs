use anyhow::Result;
use tabula_rasa::{Change, File, Repo, Tip};

fn save(repo: &Repo, key: &str, text: &str) -> Result<Tip> {
    let file = File::plain(text.as_bytes().to_vec());
    let plan = repo.confirm("work", vec![Change::Put("x".into(), file.clone())])?;
    repo.record(&plan, &[], key, key, |_| Ok(file.clone()))
}

#[test]
fn failed_fetch_never_leaves_partial_metadata_or_treats_damage_as_a_delete() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let hub = Repo::init(tmp.path().join("hub"))?;
    let base = save(&hub, "base", "1")?;
    let tip = save(&hub, "next", "2")?;
    let local = Repo::init(tmp.path().join("local"))?;
    local.db.fail_after("objects", 1);

    assert!(local.fetch_history(&hub, &tip.head, "x", 2).is_err());
    assert_eq!(local.db.object_ids(None)?.len(), 2);
    local.fetch_history(&hub, &tip.head, "x", 2)?;
    let root = local.commit(&base.head)?.snapshot;
    assert_eq!(local.db.object(&root)?.unwrap().0, "node");
    local.db.replace_object(&root, "node", &[0xff])?;
    assert!(local.file_log(&tip.head, "x", 2).is_err());
    assert!(
        local
            .diff(&base.head, &tip.head, &["x".into()], false)
            .is_err()
    );
    assert!(local.fetch_history(&hub, &tip.head, "x", 2).is_err());
    Ok(())
}
