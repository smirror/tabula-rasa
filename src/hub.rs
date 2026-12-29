//! Authenticated hub operations. The transport supplies a CA-verified leaf;
//! there is deliberately no principal, command or policy in the wire request.
mod policy;
mod review;
#[cfg(test)]
mod tests;
#[cfg(feature = "hub-trials")]
pub mod trials;
use crate::{Batch, Candidate, Id, Repo, Submission};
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
            let tx = self.write()?;
            self.authorize_inputs(s, &self.candidate(id)?, &batch.reused)?;
            self.db.execute(
                "INSERT OR IGNORE INTO hub_candidates VALUES(?,?,?)",
                params![
                    id,
                    s.revision,
                    review::encode_answers(&batch.reused, &batch.answer_stages)?
                ],
            )?;
            tx.commit()?;
        }
        Ok(())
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
        let c = self.candidate(id)?;
        self.authorize_inputs(s, &c, &answers)?;
        Ok(c)
    }
    fn managed_proof(&self, s: &Session, id: &str) -> Result<Candidate> {
        let verifier: String = self
            .db
            .query_row(
                "SELECT verifier FROM hub_proofs WHERE id=? AND revision=?",
                params![id, s.revision],
                |r| r.get(0),
            )
            .optional()?
            .context("no active managed proof")?;
        ensure!(
            s.allows(&verifier, "verify") && self.proof_matches_rule(id, &s.policy.rule)?,
            "inactive verification"
        );
        self.managed_candidate(s, &self.verification(id)?.candidate)
    }

    fn verify_managed(
        &self,
        s: &Session,
        candidate: &str,
        prior: Option<&str>,
    ) -> Result<crate::Checked> {
        s.require("verify")?;
        let c = self.managed_candidate(s, candidate)?;
        ensure!(self.tip("main")? == c.expected, "stale candidate");
        let reusable = prior.filter(|id| self.managed_proof(s, id).is_ok());
        let check = self
            .verify_rule(candidate, &s.policy.rule, reusable)
            .map_err(|e| crate::gap::Need::for_operation(e, "check", &c.head))?;
        let tx = self.write()?;
        self.check_attempt(candidate, self.verification(&check.proof)?.attempt)?;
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
        let candidate = self.managed_proof(s, proof)?;
        // The immediate transaction also checks the immutable policy revision.
        let tip = self
            .adopt(proof, key)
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
            let c = self.candidate(&self.verification(proof)?.candidate)?;
            ensure!(
                c.submissions.len() == 1 && c.submissions[0].request == receipt,
                "different receipt"
            );
            let tip = self
                .replay(self.publication_actor(), &key, &payload)?
                .context("missing publication")?;
            return Ok(json!({"adopted":tip,"proof":proof,"replay":true}));
        }
        let batch = self.select_one(s, receipt)?;
        self.register_batch(s, &batch)?;
        let candidate = batch.candidate.as_deref().context("not ready")?;
        let check = self.verify_managed(s, candidate, None)?;
        let tip = self.publish_managed(s, &check.proof, &key)?;
        Ok(json!({"adopted":tip,"proof":check.proof,"replay":false}))
    }

    pub(crate) fn hub(&self, s: &Session, call: Value) -> Result<Value> {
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
                s.require("verify")?;
                s.require("read")?;
                let mut batch = self.managed_batch(s, limit)?;
                self.register_batch(s, &batch)?;
                batch.details.clear();
                Ok(json!(batch))
            }
            Call::Retry { proof } => {
                s.require("verify")?;
                s.require("read")?;
                let old = self.managed_proof(s, &proof)?;
                let prior = self.verification(&proof)?;
                self.check_attempt(&prior.candidate, prior.attempt)?;
                let retry = self.retry_batch(&proof).and_then(|batch| match batch {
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
