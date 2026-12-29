//! Authenticated hub operations. The transport supplies a CA-verified leaf;
//! there is deliberately no principal, command or policy in the wire request.
mod policy;
mod review;
#[cfg(test)]
mod tests;
#[cfg(feature = "hub-trials")]
pub mod trials;
use crate::{Batch, Candidate, Id, Repo, Submission, Verification};
use anyhow::{Context, Result, ensure};
pub(crate) use policy::check_revision;
pub use policy::{Member, Policy, Session, short};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Call {
    /// Resolve the managed name main and its generation together.
    Tip,
    /// Accept an immutable version. Cross-owner dependencies are receipt keys, not credentials.
    Submit {
        head: Id,
        request: String,
        #[arg(long)]
        #[serde(default)]
        after: Vec<String>,
    },
    Status {
        request: String,
    },
    /// Retrieve the outstanding paths for one of your own receipts.
    Inspect {
        request: String,
    },
    /// Record a JSON path→file/null map for this comparison; never publishes.
    Answer {
        request: String,
        ticket: Id,
        answer: String,
    },
    /// Replace only your own failed verification inputs; needs a new check.
    Correct {
        request: String,
        candidate: Id,
        answer: String,
    },
    /// Operator: select a specific fully qualified receipt, respecting dependencies.
    Select {
        receipt: String,
    },
    /// Operator only: select one, run the managed check and attempt publication.
    Settle {
        receipt: String,
        request: String,
    },
    /// Select eligible work; this neither verifies nor publishes it.
    Prepare {
        #[arg(long, default_value_t = 16)]
        limit: usize,
    },
    Retry {
        proof: Id,
    },
    Check {
        candidate: Id,
        #[arg(long)]
        prior: Option<Id>,
    },
    Publish {
        proof: Id,
        request: String,
    },
}

fn parts(key: &str) -> Result<(&str, &str)> {
    let (owner, request) = key
        .strip_prefix("hub/")
        .and_then(|s| s.split_once('/'))
        .context("expected managed receipt")?;
    short(owner)?;
    short(request)?;
    Ok((owner, request))
}

// Tag only object reads, never registration, authorization or policy errors.
// anyhow preserves the underlying Missing for the separate disclosure decision.
#[derive(Debug)]
struct EvidenceRead;
impl std::fmt::Display for EvidenceRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unreadable verification evidence")
    }
}

// Only the latest successful managed check can identify an absent proof.
// This binding is never evidence for adoption. Install it lazily on old hubs.
const HUB_ATTEMPTS: &str = "CREATE TABLE IF NOT EXISTS hub_attempts(
    candidate TEXT PRIMARY KEY, proof TEXT UNIQUE, attempt INTEGER,
    generation INTEGER, incomplete INTEGER NOT NULL) WITHOUT ROWID;";

