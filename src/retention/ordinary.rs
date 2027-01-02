//! Check one immutable object in isolation. Sparse references need not be present.
use crate::{
    Candidate, Commit, Edit, Id, Origin, Rewrite, Tip, Verification, check_path,
    resolve::Ticket,
    store::{BLOB, COMMIT, MAX_BYTES, NODE, decode_record, digest, valid_id},
    tree::{Node, Patch},
};
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use serde_json::from_slice;
use std::collections::BTreeMap;

fn reference(id: &str) -> Result<()> {
    ensure!(valid_id(id), "invalid object reference");
    Ok(())
}

fn tip(value: &Tip) -> Result<()> {
    ensure!(value.generation >= 0, "negative generation");
    reference(&value.head)
}

fn patch(entries: &Patch) -> Result<()> {
    for (path, file) in entries {
        check_path(path)?;
        if let Some(file) = file {
            reference(&file.data)?;
        }
    }
    Ok(())
}

fn ticket(value: &Ticket) -> Result<()> {
    tip(&value.expected)?;
    reference(&value.left)?;
    for item in value.prefix.iter().chain([&value.item]) {
        reference(&item.source)?;
    }
    reference(&value.plan.base)?;
    patch(&value.plan.patch)?;
    for (path, entry) in &value.plan.paths {
        check_path(path)?;
        for file in [&entry.base, &entry.left, &entry.right]
            .into_iter()
            .flatten()
        {
            reference(&file.data)?;
        }
    }
    Ok(())
}

// Read both wire shapes of resolve::managed's private Presentation.
#[derive(Deserialize)]
#[serde(untagged)]
enum Presentation {
    Scoped {
        revision: i64,
        groups: BTreeMap<Id, Vec<String>>,
        automatic: Vec<String>,
    },
    Legacy(Vec<Id>),
}

pub(super) fn validate_object(kind: &str, id: &str, data: &[u8]) -> Result<()> {
    ensure!(data.len() <= MAX_BYTES, "oversize object");
    ensure!(
        valid_id(id) && digest(kind, data) == id,
        "invalid object address"
    );
    match kind {
        BLOB => {}
        NODE => {
            // Preserve the tree reader's legacy positional decoding. Depth and
            // path validity belong to a walk, not to an isolated subtree.
            let node: Node = from_slice(data)?;
            for (edge, child) in &node.children {
                ensure!(edge.is_ascii(), "invalid tree edge");
                reference(child)?;
            }
            if let Some(file) = node.file {
                ensure!(!node.children.contains_key(&b'/'), "namespace conflict");
                reference(&file.data)?;
            }
        }
        COMMIT => {
            let commit: Commit = decode_record(data)?;
            ensure!(commit.parents.len() <= 2, "unsupported parents");
            for parent in &commit.parents {
                reference(parent)?;
            }
            reference(&commit.snapshot)?;
            if let Origin::Rewrite(intent) = &commit.origin {
                reference(intent)?;
            }
            for (from, to) in commit.renames.iter().flatten() {
                check_path(from)?;
                check_path(to)?;
            }
        }
        "rewrite" => {
            let event: Rewrite = from_slice(data)?;
            tip(&event.expected)?;
            tip(&event.result)?;
            for head in event.old.iter().chain(&event.new) {
                reference(head)?;
            }
            if let Edit::Amend {
                draft: Some(head), ..
            } = &event.edit
            {
                reference(head)?;
            }
        }
        "candidate" => {
            let candidate: Candidate = from_slice(data)?;
            tip(&candidate.expected)?;
            reference(&candidate.source)?;
            reference(&candidate.base)?;
            reference(&candidate.head)?;
            for item in &candidate.submissions {
                reference(&item.source)?;
            }
        }
        "verified" => {
            let proof: Verification = from_slice(data)?;
            reference(&proof.candidate)?;
            reference(&proof.snapshot)?;
            ensure!(proof.attempt >= 0, "negative verification attempt");
        }
        "conflict" => ticket(&from_slice(data)?)?,
        "hub-conflict-v1" => {
            let (value, presentation): (Ticket, Presentation) = from_slice(data)?;
            ticket(&value)?;
            match presentation {
                Presentation::Legacy(keys) => {
                    for key in keys {
                        reference(&key)?;
                    }
                }
                Presentation::Scoped {
                    revision,
                    groups,
                    automatic,
                } => {
                    ensure!(revision >= 0, "negative ticket revision");
                    for key in groups.keys() {
                        reference(key)?;
                    }
                    for path in groups.values().flatten().chain(&automatic) {
                        check_path(path)?;
                    }
                }
            }
        }
        "decision" | "hub-decision-v1" => {
            let (key, entries): (Id, Patch) = from_slice(data)?;
            reference(&key)?;
            patch(&entries)?;
        }
        _ => bail!("unknown ordinary object kind"),
    }
    Ok(())
}

