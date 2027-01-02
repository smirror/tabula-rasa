use crate::{Repo, Retirement, check_path};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};

type Receipt = (String, Option<String>, i64);

/// The caller holds the writer lock. Consult only primary evidence, never the
/// index being reconstructed, and leave the original receipt bytes untouched.
pub(super) fn pending(repo: &Repo) -> Result<BTreeMap<[String; 2], i64>> {
    let mut index = BTreeMap::new();
    let mut sequences = BTreeSet::new();
    for (key, (_, marker, seq)) in repo.db.scan::<Receipt>("submissions", &[])? {
        let [target, request] = key.as_slice() else {
            anyhow::bail!("invalid submission key")
        };
        check_path(target)?;
        ensure!(seq > 0 && sequences.insert(seq), "invalid submission order");
        // status validates the request, payload, publication and inverse stamp.
        let status = repo
            .status(target, request)?
            .context("missing submission")?;
        if let Some(Retirement::Replaced { request: next }) = &status.retired {
            let (_, _, later) = repo
                .db
                .required::<Receipt>("submissions", &[target, next])?;
            ensure!(later > seq, "invalid replacement order");
        }
        if !status.is_pending() {
            continue;
        }
        let key = [target.clone(), request.clone()];
        let source = [status.submission.source.as_str()];
        if marker.is_some() {
            let owner = repo
                .db
                .required::<[String; 2]>("inverse_sources", &source)?;
            ensure!(owner == key, "inverse binding changed");
        } else {
            ensure!(
                repo.inverse_base(target, &status.submission)?.is_none()
                    && !repo.db.contains("inverse_sources", &source)?,
                "missing inverse guard"
            );
        }
        index.insert(key, seq);
    }
    ensure!(
        sequences.last().copied().unwrap_or(0)
            == repo.db.required::<i64>("meta", &["submission_seq"])?,
        "submission sequence mismatch"
    );
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Submission;

    fn receipt(repo: &Repo, request: &str, marker: Option<&str>, seq: i64) -> Result<()> {
        let payload = serde_json::to_string_pretty(&Submission {
            request: request.into(),
            source: repo.tip("main")?.head,
            after: vec![],
        })?;
        repo.db
            .put("submissions", &["main", request], &(payload, marker, seq))
    }

    #[test]
    fn reconstructs_without_index_or_receipt_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::init(dir.path().join("repo"))?;
        assert!(pending(&repo)?.is_empty());
        repo.db.put("meta", &["submission_seq"], &7)?;
        assert!(pending(&repo).is_err());
        receipt(&repo, "open", None, 1)?;
        receipt(
            &repo,
            "done",
            Some(&serde_json::to_string(&repo.tip("main")?)?),
            2,
        )?;
        receipt(&repo, "gone", Some(r#"{"retired":"withdrawn"}"#), 3)?;
        receipt(
            &repo,
            "old",
            Some(r#"{"retired":{"replaced":{"request":"new"}}}"#),
            4,
        )?;
        receipt(&repo, "new", None, 7)?;
        let before = repo.db.state_digest()?;
        assert_eq!(
            pending(&repo)?,
            BTreeMap::from([
                (["main".into(), "open".into()], 1),
                (["main".into(), "new".into()], 7),
            ])
        );
        assert_eq!(repo.db.state_digest()?, before);
        assert!(repo.db.scan::<i64>("pending_submissions", &[])?.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_invalid_order_and_publications() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::init(dir.path().join("repo"))?;
        repo.db.put("meta", &["submission_seq"], &2)?;
        receipt(&repo, "first", None, 1)?;
        for marker in [
            r#"{"retired":"unknown"}"#,
            r#"{"inverse":"missing"}"#,
            r#"{"retired":{"replaced":{"request":"absent"}}}"#,
            r#"{"retired":{"replaced":{"request":"first"}}}"#,
        ] {
            receipt(&repo, "last", Some(marker), 2)?;
            assert!(pending(&repo).is_err(), "{marker}");
        }
        receipt(&repo, "last", None, 2)?;
        for seq in [-1, 0, 2, 3] {
            receipt(&repo, "first", None, seq)?;
            assert!(pending(&repo).is_err(), "{seq}");
        }
        Ok(())
    }

    #[test]
    fn guarded_inverse_requires_its_own_binding_only_while_pending() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::init(dir.path().join("repo"))?;
        repo.db.put("meta", &["submission_seq"], &1)?;
        let key = ["main", "undo"];
        let tip = repo.tip("main")?;
        let source = tip.head.as_str();
        let item = serde_json::to_string(&Submission {
            request: "undo".into(),
            source: source.into(),
            after: vec![],
        })?;
        let publication = serde_json::to_string(&tip)?;
        // Match the field order used to stamp the private inverse intent.
        let intent = format!(
            r#"{{"stage":{{"original":{item},"publication":{publication},"before":"{source}","after":"{source}"}},"expected":{publication},"submission":{item}}}"#
        );
        repo.db.put(
            "inverse_intents",
            &key,
            &serde_json::from_str::<serde_json::Value>(&intent)?,
        )?;
        let stamp = crate::store::digest("inverse-intent", intent.as_bytes());
        let marker = format!(r#"{{"inverse":"{stamp}"}}"#);
        receipt(&repo, "undo", Some(&marker), 1)?;
        assert!(pending(&repo).is_err());
        repo.db
            .put("inverse_sources", &[source], &["main", "other"])?;
        assert!(pending(&repo).is_err());
        repo.db.put("inverse_sources", &[source], &key)?;
        assert_eq!(pending(&repo)?.len(), 1);
        receipt(&repo, "undo", None, 1)?;
        assert!(pending(&repo).is_err());
        receipt(&repo, "undo", Some(r#"{"retired":"withdrawn"}"#), 1)?;
        assert!(pending(&repo)?.is_empty());
        repo.db.delete("inverse_sources", &[source])?;
        receipt(&repo, "undo", Some(&publication), 1)?;
        assert!(pending(&repo)?.is_empty());
        Ok(())
    }
}
