//! Owner-scoped review. Inspection never enumerates another submitter's queue
//! or exports trees. Resolving a path and correcting a failed test are different
//! operations; neither one grants publication authority.
use super::{Policy, Session, parts};
use crate::queue::AnswerStage;
use crate::{Answer, Batch, Id, Repo, Submission, Verification, resolve::Ticket, store::digest};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

// Stored only in the server's existing (candidate, policy revision) row.
// Older candidates retain their answer requirements, not inferred edit rights.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Decisions {
    Scoped(Vec<String>, Vec<AnswerStage>),
    Legacy(Vec<String>),
}

pub(super) fn encode_answers(requests: &[String], stages: &[AnswerStage]) -> Result<String> {
    Ok(if stages.is_empty() {
        serde_json::to_string(requests)?
    } else {
        serde_json::to_string(&(requests, stages))?
    })
}

pub(super) fn decode_answers(raw: &str) -> Result<(Vec<String>, Vec<AnswerStage>)> {
    Ok(match serde_json::from_str(raw)? {
        Decisions::Scoped(requests, stages) => (requests, stages),
        Decisions::Legacy(requests) => (requests, vec![]),
    })
}

impl Repo {
    fn active_policy(&self) -> Result<Policy> {
        let revision = self.hub_guard.get().context("expected managed session")?;
        let (current, data): (i64, String) = self.db.required("hub_policy", &["main"])?;
        ensure!(current == revision, "hub policy changed");
        Ok(serde_json::from_str(&data)?)
    }
    pub(crate) fn may_reuse_answer(&self, request: &str) -> Result<bool> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase("authorization");
        let (owner, _) = parts(request)?;
        let policy = self.active_policy()?;
        Ok(policy.members.get(owner).is_some_and(|m| {
            !m.leaves.is_empty()
                && ["read", "answer", "submit"]
                    .iter()
                    .all(|g| m.grants.iter().any(|x| x == g))
        }))
    }
    pub(crate) fn decision_context(&self, ticket: &Ticket) -> Result<Id> {
        #[cfg(feature = "hub-trials")]
        let auth = self.prepare.phase("authorization");
        let policy = self.active_policy()?;
        let owner = self.managed_owner(&ticket.item)?;
        let mut deps = Vec::new();
        for key in &ticket.item.after {
            let dep = self
                .status("main", key)?
                .context("missing decision dependency")?;
            self.managed_owner(&dep.submission)?;
            deps.push(dep);
        }
        #[cfg(feature = "hub-trials")]
        drop(auth);
        let inputs = self.decision_inputs(&ticket.left, &policy.rule)?;
        Ok(digest(
            "decision-context",
            &serde_json::to_vec(&(self.hub_guard.get(), owner, deps, inputs))?,
        ))
    }
    pub(super) fn owned_pending(&self, s: &Session, request: &str) -> Result<Submission> {
        for g in ["read", "submit", "answer"] {
            s.require(g)?;
        }
        let r = self
            .status("main", &s.key(request)?)?
            .context("unknown receipt")?;
        ensure!(
            r.is_pending() && self.managed_owner(&r.submission)? == s.principal,
            "not pending or not owner"
        );
        Ok(r.submission)
    }
    pub(super) fn select_one(&self, s: &Session, key: &str) -> Result<Batch> {
        let r = self.status("main", key)?.context("unknown receipt")?;
        ensure!(
            r.is_pending() && s.allows(&self.managed_owner(&r.submission)?, "submit"),
            "not active"
        );
        self.batch_item(r.submission)
    }
    pub(super) fn inspect_receipt(&self, s: &Session, request: &str) -> Result<Value> {
        s.require("read")?;
        let key = s.key(request)?;
        let status = self.status("main", &key)?.context("unknown receipt")?;
        ensure!(
            self.managed_owner(&status.submission)? == s.principal,
            "not owner"
        );
        let main = self.tip("main")?;
        let mut result = json!({"status":status,"main":main,"state":"adopted","conflict":null});
        if status.retired.is_some() {
            result["state"] = json!("retired");
            return Ok(result);
        }
        if status.adopted.is_some() {
            return Ok(result);
        }
        let failures = self.outstanding_failures(s, &key, None)?;
        if !failures.is_empty() {
            result["state"] = json!("failed");
            // Multiple combinations may fail independently at the same tip.
            // Never select a correction target by the order of its digest.
            result["failures"] = json!(
                failures
                    .iter()
                    .map(|(id, scope, _)| json!({"candidate":id,"scope":scope}))
                    .collect::<Vec<_>>()
            );
            if let [(id, scope, _)] = failures.as_slice() {
                result["candidate"] = json!(id);
                result["scope"] = json!(scope);
            }
            ensure!(self.tip("main")? == main, "repeat inspection after advance");
            return Ok(result);
        }
        let batch = self.select_one(s, &key)?;
        if let Some(c) = batch.details.get(&key) {
            result["state"] = json!("conflict");
            result["conflict"] = json!(c);
            result["evidence"] = self.decision_info(&key, &c.id)?;
        } else if batch.candidate.is_some() {
            result["state"] = json!("ready");
            result["reused"] = json!(batch.reused.contains(&key));
        } else {
            result["state"] = json!("waiting");
            result["after"] = json!(batch.waiting.get(&key));
            result["reason"] = json!(batch.conflicts.get(&key));
        }
        ensure!(self.tip("main")? == main, "repeat inspection after advance");
        Ok(result)
    }

    // Keep the failure scoped to a real managed rule attempt. It is not
    // sufficient to find a local failure for the same candidate in the past.
    pub(crate) fn remember_rejection(
        &self,
        id: &str,
        attempt: i64,
        c: &crate::Candidate,
        v: &Verification,
    ) -> Result<()> {
        let rev = self.hub_guard.get().context("expected managed session")?;
        let epoch = self.epoch()?;
        let published = self.commit(&c.expected.head)?.snapshot;
        // A check can read past the final tree while attributing a failure.
        // Preserve the actual input even for an intermediate answer stage.
        let entry = |version: &str, root: &str, path: &str| {
            self.lookup_with(root, path, false, |id, prefix| {
                self.node(id)
                    .map_err(|e| crate::gap::Missing::locate(e, Some(version), prefix))
            })
        };
        let final_entry = |path: &str| entry(&c.head, &v.snapshot, path);
        let mut scopes = Vec::new();
        let mut claimed = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        let inputs = v.inputs.iter().chain(&v.absent).collect::<BTreeSet<_>>();
        let (owners, stages) = self.candidate_answers(id, rev)?;
        let mut decisions = BTreeMap::new();
        if let Some(last) = stages.last() {
            ensure!(last.head == c.head, "answer trace mismatch");
        }
        for &path in &inputs {
            // Trace the last explicit answer or correction through later
            // steps. Changed or recreated files cannot inherit this right.
            let Some(last) = stages.iter().rposition(|s| s.paths.contains(path)) else {
                continue;
            };
            let owner = &stages[last].request;
            ensure!(owners.contains(owner), "unregistered answer");
            if stages[..last]
                .iter()
                .any(|s| &s.request != owner && s.paths.contains(path))
            {
                ambiguous.insert(path);
            }
            for stage in &stages[last..] {
                if stage.head == c.head {
                    continue;
                }
                let root = self.commit(&stage.head)?.snapshot;
                let value = entry(&stage.head, &root, path)?;
                if value != final_entry(path)?
                    || (value.is_some()
                        && self.file_identity(&stage.head, path)?.file_id
                            != self.file_identity(&c.head, path)?.file_id)
                {
                    ambiguous.insert(path);
                    break;
                }
            }
            decisions.insert(path, owner);
        }
        claimed.extend(decisions.iter().map(|(p, r)| (*p, *r)));
        // A legacy store may have no authenticated admission records. Do
        // not manufacture them from client metadata or a later resubmission.
        let recorded = self.tracks_delivery()?;
        for sub in &c.submissions {
            // A server-attributed answer or a direct non-moving edit can
            // justify correction, but neither can override peer ownership.
            let source = self.commit(&sub.source)?;
            let mut scope: BTreeSet<_> = decisions
                .iter()
                .filter_map(|(path, owner)| (*owner == &sub.request).then_some(*path))
                .collect();
            // Trace only an unbroken, server-attributed offline series.
            // In particular, a matching author label, a second push or the
            // right to submit an existing head does not confer edit rights.
            let sender = format!("hub/{}", self.managed_owner(sub)?);
            let mut pending = BTreeMap::new();
            for &path in &inputs {
                let value = entry(&sub.source, &source.snapshot, path)?;
                if value != final_entry(path)? {
                    continue;
                }
                // Count even duplicates and inherited values as potential
                // contributors, not as permission to correct that path.
                if let Some(other) = claimed.insert(path, &sub.request)
                    && other != &sub.request
                {
                    ambiguous.insert(path);
                }
                if !decisions.contains_key(path)
                    && value != entry(&c.expected.head, &published, path)?
                    && (value.is_none()
                        || self.file_identity(&sub.source, path)?.file_id
                            == self.file_identity(&c.head, path)?.file_id)
                {
                    pending.insert(path, value);
                }
            }
            let mut version = sub.source.clone();
            let mut step = source;
            while recorded && !pending.is_empty() && version != c.expected.head {
                let [parent] = step.parents.as_slice() else {
                    break;
                };
                let owned = self
                    .db
                    .get::<Option<String>>("hub_deliveries", &[&version])?
                    .flatten()
                    .as_ref()
                    == Some(&sender);
                if !owned || step.origin != crate::Origin::Ordinary {
                    break;
                }
                let Some(moves) = &step.renames else { break };
                for (from, to) in moves {
                    pending.remove(from);
                    pending.remove(to);
                }
                let previous = self.commit(parent)?;
                let mut stop = Vec::new();
                for (&path, value) in &pending {
                    let old = entry(parent, &previous.snapshot, path)?;
                    if old == entry(&c.expected.head, &published, path)? {
                        if old.is_none()
                            || self.file_identity(parent, path)?.file_id
                                == self.file_identity(&c.expected.head, path)?.file_id
                        {
                            scope.insert(path);
                        }
                        stop.push(path);
                    } else if old.is_some() != value.is_some() {
                        // Don't walk through deletion/recreation boundaries.
                        stop.push(path);
                    }
                }
                for path in stop {
                    pending.remove(path);
                }
                version = parent.clone();
                step = previous;
            }
            scopes.push((&sub.request, scope));
        }
        // file_identity opens its own snapshot. Fence those reads before
        // associating a correction scope with the current failed attempt.
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        self.check_attempt(id, attempt)?;
        for (request, mut scope) in scopes {
            scope.retain(|p| !ambiguous.contains(p));
            let scope = serde_json::to_string(&scope)?;
            tx.put(
                "hub_failures",
                &[id, &rev.to_string(), request],
                &(attempt, scope),
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    fn outstanding_failures(
        &self,
        s: &Session,
        request: &str,
        correction: Option<(&str, &Answer)>,
    ) -> Result<Vec<(Id, BTreeSet<String>, i64)>> {
        let mut failures = Vec::new();
        let main = self.tip("main")?;
        let revision = s.revision.to_string();
        let prefix = correction.map(|(id, _)| id);
        let mut rows = self
            .db
            .scan::<(i64, String)>("hub_failures", prefix.as_slice())?;
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        'failure: for (key, (attempt, scope)) in rows {
            let [id, rev, owner_request] = key.as_slice() else {
                anyhow::bail!("invalid failure key")
            };
            if rev != &revision || owner_request != request {
                continue;
            }
            if self.check_attempt(id, attempt).is_err() {
                continue;
            }
            let scope: BTreeSet<String> = serde_json::from_str(&scope)?;
            // A missing object must not turn an invalid correction into a
            // disclosure. Only the owner's current failure row binds scope.
            if let Some((_, answer)) = correction {
                ensure!(
                    !answer.is_empty() && answer.keys().all(|p| scope.contains(p)),
                    "outside owner correction scope"
                );
            }
            match self.candidate(id) {
                Ok(c) if c.expected == main => {
                    // Retiring a peer invalidates this combination without
                    // advancing main. Don't hide a fresh review behind it.
                    for sub in &c.submissions {
                        if !self
                            .status(&c.target, &sub.request)?
                            .is_some_and(|r| r.is_pending() && r.submission == *sub)
                        {
                            continue 'failure;
                        }
                    }
                    failures.push((id.clone(), scope, attempt));
                }
                Ok(_) => continue,
                Err(e) if e.is::<crate::gap::Missing>() => {
                    // Fence the policy, failed attempt and generation again
                    // before disclosing the owner's missing candidate ID.
                    let _tx = self.write()?;
                    self.check_attempt(id, attempt)?;
                    self.candidate_answers(id, s.revision)?;
                    let generation = self.registered_generation(id)?.context("unbound failure")?;
                    if generation != main.generation {
                        continue;
                    }
                    ensure!(self.tip("main")? == main, "repeat after advance");
                    let op = if correction.is_some() {
                        "correct"
                    } else {
                        "inspect"
                    };
                    return Err(crate::gap::Need::for_operation(e, op, id));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(failures)
    }
    pub(super) fn correct_receipt(
        &self,
        s: &Session,
        request: &str,
        id: &str,
        answer: &Answer,
    ) -> Result<Value> {
        let item = self.owned_pending(s, request)?;
        let (_, _, attempt) = self
            .outstanding_failures(s, &item.request, Some((id, answer)))?
            .pop()
            .context("no current failure")?;
        let next = self
            .correct(id, answer)
            .map_err(|e| crate::gap::Need::for_operation(e, "correct", id))?;
        let tx = self.write()?;
        self.check_attempt(id, attempt)?;
        let (mut answered, mut stages) = self.candidate_answers(id, s.revision)?;
        let replacement = self.candidate(&next)?;
        ensure!(
            self.tip("main")? == replacement.expected,
            "stale correction"
        );
        for sub in &replacement.submissions {
            self.pending_receipt(&replacement.target, sub)?;
        }
        stages.push(AnswerStage {
            request: item.request.clone(),
            head: replacement.head.clone(),
            paths: answer.keys().cloned().collect(),
        });
        if !answered.contains(&item.request) {
            answered.push(item.request);
        }
        self.register_candidate(
            &tx,
            s,
            &next,
            &replacement,
            encode_answers(&answered, &stages)?,
        )?;
        tx.commit()?;
        Ok(json!({"candidate":next}))
    }
}
