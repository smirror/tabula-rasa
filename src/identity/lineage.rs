use super::*;
use crate::{Change, resolve::Combination};

fn record(r: &Repo, task: &str, name: &str, width: usize, byte: u8) -> Result<Id> {
    let file = File::plain(vec![byte]);
    let edits = (0..width)
        .map(|i| Change::Put(format!("{name}{i}"), file.clone()))
        .collect();
    let key = format!("{task}-{byte}");
    Ok(
        r.record_fast(task, &r.tip(task)?, edits, &key, &key, |_| Ok(file.clone()))?
            .head,
    )
}

#[test]
fn scaled_lineage_and_comparison_limits_count_different_graphs() -> Result<()> {
    let scaled = || Walk {
        graph_limit: Some(4),
        ..Default::default()
    };
    for width in [1, 8] {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("repo"))?;
        for depth in 1..=5 {
            let head = record(&r, "work", "a", if depth == 1 { width } else { 1 }, depth)?;
            let full = r.file_identity(&head, "a0")?;
            assert_eq!(full.lineage.len(), depth as usize);
            let trace = scaled().trace(&r, &head, "a0");
            // The empty root belongs to comparison ancestry, but not file lineage.
            let graph = scaled().comparison_graph(&r, &head);
            eprintln!(
                "limit=4 width={width} depth={depth} trace_ok={} comparison_ok={}",
                trace.is_ok(),
                graph.is_ok()
            );
            if depth <= 4 {
                assert_eq!(trace?, full);
            } else {
                assert_eq!(trace.unwrap_err().to_string(), "identity graph too large");
            }
            if depth < 4 {
                assert_eq!(graph?.len(), depth as usize + 1);
            } else {
                assert_eq!(graph.unwrap_err().to_string(), "comparison graph too large");
            }
        }
    }
    Ok(())
}

#[test]
fn merge_history_reads_and_evidence() -> Result<()> {
    for depth in [1, 8] {
        let tmp = tempfile::tempdir()?;
        let r = Repo::init(tmp.path().join("repo"))?;
        for byte in 1..=depth {
            record(&r, "work", "a", 1, byte)?;
        }
        let base = r.tip("work")?.head;
        r.branch("other", &base)?;
        let left = record(&r, "work", "left", 1, 20)?;
        let right = record(&r, "other", "right", 1, 21)?;
        let combine = || -> Result<_> {
            r.take_stats();
            let Combination::Ready(common, head) = r.combine("work", &left, &right, false)? else {
                bail!("expected clean merge")
            };
            assert_eq!(common, base);
            Ok((head, r.take_stats().commit_reads))
        };
        // Preinstall the merge: a duplicate put reads it back for verification.
        // Then vary only the handle's ancestry cache, not the comparison path.
        combine()?;
        r.ancestry.take();
        let (head, cold) = combine()?;
        let (again, warm) = combine()?;
        assert_eq!(head, again);
        r.ancestry.take();
        let (repeated, reset) = combine()?;
        assert_eq!(head, repeated);
        assert_eq!(cold, reset);
        assert!(warm < cold);

        let full = r.file_identity(&head, "a0")?;
        assert_eq!(full.lineage.len(), depth as usize + 3);
        r.take_stats();
        assert_eq!(r.decision_file_id(&head, "a0")?, full.file_id);
        let miss = r.take_stats().commit_reads;
        assert_eq!(r.decision_file_id(&head, "a0")?, full.file_id);
        let hit = r.take_stats().commit_reads;
        assert!(miss > 0 && hit == 0);
        let witness = r.identity_witness(&head, "a0")?;
        let proof: Witness = serde_json::from_slice(&witness)?;
        assert_eq!(proof.commits.len(), full.lineage.len() + 1);
        r.take_stats();
        let history = r.file_log(&head, "a0", 32)?;
        let reads = r.take_stats();
        assert!(history.next.is_empty());
        assert_eq!(history.events.len(), depth as usize);
        assert_eq!(reads.blob_bytes_read, 0);
        eprintln!(
            "depth={depth} merge_commit_reads(cold,warm,reset)=({cold},{warm},{reset}) decision_commit_reads(miss,hit)=({miss},{hit}) witness_json_bytes={} commits={} nodes={} history_object_bytes_read={} history_json_bytes={}",
            witness.len(),
            proof.commits.len(),
            proof.nodes.len(),
            reads.object_bytes_read,
            serde_json::to_vec(&history)?.len()
        );
    }
    Ok(())
}
