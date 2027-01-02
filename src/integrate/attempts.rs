//! Local verification fences and proof bindings. None of these grant authority.
use super::{Candidate, Id, Repo, VERIFIED, Verification};
use crate::kv::Transaction;
use anyhow::{Context, Result, ensure};

// An empty binding remembers loss of an older proof whose bytes were already
// unavailable on the first read.
type ProofAttempt = (Option<Id>, Option<i64>);

// Only the latest successful managed check can identify an absent proof.
pub(crate) type HubAttempt = (Option<Id>, Option<i64>, Option<i64>, bool);

// No match, a unique binding [attempt, proof], or an ambiguous current
// attempt [attempt, null]. These hints never grant publication authority.
type Recheck = Option<(i64, Option<Id>)>;
const RECHECK: &str = "recheck_success";

impl Repo {
    pub(crate) fn record_local_failure(&self, id: &str) -> Result<()> {
        self.db.put(RECHECK, &[id], &Recheck::None)
    }

    // Rebuild in the unpublished restore transaction. Avoid a full scan and a
    // synchronous write per previously failed candidate on the first batch.
    pub(crate) fn rebuild_rechecks(&self, tx: &Transaction<'_>) -> Result<()> {
        use std::collections::BTreeMap;

        let mut index = BTreeMap::new();
        for (key, _) in tx.scan::<serde::de::IgnoredAny>("failed_checks", &[])? {
            let [id] = key
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid failure key"))?;
            index.insert(id, Recheck::None);
        }
        if index.is_empty() {
            return Ok(());
        }
        for (key, binding) in tx.scan::<ProofAttempt>("proof_attempts", &[])? {
            let (Some(candidate), Some(n)) = binding else {
                continue;
            };
            if let Some(slot) = index.get_mut(&candidate)
                && self.attempt_is_valid(&candidate, n)?
            {
                let [proof] = key
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid proof key"))?;
                *slot = Some((n, slot.is_none().then_some(proof)));
            }
        }
        for (candidate, success) in index {
            tx.insert(RECHECK, &[&candidate], &success)?;
        }
        Ok(())
    }

    fn recheck_success(&self, id: &str) -> Result<Recheck> {
        if let Some(saved) = self.db.get::<Recheck>(RECHECK, &[id])? {
            let Some((attempt, Some(proof))) = &saved else {
                return Ok(saved);
            };
            // A hint alone must never retire a running attempt. Only the
            // forward binding establishes that the proof was actually issued.
            if let Some((Some(candidate), Some(n))) =
                self.db.get::<ProofAttempt>("proof_attempts", &[proof])?
                && candidate == id
                && n == *attempt
            {
                return Ok(saved);
            }
        }
        let mut found = None;
        for (key, (candidate, attempt)) in self.db.scan::<ProofAttempt>("proof_attempts", &[])? {
            if candidate.as_deref() == Some(id)
                && let Some(n) = attempt
                && self.attempt_is_valid(id, n)?
            {
                ensure!(key.len() == 1, "invalid proof key");
                found = Some((n, found.is_none().then(|| key[0].clone())));
            }
        }
        self.db.put(RECHECK, &[id], &found)?;
        Ok(found)
    }

    // An older failure remains available for correction, but does not block
    // scheduling if the exact candidate has a current, intact success.
    pub(crate) fn local_rejection(&self, id: &str) -> Result<bool> {
        if !self.db.contains("failed_checks", &[id])? {
            return Ok(false);
        }
        let tx = self.write()?;
        let mut rejected = true;
        if let Some((attempt, proof)) = self.recheck_success(id)?
            && self.attempt_is_valid(id, attempt)?
        {
            let Some(proof) = proof else {
                tx.commit()?;
                anyhow::bail!("ambiguous verification");
            };
            match self.read_verification(&proof) {
                Ok(v) if v.candidate == id && v.attempt == attempt => rejected = false,
                Ok(_) => anyhow::bail!("inconsistent verification binding"),
                Err(_) => self.retire_attempt(id, attempt)?,
            }
        }
        tx.commit()?;
        Ok(rejected)
    }

