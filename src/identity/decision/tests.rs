use crate::{Change, Edit, File, Id, Repo, Tip, store::NODE};
use anyhow::Result;

fn put(path: &str, byte: u8) -> Change<Vec<u8>> {
    Change::Put(path.into(), File::plain(vec![byte]))
}

fn record(r: &Repo, task: &str, key: &str, change: Change<Vec<u8>>) -> Result<Tip> {
    r.record_fast(task, &r.tip(task)?, vec![change.clone()], key, key, |_| {
        let Change::Put(_, file) = &change else {
            unreachable!()
        };
        Ok(file.clone())
    })
}

fn compare(r: &Repo, head: &str, path: &str) -> Result<Id> {
    let full = r.file_identity(head, path)?;
    assert_eq!(r.decision_file_id(head, path)?, full.file_id);
    Ok(full.file_id)
}

#[test]
fn restart_and_extension_stop_at_a_proven_parent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("repo");
    let r = Repo::init(&db)?;
    let mut tip = record(&r, "work", "create", put("a", 0))?;
    for i in 1..10 {
        tip = record(&r, "work", &format!("edit-{i}"), put("a", i))?;
    }
    let id = compare(&r, &tip.head, "a")?;
    drop(r);
    let r = Repo::open(&db)?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&tip.head, "a")?, id);
    assert_eq!(r.take_stats().commit_reads, 0);
    let next = record(&r, "work", "other", put("b", 1))?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&next.head, "a")?, id);
    assert_eq!(r.take_stats().commit_reads, 2);
    assert_eq!(r.file_identity(&next.head, "a")?.lineage.len(), 11);
    assert_ne!(compare(&r, &next.head, "b")?, id);
    r.db.execute("UPDATE object_bound SET n=65537", [])?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&next.head, "a")?, id);
    assert!(r.take_stats().commit_reads >= 11);
    Ok(())
}

#[test]
fn misplaced_proof_cannot_revive_an_earlier_incarnation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("repo");
    let r = Repo::init(&db)?;
    let old = record(&r, "work", "first", put("a", 1))?.head;
    let original = compare(&r, &old, "a")?;
    record(&r, "work", "delete", Change::Delete("a".into()))?;
    let new = record(&r, "work", "second", put("a", 1))?.head;
    let current = compare(&r, &new, "a")?;
    assert_ne!(original, current);
    assert_eq!(r.db.execute(
        "UPDATE decision_file_v2 SET (file_id,birth,bytes,binding) =
        (SELECT file_id,birth,bytes,binding FROM decision_file_v2 WHERE version=?1 AND path='a')
        WHERE version=?2 AND path='a' AND epoch=(SELECT epoch FROM decision_file_v2 WHERE version=?1 AND path='a')",
        [&old, &new],
    )?, 1);
    drop(r);
    let r = Repo::open(&db)?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&new, "a")?, current);
    assert!(r.take_stats().commit_reads > 0);
    let next = record(&r, "work", "elsewhere", put("b", 2))?.head;
    assert_eq!(compare(&r, &next, "a")?, current);
    Ok(())
}

#[test]
fn old_unbound_proofs_are_not_upgraded_on_reopen() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("repo");
    let r = Repo::init(&path)?;
    let old = record(&r, "work", "first", put("a", 1))?.head;
    let former = r.file_identity(&old, "a")?.file_id;
    record(&r, "work", "remove", Change::Delete("a".into()))?;
    let new = record(&r, "work", "second", put("a", 1))?.head;
    let current = r.file_identity(&new, "a")?.file_id;
    assert_ne!(current, former);
    r.db.execute_batch(
        "CREATE TABLE decision_file_v1(
            version TEXT NOT NULL, path TEXT NOT NULL, epoch INTEGER NOT NULL,
            file_id TEXT NOT NULL, birth TEXT NOT NULL, bytes INTEGER NOT NULL,
            PRIMARY KEY(version,path)) WITHOUT ROWID;",
    )?;
    r.db.execute(
        "INSERT INTO decision_file_v1 VALUES(?,'a',?,?,?,1024)",
        rusqlite::params![new, r.epoch()?, former, old],
    )?;
    drop(r);
    let r = Repo::open(&path)?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&new, "a")?, current);
    assert!(r.take_stats().commit_reads > 0);
    r.take_stats();
    assert_eq!(r.decision_file_id(&new, "a")?, current);
    assert_eq!(r.take_stats().commit_reads, 0);
    let retained: String =
        r.db.query_row("SELECT file_id FROM decision_file_v1", [], |row| row.get(0))?;
    assert_eq!(retained, former);
    Ok(())
}

