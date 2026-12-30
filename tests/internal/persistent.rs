use anyhow::Result;
use tabula_rasa::{Change::Put, File, Repo};

#[test]
fn corruption_and_incomplete_index_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("db");
    let repo = Repo::init(&db)?;
    let file = File::plain(vec![3]);
    let edit = Put("x".into(), file.clone());
    let p = repo.confirm("work", vec![edit.clone()])?;
    let t = repo.record(&p, &[], "r", "", |_| Ok(file.clone()))?;
    let blob = &repo.index(&t.head)?["x"].data;
    repo.db.replace_object(blob, "blob", &[0])?;

    assert!(repo.read(&t.head, "x").is_err());
    assert!(repo.db.remove_object(&repo.commit(&t.head)?.snapshot)?);
    assert!(repo.confirm("work", vec![edit]).is_err());
    assert_eq!(repo.tip("work")?, t);
    Ok(())
}