impl Repo {
    pub(crate) fn hub_schema(&self) -> Result<()> {
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS hub_owners(
            request TEXT PRIMARY KEY, owner TEXT NOT NULL, payload TEXT NOT NULL) WITHOUT ROWID;
          CREATE TABLE IF NOT EXISTS hub_candidates(
            id TEXT NOT NULL, revision INTEGER NOT NULL, answers TEXT NOT NULL,
            PRIMARY KEY(id,revision)) WITHOUT ROWID;
          CREATE TABLE IF NOT EXISTS hub_failures(
            candidate TEXT NOT NULL, revision INTEGER NOT NULL, attempt INTEGER NOT NULL,
            request TEXT NOT NULL, scope TEXT NOT NULL,
            PRIMARY KEY(candidate,revision,request)) WITHOUT ROWID;
          CREATE TABLE IF NOT EXISTS hub_proofs(
            id TEXT PRIMARY KEY, revision INTEGER NOT NULL, verifier TEXT NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(())
    }

    pub(crate) fn bind_owner(&self, target: &str, item: &Submission) -> Result<()> {
        ensure!(target == "main", "unmanaged target");
        let (owner, _) = parts(&item.request)?;
        self.db.execute(
            "INSERT INTO hub_owners VALUES(?,?,?)",
            params![item.request, owner, serde_json::to_string(item)?],
        )?;
        Ok(())
    }
    fn managed_owner(&self, item: &Submission) -> Result<String> {
        let owner: String = self
            .db
            .query_row(
                "SELECT owner FROM hub_owners WHERE request=? AND payload=?",
                params![item.request, serde_json::to_string(item)?],
                |r| r.get(0),
            )
            .optional()?
            .context("unmanaged receipt")?;
        ensure!(owner == parts(&item.request)?.0, "wrong receipt owner");
        Ok(owner)
    }

    fn authorize_inputs(
        &self,
        session: &Session,
        c: &Candidate,
        answered: &[String],
    ) -> Result<()> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase("authorization");
        ensure!(
            c.target == "main" && !c.submissions.is_empty(),
            "not a managed batch"
        );
        for sub in &c.submissions {
            let owner = self.managed_owner(sub)?;
            ensure!(
                owner != session.principal && session.allows(&owner, "submit"),
                "inactive submission"
            );
            if answered.contains(&sub.request) {
                ensure!(session.allows(&owner, "answer"), "inactive answer");
            }
            for key in &sub.after {
                let earlier = self.status("main", key)?.context("missing dependency")?;
                self.managed_owner(&earlier.submission)?;
            }
        }
        Ok(())
    }
    fn register_batch(&self, s: &Session, batch: &Batch) -> Result<()> {
        if let Some(id) = &batch.candidate {
            #[cfg(feature = "hub-trials")]
            let _phase = self.prepare.phase("register");
            let tx = self.write()?;
            let candidate = self.candidate(id)?;
            self.authorize_inputs(s, &candidate, &batch.reused)?;
            self.register_candidate(
                &tx,
                s,
                id,
                &candidate,
                review::encode_answers(&batch.reused, &batch.answer_stages)?,
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    // Selection, retry and owner correction must record the same freshness
    // evidence before the first check. Replaying a registration cannot clear
    // an existing attempt or an incomplete marker.
    fn register_candidate(
        &self,
        tx: &rusqlite::Transaction<'_>,
        s: &Session,
        id: &str,
        candidate: &Candidate,
        answers: String,
    ) -> Result<()> {
        tx.execute_batch(HUB_ATTEMPTS)?;
        tx.execute(
            "INSERT INTO hub_attempts(candidate,generation,incomplete) VALUES(?,?,0)
             ON CONFLICT(candidate) DO UPDATE SET generation=excluded.generation
             WHERE generation IS NULL",
            params![id, candidate.expected.generation],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO hub_candidates VALUES(?,?,?)",
            params![id, s.revision, answers],
        )?;
        Ok(())
    }

    fn registered_generation(&self, id: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row(
                "SELECT generation FROM hub_attempts WHERE candidate=?",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    fn candidate_answers(
        &self,
        id: &str,
        revision: i64,
    ) -> Result<(Vec<String>, Vec<crate::queue::AnswerStage>)> {
        let answers: String = self
            .db
            .query_row(
                "SELECT answers FROM hub_candidates WHERE id=? AND revision=?",
                params![id, revision],
                |row| row.get(0),
            )
            .optional()?
            .context("no active managed candidate")?;
        review::decode_answers(&answers)
    }
    fn managed_candidate(&self, s: &Session, id: &str) -> Result<Candidate> {
        let (answers, _) = self.candidate_answers(id, s.revision)?;
        let c = self.candidate(id).context(EvidenceRead)?;
        self.authorize_inputs(s, &c, &answers)?;
        Ok(c)
    }
    // Only called after the request's registration and grants were checked.
    // Recheck the attempt under the policy lock before disclosing a gap. A
    // deterministic re-selection can restore the same candidate ID; it must
    // not silently turn an incomplete verification back into publish authority.
    fn managed_read<T>(
        &self,
        s: &Session,
        op: &str,
        id: &str,
        read: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        // The first observation and invalidation must be one operation:
        // otherwise concurrent selection could restore the object in between.
        // Release before any evaluation, history walk or publication.
        let tx = self.write()?;
        let error = match read() {
            Ok(value) => {
                tx.commit()?;
                return Ok(value);
            }
            Err(e) if e.is::<EvidenceRead>() => e,
            Err(e) => return Err(e),
        };
        #[cfg(feature = "hub-trials")]
        trials::gate("observed-gap");
        // Neither corruption nor lack of read permission exempts the
        // observed generation from retirement.
        tx.execute_batch(HUB_ATTEMPTS)?;
        let (candidate, missing_proof) = if op == "check" {
            (id.to_owned(), false)
        } else {
            // A legacy proof can identify its candidate only when present.
            // With neither the proof nor a current binding, fail closed.
            match self.read_verification(id) {
                Ok(v) => {
                    self.check_attempt(&v.candidate, v.attempt)?;
                    (v.candidate, false)
                }
                Err(_) => {
                    let bound: Option<(Id, i64)> = tx.query_row(
                        "SELECT candidate,attempt FROM hub_attempts WHERE proof=? AND attempt IS NOT NULL",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    ).optional()?;
                    let Some((candidate, attempt)) = bound else {
                        // A local binding can retire a registered legacy proof,
                        // but cannot authorize disclosure of a managed gap.
                        self.retire_proof(id)?;
                        tx.commit()?;
                        anyhow::bail!("unavailable evidence");
                    };
                    self.check_attempt(&candidate, attempt)?;
                    (candidate, true)
                }
            }
        };
        // Registration attests to ownership and input grants at this immutable
        // revision (authors cannot be operators). Recheck the inputs directly
        // when available; never turn wrong types or corruption into absence.
        let mut disclose = error.is::<crate::gap::Missing>();
        match self.managed_candidate(s, &candidate) {
            Ok(c) => {
                ensure!(missing_proof, "candidate already restored");
                disclose &= op == "retry" || c.expected == self.tip("main")?;
            }
            Err(e) if e.is::<EvidenceRead>() => {
                disclose &= e.is::<crate::gap::Missing>()
                    && (op == "retry"
                        || Some(self.tip("main")?.generation)
                            == self.registered_generation(&candidate)?);
            }
            Err(e) => return Err(e),
        };
        // On legacy or still-unchecked registrations there may be no bound
        // proof. Capture the current attempt, never a future local success.
        let observed: i64 = if tx.table_exists(None, "check_attempts")? {
            tx.query_row(
                "SELECT COALESCE((SELECT attempt FROM check_attempts WHERE candidate=?),0)",
                [&candidate],
                |r| r.get(0),
            )?
        } else {
            0
        };
        tx.execute(
            "INSERT INTO hub_attempts(candidate,attempt,incomplete) VALUES(?,?,1)
             ON CONFLICT(candidate) DO UPDATE SET incomplete=1,
             proof=CASE WHEN attempt=excluded.attempt THEN proof END,
             attempt=excluded.attempt",
            params![candidate, observed],
        )?;
        tx.commit()?;
        ensure!(disclose, "unavailable evidence");
        s.require("read")?;
        Err(crate::gap::Need::for_operation(error, op, id))
    }

    // Also fence publication and verification reuse inside their final write
    // transactions. Rebuilding the object does not restore its authority.
    pub(crate) fn require_intact_attempt(&self, candidate: &str, attempt: i64) -> Result<()> {
        if self.db.table_exists(None, "hub_attempts")? {
            let incomplete: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_attempts WHERE candidate=? AND incomplete=1
                 AND (attempt IS NULL OR attempt>=?))",
                params![candidate, attempt],
                |r| r.get(0),
            )?;
            ensure!(!incomplete, "incomplete verification; check again");
        }
        Ok(())
    }

    fn managed_proof(&self, s: &Session, id: &str, op: &str) -> Result<(Candidate, Verification)> {
        let verifier: String = self
            .db
            .query_row(
                "SELECT verifier FROM hub_proofs WHERE id=? AND revision=?",
                params![id, s.revision],
                |r| r.get(0),
            )
            .optional()?
            .context("no active managed proof")?;
        ensure!(s.allows(&verifier, "verify"), "inactive verifier");
        let proof = self.read_verification(id).context(EvidenceRead)?;
        ensure!(s.policy.rule.matches(&proof)?, "inactive verification");
        self.check_attempt(&proof.candidate, proof.attempt)?;
        let c = self.managed_candidate(s, &proof.candidate)?;
        // A restored input may still help retry calculate a new batch. It
        // cannot publish or skip evaluation on a different candidate.
        if op != "retry" {
            self.require_intact_attempt(&proof.candidate, proof.attempt)?;
        }
        ensure!(self.bind_verification(id, &proof)?, "unavailable evidence");
        Ok((c, proof))
    }

    // Preflight released its lock. Never use a bare local read for the
    // second observation, or let an overtaken check retire a newer attempt.
    pub(crate) fn check_candidate(&self, s: &Session, id: &str, attempt: i64) -> Result<Candidate> {
        #[cfg(feature = "hub-trials")]
        trials::gate("check-reread");
        self.managed_read(s, "check", id, || {
            self.check_attempt(id, attempt)?;
            self.managed_candidate(s, id)
        })
    }

    pub(crate) fn proof_evidence(
        &self,
        session: Option<&Session>,
        op: &str,
        id: &str,
    ) -> Result<(Candidate, Verification)> {
        if let Some(s) = session {
            #[cfg(feature = "hub-trials")]
            trials::gate("proof-reread");
            return self.managed_read(s, op, id, || self.managed_proof(s, id, op));
        }
        let v = self.verification(id)?;
        Ok((self.proof_candidate(&v)?, v))
    }

    fn verify_managed(
        &self,
        s: &Session,
        candidate: &str,
        prior: Option<&str>,
    ) -> Result<crate::Checked> {
        s.require("verify")?;
        let c = self.managed_read(s, "check", candidate, || {
            self.managed_candidate(s, candidate)
        })?;
        ensure!(self.tip("main")? == c.expected, "stale candidate");
        let reusable = prior.filter(|id| {
            self.managed_read(s, "reuse", id, || self.managed_proof(s, id, "reuse"))
                .is_ok()
        });
        let check = self
            .verify_rule_with(candidate, &s.policy.rule, reusable, Some(s))
            .map_err(|e| crate::gap::Need::for_operation(e, "check", &c.head))?;
        #[cfg(feature = "hub-trials")]
        trials::gate("before-register-proof");
        let tx = self.write()?;
        // The proof is local until registration commits. Its save transaction
        // already bound the exact attempt, even if another check overtook us.
        let attempt = match self.read_verification(&check.proof) {
            Ok(v) => v.attempt,
            Err(e) => {
                self.retire_proof(&check.proof)?;
                tx.commit()?;
                return Err(e);
            }
        };
        self.check_attempt(candidate, attempt)?;
        self.require_intact_attempt(candidate, attempt)?;
        tx.execute_batch(HUB_ATTEMPTS)?;
        let rows = tx.execute(
            "INSERT INTO hub_attempts VALUES(?,?,?,?,0) ON CONFLICT(candidate) DO UPDATE SET
             proof=excluded.proof, attempt=excluded.attempt, generation=excluded.generation, incomplete=0
             WHERE hub_attempts.incomplete=0
                OR (hub_attempts.attempt IS NOT NULL AND hub_attempts.attempt<excluded.attempt)",
            params![candidate, check.proof, attempt, c.expected.generation],
        )?;
        ensure!(rows == 1, "incomplete verification; check again");
        self.db.execute(
            "INSERT INTO hub_proofs VALUES(?,?,?)",
            params![check.proof, s.revision, s.principal],
        )?;
        tx.commit()?;
        Ok(check)
    }

    fn publish_managed(&self, s: &Session, proof: &str, key: &str) -> Result<crate::Tip> {
        s.require("adopt")?;
        // A successful response is historical data, not a fresh grant to
        // publish. Return it only for this principal and this exact payload.
        if let Some(tip) = self.replay(self.publication_actor(), key, &format!("adopt:{proof}"))? {
            return Ok(tip);
        }
        let (candidate, _) = self.managed_read(s, "publish", proof, || {
            self.managed_proof(s, proof, "publish")
        })?;
        // The immediate transaction also checks the immutable policy revision.
        let tip = self
            .adopt_impl(proof, key, Some(s), false, || {})
            .map_err(|e| crate::gap::Need::for_operation(e, "publish", &candidate.head))?;
        #[cfg(feature = "hub-trials")]
        trials::gate("after-publish");
        Ok(tip)
    }

    fn settle(&self, s: &Session, receipt: &str, request: &str) -> Result<Value> {
        for grant in ["read", "verify", "adopt"] {
            s.require(grant)?;
        }
        parts(receipt)?;
        let key = format!("settle/{}", s.key(request)?);
        // Replay the exact successful operation, not a different publication
        // which merely happens to contain the same work.
        let old: Option<String> = self
            .db
            .query_row(
                "SELECT payload FROM operations WHERE actor=? AND request=?",
                params![self.publication_actor(), key],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(payload) = old {
            let proof = payload
                .strip_prefix("adopt:")
                .context("unexpected operation")?;
            // settle/ keys are exclusive to select_one. finish_batch writes
            // exactly this receipt's adopted (head, generation) alongside the
            // operation result. Compare those durable records, not a proof or
            // candidate which may no longer be available after a lost reply.
            let tip = self
                .replay(self.publication_actor(), &key, &payload)?
                .context("missing publication")?;
            let item = self.status("main", receipt)?.context("unknown receipt")?;
            ensure!(
                item.submission.request == receipt && item.adopted.as_ref() == Some(&tip),
                "different receipt"
            );
            return Ok(json!({"adopted":tip,"proof":proof,"replay":true}));
        }
        let batch = self.select_one(s, receipt)?;
        self.register_batch(s, &batch)?;
        let candidate = batch.candidate.as_deref().context("not ready")?;
        let check = self.verify_managed(s, candidate, None)?;
        let tip = self.publish_managed(s, &check.proof, &key)?;
        Ok(json!({"adopted":tip,"proof":check.proof,"replay":false}))
    }

    #[cfg(test)]
    pub(crate) fn hub(&self, s: &Session, call: Value) -> Result<Value> {
        self.hub_with_history(s, call, &Default::default())
    }

    pub(crate) fn hub_with_history(
        &self,
        s: &Session,
        call: Value,
        history: &crate::integrate::HistorySlot,
    ) -> Result<Value> {
        ensure!(self.hub_guard.get() == Some(s.revision), "unbound session");
        s.current(self)?;
        let action = serde_json::from_value::<Call>(call)?;
        #[cfg(feature = "hub-trials")]
        let _trace = trials::Trace::begin(
            self,
            match &action {
                Call::Tip => "tip",
                Call::Submit { .. } => "submit",
                Call::Status { .. } => "status",
                Call::Inspect { .. } => "inspect",
                Call::Answer { .. } => "answer",
                Call::Correct { .. } => "correct",
                Call::Select { .. } => "select",
                Call::Settle { .. } => "settle",
                Call::Prepare { .. } => "prepare",
                Call::Check { .. } => "check",
                Call::Publish { .. } => "publish",
                Call::Retry { .. } => "retry",
            },
        );
        match action {
            Call::Tip => {
                s.require("read")?;
                Ok(json!(self.tip("main")?))
            }
            Call::Submit {
                head,
                request,
                after,
            } => {
                s.require("submit")?;
                let key = s.key(&request)?;
                ensure!(after.len() <= 256, "too many dependencies");
                for name in &after {
                    parts(name)?;
                    if let Some(dep) = self.status("main", name)? {
                        self.managed_owner(&dep.submission)?;
                    }
                }
                let receipt = self.submit("main", &head, &key, &after).map_err(|e| {
                    if s.require("read").is_ok() {
                        crate::gap::Need::for_operation(e, "submit", &head)
                    } else {
                        e
                    }
                })?;
                ensure!(
                    self.managed_owner(&receipt.submission)? == s.principal,
                    "not owner"
                );
                Ok(json!(receipt))
            }
            Call::Status { request } => {
                s.require("read")?;
                let receipt = self.status("main", &s.key(&request)?)?;
                if let Some(r) = &receipt {
                    ensure!(
                        self.managed_owner(&r.submission)? == s.principal,
                        "not owner"
                    );
                }
                Ok(json!(receipt))
            }
            Call::Inspect { request } => self.inspect_receipt(s, &request),
            Call::Answer {
                request,
                ticket,
                answer,
            } => {
                let item = self.owned_pending(s, &request)?;
                self.answer_managed(&item.request, &ticket, &serde_json::from_str(&answer)?)?;
                Ok(json!({"accepted":true}))
            }
            Call::Correct {
                request,
                candidate,
                answer,
            } => self.correct_receipt(s, &request, &candidate, &serde_json::from_str(&answer)?),
            Call::Select { receipt } => {
                s.require("verify")?;
                s.require("read")?;
                let mut b = self.select_one(s, &receipt)?;
                self.register_batch(s, &b)?;
                b.details.clear();
                Ok(json!(b))
            }
            Call::Prepare { limit } => {
                #[cfg(feature = "hub-trials")]
                let grants = self.prepare.phase("authorization");
                s.require("verify")?;
                s.require("read")?;
                #[cfg(feature = "hub-trials")]
                drop(grants);
                let mut batch = history.with_verified(self, || self.managed_batch(s, limit))?;
                self.register_batch(s, &batch)?;
                batch.details.clear();
                Ok(json!(batch))
            }
            Call::Retry { proof } => {
                s.require("verify")?;
                s.require("read")?;
                let (old, prior) = self.managed_read(s, "retry", &proof, || {
                    self.managed_proof(s, &proof, "retry")
                })?;
                let retry = self
                    .retry_with(&proof, Some(s))
                    .and_then(|batch| match batch {
                        Some(b) => Ok(b),
                        None => self.managed_batch(s, old.submissions.len()),
                    });
                // An incomplete walk can stop before retry_batch's normal
                // attempt fence. Recheck before disclosing a dependency to
                // the authorized operator (not necessarily the first verifier).
                if let Err(e) = &retry
                    && e.is::<crate::gap::Need>()
                {
                    self.check_attempt(&prior.candidate, prior.attempt)?;
                }
                let mut next = retry?;
                self.register_batch(s, &next)?;
                next.details.clear();
                Ok(json!(next))
            }
            Call::Check { candidate, prior } => Ok(json!(self.verify_managed(
                s,
                &candidate,
                prior.as_deref()
            )?)),
            Call::Publish { proof, request } => Ok(json!(self.publish_managed(
                s,
                &proof,
                &format!("publish/{}", s.key(&request)?)
            )?)),
            Call::Settle { receipt, request } => self.settle(s, &receipt, &request),
        }
    }
}
