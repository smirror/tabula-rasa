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
    r.db.put("meta", &["bound"], &65537)?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&next.head, "a")?, id);
    assert_eq!(r.take_stats().commit_reads, 0);
    let next = record(&r, "work", "large", put("a", 12))?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&next.head, "a")?, id);
    assert_eq!(r.take_stats().commit_reads, 2);
    r.take_stats();
    assert_eq!(
        Repo::with_full_file_ids(|| r.decision_file_id(&next.head, "a"))?,
        id
    );
    assert!(r.take_stats().commit_reads >= 12);
    Ok(())
}

#[test]
fn trace_limit_counts_cached_ancestry_and_preserves_missing_order() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let first = record(&r, "work", "first", put("a", 1))?.head;
    let second = record(&r, "work", "second", put("a", 2))?.head;
    let third = record(&r, "work", "third", put("a", 3))?.head;
    let head = record(&r, "work", "fourth", put("a", 4))?.head;
    r.db.put("meta", &["bound"], &65537)?;
    let id = r.file_identity(&head, "a")?.file_id;
    let check_error = |limit| {
        let expected = super::Walk {
            graph_limit: Some(limit),
            ..Default::default()
        }
        .trace(&r, &head, "a")
        .unwrap_err();
        let actual = r
            .decision_file_id_with_limit(&head, "a", limit)
            .unwrap_err();
        assert_eq!(format!("{actual:#}"), format!("{expected:#}"));
        actual
    };
    assert_eq!(check_error(3).to_string(), "identity graph too large");
    // Exactly three cursors fit, but extending that proof by one does not.
    assert_eq!(r.decision_file_id_with_limit(&third, "a", 3)?, id);
    assert!(r.db.contains("decision_file_v2", &[&third, "a"])?);
    assert_eq!(check_error(3).to_string(), "identity graph too large");
    assert!(!r.db.contains("decision_file_v2", &[&head, "a"])?);
    // Conservative cache accounting may refuse a valid, exact-fit walk.
    assert_eq!(r.decision_file_id_with_limit(&head, "a", 4)?, id);
    // inputs() checks the parent entry before trace charges its cursor.
    assert!(r.db.remove_object(&r.commit(&first)?.snapshot)?);
    assert_eq!(check_error(2).to_string(), "identity graph too large");
    assert!(check_error(3).is::<crate::gap::Missing>());
    assert!(r.db.remove_object(&r.commit(&second)?.snapshot)?);
    assert!(check_error(2).is::<crate::gap::Missing>());
    Ok(())
}

#[test]
fn oversized_bound_proof_cannot_shortcut_or_publish_an_extension() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let parent = record(&r, "work", "first", put("a", 1))?.head;
    let head = record(&r, "work", "second", put("a", 2))?.head;
    r.db.put("meta", &["bound"], &65537)?;
    let id = compare(&r, &parent, "a")?;
    let epoch = r.epoch()?;
    let proof = super::Proof {
        file_id: id.clone(),
        birth: parent.clone(),
        bytes: super::MAX_METADATA + 1,
    };
    // Even a matching v2 binding cannot waive the metadata limit.
    r.publish_file_id(&parent, "a", epoch, &proof)?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&parent, "a")?, id);
    assert!(r.take_stats().commit_reads > 0);
    assert_eq!(r.decision_file_id(&head, "a")?, id);
    assert!(!r.db.contains("decision_file_v2", &[&head, "a"])?);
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
    r.db.put("meta", &["bound"], &65537)?;
    let prior =
        r.db.required::<super::CachedProof>("decision_file_v2", &[&old, "a"])?;
    let latest =
        r.db.required::<super::CachedProof>("decision_file_v2", &[&new, "a"])?;
    assert_eq!(prior.0, latest.0);
    r.db.put("decision_file_v2", &[&new, "a"], &prior)?;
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
    let unbound = (r.epoch()?, former, old, 1024u32);
    r.db.insert("decision_file_v1", &[&new, "a"], &unbound)?;
    drop(r);
    let r = Repo::open(&path)?;
    r.take_stats();
    assert_eq!(r.decision_file_id(&new, "a")?, current);
    assert!(r.take_stats().commit_reads > 0);
    r.take_stats();
    assert_eq!(r.decision_file_id(&new, "a")?, current);
    assert_eq!(r.take_stats().commit_reads, 0);
    let retained: (i64, Id, Id, u32) = r.db.required("decision_file_v1", &[&new, "a"])?;
    assert_eq!(retained, unbound);
    Ok(())
}

