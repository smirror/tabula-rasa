use anyhow::Result;
use std::io::Cursor;
use tabula_rasa::{Change::Put, File, Repo};

#[test]
fn reject_bad_formats_and_oversize_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let repo = Repo::init(&db)?;
    let tip = repo.tip("work")?;
    for header in [b"TABULA02\xff\xff\xff\xff", b"TABULA99\x00\x00\x00\x00"] {
        assert!(repo.receive(Cursor::new(header), "bad").is_err());
    }
    let f = File::plain(vec![0; 16 * 1024 * 1024 + 1]);
    assert!(repo.confirm("work", vec![Put("large".into(), f)]).is_err());
    assert!(
        repo.confirm("work", vec![Put("a".repeat(241), File::plain(vec![]))])
            .is_err()
    );
    assert_eq!(repo.tip("work")?, tip);
    // A valid RocksDB with incompatible repository metadata must not open.
    repo.db.put("meta", &["actor"], &999)?;
    drop(repo);
    assert!(Repo::open(&db).is_err());
    Ok(())
}