    // Callers must keep the same transaction through binding or retirement.
    pub(crate) fn read_verification(&self, id: &str) -> Result<Verification> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        Ok(serde_json::from_slice(&self.get(VERIFIED, id)?)?)
    }

    pub(crate) fn save_verification(&self, v: &Verification) -> Result<Id> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        self.require_valid_attempt(&v.candidate, v.attempt)?;
        let id = self.put_json(VERIFIED, v)?;
        // Only actual verification may replace an earlier miss for a not-yet
        // issued ID. Restoring object bytes cannot do so.
        self.db
            .put("proof_attempts", &[&id], &(&v.candidate, v.attempt))?;
        if self.db.contains("failed_checks", &[&v.candidate])? {
            self.db
                .put(RECHECK, &[&v.candidate], &Some((v.attempt, &id)))?;
        }
        Ok(id)
    }

    // Backfill pre-index successes under the caller's evidence read lock.
    // Return false if this exact proof was already observed unreadable.
    pub(crate) fn bind_verification(&self, id: &str, v: &Verification) -> Result<bool> {
        if let Some((candidate, _)) = self.db.get::<ProofAttempt>("proof_attempts", &[id])? {
            return Ok(candidate.is_some());
        }
        self.db
            .insert("proof_attempts", &[id], &(&v.candidate, v.attempt))?;
        // Invalidate any cached miss *or* hit. A legacy proof discovered
        // after restore could be the second binding for this exact attempt.
        if self.db.contains("failed_checks", &[&v.candidate])?
            && self.attempt_is_valid(&v.candidate, v.attempt)?
        {
            self.db.delete(RECHECK, &[&v.candidate])?;
        }
        Ok(true)
    }

    // Hold the observation's write lock; a stale read must not retire a newer check.
    fn retire_attempt(&self, candidate: &str, attempt: i64) -> Result<()> {
        if self.attempt_matches(candidate, attempt)? {
            let next = attempt
                .checked_add(1)
                .context("verification attempts exhausted")?;
            self.db.put("check_attempts", &[candidate], &next)?;
        }
        Ok(())
    }

    pub(crate) fn retire_proof(&self, id: &str) -> Result<()> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        let local = self.db.get::<ProofAttempt>("proof_attempts", &[id])?;
        let bound = match &local {
            Some((Some(candidate), attempt)) => {
                Some((candidate.clone(), attempt.context("missing proof attempt")?))
            }
            _ => self.hub_proof_attempt(id)?,
        };
        if let Some((candidate, attempt)) = bound {
            self.retire_attempt(&candidate, attempt)?;
        } else if local.is_none() && id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            self.db
                .insert("proof_attempts", &[id], &ProofAttempt::default())?;
        }
        Ok(())
    }

    pub fn verification(&self, id: &str) -> Result<Verification> {
        let tx = self.write()?;
        let result = self.read_verification(id);
        match &result {
            Ok(v) if !self.bind_verification(id, v)? => {
                self.retire_attempt(&v.candidate, v.attempt)?;
            }
            Ok(_) => {}
            Err(_) => self.retire_proof(id)?,
        }
        tx.commit()?;
        result
    }

    pub(crate) fn start_check(&self, id: &str) -> Result<i64> {
        // Persist invalidation *before* invoking the command. No writer lock
        // spans execution. A later check may supersede a slow earlier one.
        let tx = self.write()?;
        let previous = tx.get::<i64>("check_attempts", &[id])?.unwrap_or_default();
        let attempt = previous
            .checked_add(1)
            .context("verification attempts exhausted")?;
        tx.put("check_attempts", &[id], &attempt)?;
        // A legacy gap before the first managed check had no attempt number.
        // Both local and managed starts fence every preceding attempt here.
        // Bound only that unknown gap; never clear a numbered invalidation.
        if let Some((None, None, generation, true)) = tx.get::<HubAttempt>("hub_attempts", &[id])? {
            tx.put(
                "hub_attempts",
                &[id],
                &(None::<Id>, Some(previous), generation, true),
            )?;
        }
        tx.commit()?;
        Ok(attempt)
    }

    // A local proof consumer can be the first observer, even if no new
    // verification was requested. Retire only the attempt it actually read.
    pub(crate) fn proof_candidate(&self, proof: &Verification) -> Result<Candidate> {
        let tx = self.write()?;
        let result = self.candidate(&proof.candidate);
        if result.is_err() {
            self.retire_attempt(&proof.candidate, proof.attempt)?;
            tx.commit()?;
        }
        result
    }

    pub(crate) fn attempt_matches(&self, id: &str, attempt: i64) -> Result<bool> {
        Ok(self.db.get::<i64>("check_attempts", &[id])? == Some(attempt))
    }

    pub(crate) fn check_attempt(&self, id: &str, expected: i64) -> Result<()> {
        // Older versions did not reliably track failures. Keep their evidence
        // readable and adopted requests replayable, but demand a fresh proof
        // for any new publication, even if no attempt row exists yet.
        ensure!(expected > 0, "legacy verification; verify again");
        ensure!(
            self.attempt_matches(id, expected)?,
            "superseded verification; verify again"
        );
        Ok(())
    }

    fn attempt_is_intact(&self, id: &str, attempt: i64) -> Result<bool> {
        if let Some((_, retired, _, true)) = self.db.get::<HubAttempt>("hub_attempts", &[id])? {
            return Ok(retired.is_some_and(|n| n < attempt));
        }
        Ok(true)
    }

    pub(crate) fn require_intact_attempt(&self, id: &str, attempt: i64) -> Result<()> {
        ensure!(
            self.attempt_is_intact(id, attempt)?,
            "incomplete verification; check again"
        );
        Ok(())
    }

    pub(crate) fn require_valid_attempt(&self, id: &str, attempt: i64) -> Result<()> {
        self.check_attempt(id, attempt)?;
        self.require_intact_attempt(id, attempt)
    }

    pub(crate) fn attempt_is_valid(&self, id: &str, attempt: i64) -> Result<bool> {
        Ok(attempt > 0
            && self.attempt_matches(id, attempt)?
            && self.attempt_is_intact(id, attempt)?)
    }

    pub(crate) fn hub_proof_attempt(&self, proof: &str) -> Result<Option<(Id, i64)>> {
        let mut bound = None;
        for (key, (id, attempt, _, _)) in self.db.scan::<HubAttempt>("hub_attempts", &[])? {
            if id.as_deref() == Some(proof)
                && let Some(attempt) = attempt
            {
                ensure!(bound.is_none(), "ambiguous proof binding");
                let [candidate] = key.as_slice() else {
                    anyhow::bail!("invalid attempt key")
                };
                bound = Some((candidate.clone(), attempt));
            }
        }
        Ok(bound)
    }

    pub(crate) fn register_generation(
        &self,
        tx: &Transaction<'_>,
        id: &str,
        generation: i64,
    ) -> Result<()> {
        let (proof, attempt, registered, incomplete) = tx
            .get::<HubAttempt>("hub_attempts", &[id])?
            .unwrap_or_default();
        if registered.is_none() {
            tx.put(
                "hub_attempts",
                &[id],
                &(proof, attempt, Some(generation), incomplete),
            )?;
        }
        Ok(())
    }

    pub(crate) fn registered_generation(&self, id: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .get::<HubAttempt>("hub_attempts", &[id])?
            .and_then(|row| row.2))
    }

    pub(crate) fn mark_attempt_incomplete(&self, tx: &Transaction<'_>, id: &str) -> Result<()> {
        // On legacy or still-unchecked registrations there may be no bound
        // proof. Capture the current attempt, never a future local success.
        let observed = tx.get::<i64>("check_attempts", &[id])?.unwrap_or_default();
        let (proof, attempt, generation, _) = tx
            .get::<HubAttempt>("hub_attempts", &[id])?
            .unwrap_or_default();
        let proof = proof.filter(|_| attempt == Some(observed));
        tx.put(
            "hub_attempts",
            &[id],
            &(proof, Some(observed), generation, true),
        )
    }

    pub(crate) fn bind_managed_attempt(
        &self,
        tx: &Transaction<'_>,
        candidate: &str,
        proof: &str,
        attempt: i64,
        generation: i64,
    ) -> Result<()> {
        tx.put(
            "hub_attempts",
            &[candidate],
            &(Some(proof), Some(attempt), Some(generation), false),
        )
    }
}

#[test]
fn attempt_validity_distinguishes_invalid_evidence_from_read_errors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("attempts"))?;
    let id = "candidate";
    let attempt = r.start_check(id)?;
    let tx = r.write()?;
    assert!(r.attempt_is_valid(id, attempt)?);
    r.require_valid_attempt(id, attempt)?;
    r.mark_attempt_incomplete(&tx, id)?;
    for (n, reason) in [
        (0, "legacy verification; verify again"),
        (attempt + 1, "superseded verification; verify again"),
        (attempt, "incomplete verification; check again"),
    ] {
        assert!(!r.attempt_is_valid(id, n)?);
        assert_eq!(
            r.require_valid_attempt(id, n).unwrap_err().to_string(),
            reason
        );
    }
    tx.put("hub_attempts", &[id], &"malformed")?;
    assert!(r.attempt_is_valid(id, attempt).is_err());
    tx.rollback()
}