#[test]
fn replacement_by_id_cannot_preserve_cached_identity() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("repo"))?;
    let first = record(&r, "work", "create", put("a", 0))?;
    let head = record(&r, "work", "edit", put("a", 1))?.head;
    let old = r.commit(&first.head)?.snapshot;
    r.require_complete(&head)?;
    r.db.put("meta", &["bound"], &65537)?;
    compare(&r, &head, "a")?;
    let before = r.epoch()?;
    r.db.replace_object(&old, "blob", &[0])?;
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
    let (proof, _) = r
        .ordinary_id(&head, "a", epoch, super::MAX_CURSORS)?
        .unwrap();
    tx.commit()?;
    assert!(r.db.remove_object(&old)?);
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
    r.db.replace_object(&old, NODE, &[0])?;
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
    assert!(tx.remove_object(&head)?);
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
    for (key, _) in sparse.db.scan::<String>("identity_intents", &[])? {
        sparse.db.delete("identity_intents", &[&key[0]])?;
    }
    assert_eq!(sparse.epoch()?, epoch);
    assert!(sparse.file_identity(&rewritten.head, "b").is_err());
    assert!(sparse.decision_file_id(&rewritten.head, "b").is_err());
    Ok(())
}

// Standalone baseline-compatible case: append this test to the old tests.rs.
#[test]
#[ignore = "manual threshold measurement; use --release --ignored --nocapture"]
fn measure_decision_threshold() -> Result<()> {
    use std::time::Instant;

    for bound in [65536i64, 65537] {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("repo"))?;
        let mut head = record(&r, "work", "birth", put("a", 0))?.head;
        for i in 1..64 {
            head = record(&r, "work", &format!("edit-{i}"), put("a", i))?.head;
        }
        let parent = head;
        let head = record(&r, "work", "extend", put("a", 64))?.head;
        let full = r.file_identity(&head, "a")?;
        assert_eq!(full.lineage.len(), 65);
        // Simulate unrelated objects without timing repository population.
        r.db.put("meta", &["bound"], &bound)?;
        for (phase, version, samples) in [
            ("cold", &parent, 1),
            ("warm", &parent, 31),
            ("extension", &head, 1),
            ("extended-warm", &head, 31),
        ] {
            let mut times = Vec::new();
            let mut hits = 0;
            let mut commits = 0;
            let mut nodes = 0;
            let mut bytes = 0;
            for _ in 0..samples {
                r.take_stats();
                let start = Instant::now();
                let id = r.decision_file_id(version, "a")?;
                times.push(start.elapsed().as_nanos());
                let s = r.take_stats();
                assert_eq!(id, full.file_id);
                hits += usize::from(s.commit_reads == 0);
                commits += s.commit_reads;
                nodes += s.node_reads;
                bytes += s.object_bytes_read;
            }
            times.sort_unstable();
            let rows = r.db.scan::<super::CachedProof>("decision_file_v2", &[])?;
            let max_proof_bytes = rows.iter().map(|(_, p)| p.3).max().unwrap_or(0);
            eprintln!(
                "bound={bound} phase={phase} samples={samples} zero_commit_hits={hits} \
                 total_commits={commits} total_nodes={nodes} total_read_bytes={bytes} \
                 rows={} max_proof_bytes={max_proof_bytes} median_ns={} p95_ns={}",
                rows.len(),
                times[samples / 2],
                times[samples * 95 / 100],
            );
        }
    }
    Ok(())
}