impl crate::Repo {
    /// Validate every locally stored ordinary object, including objects not
    /// reachable from refs. This makes no claim about missing dependencies.
    pub fn inspect_objects(&self) -> Result<BTreeMap<String, u64>> {
        ensure!(
            self.hub_guard.get().is_none(),
            "local repository handle required"
        );
        let _gate = self.db.unchecked_transaction()?;
        self.inspect_objects_locked()
    }

    pub(super) fn inspect_objects_locked(&self) -> Result<BTreeMap<String, u64>> {
        let mut counts = BTreeMap::new();
        for id in self.db.object_ids(None)? {
            let (kind, data) = self
                .db
                .object(&id)?
                .ok_or_else(|| anyhow::anyhow!("missing object {id}"))?;
            validate_object(&kind, &id, &data)?;
            *counts.entry(kind).or_insert(0) += 1;
        }
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Change, File, Repo};

    fn check(kind: &str, data: &[u8]) -> Result<()> {
        validate_object(kind, &digest(kind, data), data)
    }

    #[test]
    fn checks_raw_address_and_kind() -> Result<()> {
        let bytes = b"\xff";
        let id = digest(BLOB, bytes);
        validate_object(BLOB, &id, bytes)?;
        assert!(validate_object(BLOB, "bad", bytes).is_err());
        assert!(validate_object(BLOB, &id, b"changed").is_err());
        assert!(validate_object(NODE, &id, bytes).is_err());
        for kind in [
            "unknown",
            NODE,
            COMMIT,
            "rewrite",
            "candidate",
            "verified",
            "conflict",
            "hub-conflict-v1",
            "decision",
            "hub-decision-v1",
        ] {
            assert!(check(kind, bytes).is_err(), "{kind}");
        }
        Ok(())
    }

    #[test]
    fn legacy_node_needs_no_prefix_or_closure() -> Result<()> {
        let id = "a".repeat(64);
        check(
            NODE,
            format!(r#"[["{id}",false],{{"97":"{id}"}}]"#).as_bytes(),
        )?;
        assert!(check(NODE, br#"[null,{"97":"bad"}]"#).is_err());
        assert!(check(NODE, br#"[["bad",false],{}]"#).is_err());
        Ok(())
    }

    #[test]
    fn legacy_commit_still_requires_named_fields() -> Result<()> {
        let snapshot = "b".repeat(64);
        let named = serde_json::json!({"parents": [], "snapshot": snapshot, "author": "a", "message": "m", "operation": "init"});
        check(COMMIT, &serde_json::to_vec(&named)?)?;
        let positional = serde_json::json!(["Ordinary", [], snapshot, "a", "m", "init", null]);
        assert!(check(COMMIT, &serde_json::to_vec(&positional)?).is_err());
        Ok(())
    }

    #[test]
    fn recorded_commit_and_invalid_references() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("db"))?;
        let file = File::plain(b"content".to_vec());
        let recorded = repo.record_fast(
            "work",
            &repo.tip("work")?,
            vec![Change::Put("file".into(), file.clone())],
            "request",
            "message",
            |_| Ok(file.clone()),
        )?;
        let counts = repo.inspect_objects()?;
        assert_eq!(counts[COMMIT], 2);
        assert_eq!(counts[BLOB], 1);
        let data = repo.get(COMMIT, &recorded.head)?;
        validate_object(COMMIT, &recorded.head, &data)?;
        let mut commit: Commit = decode_record(&data)?;
        commit.parents = vec![recorded.head; 3];
        assert!(check(COMMIT, &serde_json::to_vec(&commit)?).is_err());
        commit.parents = vec!["bad".into()];
        assert!(check(COMMIT, &serde_json::to_vec(&commit)?).is_err());
        commit.parents.clear();
        commit.snapshot.clear();
        assert!(check(COMMIT, &serde_json::to_vec(&commit)?).is_err());
        Ok(())
    }
}
