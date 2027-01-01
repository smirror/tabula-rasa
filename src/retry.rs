//! A failed compare-and-swap invalidates a candidate, not the immutable
//! internal joins of a fan-in of independent edits. Never move a ref here.
use crate::{
    Batch, Candidate, Id, Origin, Repo,
    gap::{Missing, Need},
    store::COMMIT,
    tree::Patch,
};
use anyhow::Result;
use std::collections::BTreeSet;

// A path claims its file slot and requires all its ancestors to be directories.
// Keep the two sets separate: siblings may share directory requirements.
#[derive(Default)]
struct Footprint {
    files: BTreeSet<String>,
    directories: BTreeSet<String>,
}
impl Footprint {
    fn claim(&mut self, path: &str) -> bool {
        if self.directories.contains(path) || !self.files.insert(path.to_owned()) {
            return false;
        }
        for (end, _) in path.match_indices('/') {
            let parent = &path[..end];
            if self.files.contains(parent) {
                return false;
            }
            self.directories.insert(parent.into());
        }
        true
    }
}

impl Repo {
    /// CLI retry, including the normal scheduler fallback. The second read
    /// can observe a loss even when the shortcut saw an intact candidate.
    pub fn retry_or_batch(&self, proof: &str) -> Result<(Batch, bool)> {
        if let Some(batch) = self.retry_batch(proof)? {
            return Ok((batch, true));
        }
        #[cfg(feature = "hub-trials")]
        crate::hub::trials::gate("retry-fallback");
        let (old, _) = self.proof_evidence(None, "retry", proof)?;
        anyhow::ensure!(!old.submissions.is_empty(), "expected a batch proof");
        Ok((self.batch(&old.target, old.submissions.len())?, false))
    }

    /// Only reuse the *calculation* behind a previously verified batch. None
    /// means run the normal scheduler. Missing data and storage errors are not
    /// evidence of independence. A new proof and the usual publication CAS are
    /// mandatory even after a hit.
    pub fn retry_batch(&self, proof: &str) -> Result<Option<Batch>> {
        self.retry_with(proof, None)
    }

    pub(crate) fn retry_with(
        &self,
        proof: &str,
        session: Option<&crate::hub::Session>,
    ) -> Result<Option<Batch>> {
        let epoch = self.epoch()?;
        let (old, prior) = self.proof_evidence(session, "retry", proof)?;
        let expected = self.tip(&old.target)?;
        let base = &old.expected.head;
        if old.submissions.is_empty()
            || old.expected.generation.checked_add(1) != Some(expected.generation)
            || expected.head == *base
        {
            return Ok(None);
        }
        // Restrict this shortcut to a single, direct ordinary edit on each
        // branch. In particular a same-bytes deletion+recreation, rewrite,
        // resolution or intervening rename cannot hide in a net tree diff.
        // Keep the actual read boundary: a retry can touch both sides of
        // several comparisons and then patch a different, already joined head.
        let gap = |e, version: &str| {
            if self.hub_guard.get().is_some() {
                Need::for_operation(e, "retry", version)
            } else {
                e
            }
        };
        let commit = |id: &str| self.commit(id).map_err(|e| gap(e, id));
        let root = commit(base)?.snapshot;
        let mut footprint = Footprint::default();
        let mut claim = |head: &str| -> Result<Option<Patch>> {
            let c = commit(head)?;
            if c.origin != Origin::Ordinary
                || c.parents != [base.as_str()]
                || c.renames.as_deref() != Some(&[])
            {
                return Ok(None);
            }
            let [before, after] =
                self.changed_indexes_with(&root, &c.snapshot, |slot, id, prefix| {
                    let version = [base.as_str(), head][slot];
                    self.node(id)
                        .map_err(|e| gap(Missing::locate(e, Some(version), prefix), version))
                })?;
            let mut changes = Patch::new();
            for p in before.into_keys() {
                changes.insert(p, None);
            }
            for (p, value) in after {
                changes.insert(p, Some(value));
            }
            Ok(
                (!changes.is_empty() && changes.keys().all(|p| footprint.claim(p)))
                    .then_some(changes),
            )
        };
        let Some(delta) = claim(&expected.head)? else {
            return Ok(None);
        };
        // Match the original ordered binary spine, not just the last source.
        // Exclude corrected heads and requests with explicit ordering edges.
        let mut cursor = old.head.clone();
        for (i, sub) in old.submissions.iter().enumerate().rev() {
            if !sub.after.is_empty()
                || self.inverse_base(&old.target, sub)?.is_some()
                || !self
                    .status(&old.target, &sub.request)?
                    .is_some_and(|s| s.is_pending() && s.submission == *sub)
                || claim(&sub.source)?.is_none()
            {
                return Ok(None);
            }
            if i == 0 {
                if cursor != sub.source {
                    return Ok(None);
                }
            } else {
                let join = commit(&cursor)?;
                if join.origin != Origin::Ordinary
                    || join.operation != "merge"
                    || join.parents.len() != 2
                    || join.parents[1] != sub.source
                {
                    return Ok(None);
                }
                cursor = join.parents[0].clone();
            }
        }
        let snapshot = commit(&old.head)?.snapshot;
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        self.check_attempt(&prior.candidate, prior.attempt)?;
        if self.tip(&old.target)? != expected || prior.snapshot != snapshot {
            return Ok(None);
        }
        // Recomposition only computes the final head, not intermediate stages.
        let record_stage = self.cancellation_enabled()?;
        if record_stage && old.submissions.len() > 1 {
            return Ok(None);
        }
        // Retirement can race the spine walk without changing the tip.
        for sub in &old.submissions {
            self.pending_receipt(&old.target, sub)?;
        }
        // Apply the smaller intervening edit to B, but keep the actual current
        // main as the first history parent. Only this last join is new.
        let head: Id = self.put_json(
            COMMIT,
            &crate::Commit {
                snapshot: self
                    .patch_snapshot(&snapshot, &delta, &old.head)
                    .map_err(|e| gap(e, &old.head))?,
                parents: vec![expected.head.clone(), old.head.clone()],
                author: self.actor.clone(),
                message: format!("merge into {}", old.target),
                operation: "merge".into(),
                origin: Origin::Ordinary,
                renames: None,
            },
        )?;
        let included = old.submissions.iter().map(|s| s.request.clone()).collect();
        let recomposed = Candidate {
            target: old.target,
            expected,
            base: old.expected.head,
            head,
            source: old.head,
            submissions: old.submissions,
        };
        let candidate = self.save_candidate(&recomposed)?;
        if record_stage {
            Self::save_stages_in(&tx, &candidate, &[recomposed.head])?;
        }
        tx.commit()?;
        Ok(Some(Batch {
            candidate: Some(candidate),
            included,
            ..Batch::default()
        }))
    }
}