#[test]
fn replacement_by_rowid_cannot_preserve_cached_identity() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let first = record(&r, "work", "create", put("a", 0))?;
    let head = record(&r, "work", "edit", put("a", 1))?.head;
    let old = r.commit(&first.head)?.snapshot;
    r.require_complete(&head)?;
    compare(&r, &head, "a")?;
    let before = r.epoch()?;
    r.db.execute_batch("PRAGMA recursive_triggers=OFF;")?;
    assert_eq!(
        r.db.execute(
            "INSERT OR REPLACE INTO objects(rowid,id,kind,data)
         SELECT rowid,'new-id','blob',x'00' FROM objects WHERE id=?",
            [&old],
        )?,
        1
    );
    assert!(r.epoch()? > before);
    assert!(r.decision_file_id(&head, "a").is_err());
    assert!(r.file_identity(&head, "a").is_err());
    assert!(r.require_complete(&head).is_err());
    Ok(())
}

#[test]
fn ancestor_loss_restore_and_corruption_invalidate_even_the_same_head() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let first = record(&r, "work", "create", put("a", 0))?;
    let head = record(&r, "work", "edit", put("a", 1))?.head;
    let old = r.commit(&first.head)?.snapshot;
    let data = r.get(NODE, &old)?;
    let id = compare(&r, &head, "a")?;
    let tx = r.db.unchecked_transaction()?;
    let epoch = r.epoch()?;
    let (proof, _) = r.ordinary_id(&head, "a", epoch)?.unwrap();
    tx.commit()?;
    r.db.execute("DELETE FROM objects WHERE id=?", [&old])?;
    let missing = r.decision_file_id(&head, "a").unwrap_err();
    assert!(missing.is::<crate::gap::Missing>());
    assert_eq!(
        format!("{missing:#}"),
        format!("{:#}", r.file_identity(&head, "a").unwrap_err())
    );
    assert_eq!(r.put(NODE, &data)?, old);
    assert!(r.publish_file_id(&head, "a", epoch, &proof).is_err());
    assert!(r.db.is_autocommit());
    r.take_stats();
    assert_eq!(r.decision_file_id(&head, "a")?, id);
    assert!(r.take_stats().commit_reads > 0);
    r.db.execute("UPDATE objects SET data=x'00' WHERE id=?", [&old])?;
    assert!(r.file_identity(&head, "a").is_err());
    assert!(r.decision_file_id(&head, "a").is_err());
    assert!(r.db.is_autocommit());
    Ok(())
}

#[test]
fn nested_lookup_cannot_publish_or_end_the_callers_transaction() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let head = record(&r, "work", "create", put("a", 0))?.head;
    let id = compare(&r, &head, "a")?;
    let tx = r.write()?;
    tx.execute("DELETE FROM objects WHERE id=?", [&head])?;
    assert!(r.file_identity(&head, "a").is_err());
    assert!(r.decision_file_id(&head, "a").is_err());
    assert!(!r.db.is_autocommit());
    tx.rollback()?;
    assert_eq!(compare(&r, &head, "a")?, id);
    Ok(())
}

#[test]
fn merges_recreation_moves_and_sparse_intents_match_full_trace() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let base = record(&r, "work", "create", put("a", 1))?;
    let original = compare(&r, &base.head, "a")?;
    r.branch("other", &base.head)?;
    let left = record(&r, "work", "left", put("x", 2))?;
    let right = record(&r, "other", "right", put("y", 3))?;
    let merge = r.merge_commit("work", &left.head, &right.head, &Default::default())?;
    assert_eq!(compare(&r, &merge, "a")?, original);
    r.take_stats();
    assert_eq!(r.decision_file_id(&merge, "a")?, original);
    assert_eq!(r.take_stats().commit_reads, 0);
    record(&r, "work", "delete", Change::Delete("a".into()))?;
    let new = record(&r, "work", "again", put("a", 1))?;
    let replacement = compare(&r, &new.head, "a")?;
    assert_ne!(replacement, original);
    let merge = r.merge_commit("work", &new.head, &right.head, &Default::default())?;
    assert_eq!(compare(&r, &merge, "a")?, replacement);
    let moved = record(&r, "work", "move", Change::Rename("a".into(), "b".into()))?;
    assert_eq!(compare(&r, &moved.head, "b")?, replacement);
    let rewritten = r.rewrite(
        "work",
        &moved,
        "rewrite",
        Edit::Amend {
            message: "reword".into(),
            draft: None,
        },
    )?;
    let sparse = Repo::init(tmp.path().join("sparse"))?;
    sparse.fetch_identity(&r, &rewritten.head, "b")?;
    assert_eq!(compare(&sparse, &rewritten.head, "b")?, replacement);
    let epoch = sparse.epoch()?;
    sparse.db.execute("DELETE FROM identity_intents", [])?;
    assert_eq!(sparse.epoch()?, epoch);
    assert!(sparse.file_identity(&rewritten.head, "b").is_err());
    assert!(sparse.decision_file_id(&rewritten.head, "b").is_err());
    Ok(())
}
