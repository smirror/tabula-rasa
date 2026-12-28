//! Owner-scoped review. Inspection never enumerates another submitter's queue
//! or exports trees. Resolving a path and correcting a failed test are different
//! operations; neither one grants publication authority.
use super::{Policy, Session, parts};
use crate::{Answer, Batch, Id, Repo, Submission, Verification, resolve::Ticket, store::digest};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::BTreeSet;

impl Repo {
    fn active_policy(&self) -> Result<Policy> {
        let revision = self.hub_guard.get().context("expected managed session")?;
        let data: String = self.db.query_row(
            "SELECT data FROM hub_policy WHERE target='main' AND revision=?",
            [revision],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&data)?)
    }
    pub(crate) fn may_reuse_answer(&self, request: &str) -> Result<bool> {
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
            r.adopted.is_none() && self.managed_owner(&r.submission)? == s.principal,
            "not pending or not owner"
        );
        Ok(r.submission)
    }
    pub(super) fn select_one(&self, s: &Session, key: &str) -> Result<Batch> {
        let r = self.status("main", key)?.context("unknown receipt")?;
        ensure!(
            r.adopted.is_none() && s.allows(&self.managed_owner(&r.submission)?, "submit"),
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
        if status.adopted.is_some() {
            return Ok(result);
        }
        if let Some((id, scope, _)) = self.outstanding_failure(s, &key, None)? {
            result["state"] = json!("failed");
            result["candidate"] = json!(id);
            result["scope"] = json!(scope);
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
        v: &Verification,
    ) -> Result<()> {
        let rev = self.hub_guard.get().context("expected managed session")?;
        let epoch = self.epoch()?;
        let c = self.candidate(id)?;
        let published = self.commit(&c.expected.head)?.snapshot;
        let mut scopes = Vec::new();
        for sub in &c.submissions {
            // Correction authority is deliberately narrower than visibility.
            // Require a direct non-moving edit and the exact submitted value
            // still present in the candidate, not a combined or peer edit.
            let source = self.commit(&sub.source)?;
            let mut scope = BTreeSet::new();
            if let [parent] = source.parents.as_slice()
                && source.renames.as_deref() == Some(&[])
                && source.origin == crate::Origin::Ordinary
            {
                let base = self.commit(parent)?.snapshot;
                for path in v.inputs.iter().chain(&v.absent) {
                    let value = self.entry_at(&source.snapshot, path)?;
                    let old = self.entry_at(&base, path)?;
                    if value != old
                        && old == self.entry_at(&published, path)?
                        && value == self.entry_at(&v.snapshot, path)?
                        && (value.is_none()
                            || self.file_identity(&sub.source, path)?.file_id
                                == self.file_identity(&c.head, path)?.file_id)
                    {
                        scope.insert(path);
                    }
                }
            }
            scopes.push((&sub.request, scope));
        }
        // If multiple submissions claim the same edit, no one author may
        // silently replace it on behalf of the others.
        let mut claimed = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        for (_, scope) in &scopes {
            for path in scope {
                if !claimed.insert(*path) {
                    ambiguous.insert(*path);
                }
            }
        }
        // file_identity opens its own snapshot. Fence those reads before
        // associating a correction scope with the current failed attempt.
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        self.check_attempt(id, attempt)?;
        for (request, mut scope) in scopes {
            scope.retain(|p| !ambiguous.contains(p));
            let scope = serde_json::to_string(&scope)?;
            self.db.execute(
                "INSERT OR REPLACE INTO hub_failures VALUES(?,?,?,?,?)",
                params![id, rev, attempt, request, scope],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    fn outstanding_failure(
        &self,
        s: &Session,
        request: &str,
        candidate: Option<&str>,
    ) -> Result<Option<(Id, BTreeSet<String>, i64)>> {
        let main = self.tip("main")?;
        let mut q=self.db.prepare("SELECT candidate,scope,attempt FROM hub_failures WHERE request=? AND revision=? AND (?3 IS NULL OR candidate=?3) ORDER BY candidate")?;
        let mut rows = q.query(params![request, s.revision, candidate])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let attempt: i64 = row.get(2)?;
            if self.candidate(&id)?.expected == main && self.check_attempt(&id, attempt).is_ok() {
                return Ok(Some((
                    id,
                    serde_json::from_str(&row.get::<_, String>(1)?)?,
                    attempt,
                )));
            }
        }
        Ok(None)
    }
    pub(super) fn correct_receipt(
        &self,
        s: &Session,
        request: &str,
        id: &str,
        answer: &Answer,
    ) -> Result<Value> {
        let item = self.owned_pending(s, request)?;
        let (_, scope, attempt) = self
            .outstanding_failure(s, &item.request, Some(id))?
            .context("no current failure")?;
        ensure!(
            answer.keys().all(|p| scope.contains(p)),
            "outside owner correction scope"
        );
        let next = self.correct(id, answer)?;
        let tx = self.write()?;
        self.check_attempt(id, attempt)?;
        let mut answered: Vec<String> = serde_json::from_str(&self.db.query_row(
            "SELECT answers FROM hub_candidates WHERE id=? AND revision=?",
            params![id, s.revision],
            |r| r.get::<_, String>(0),
        )?)?;
        answered.push(item.request);
        self.db.execute(
            "INSERT OR IGNORE INTO hub_candidates VALUES(?,?,?)",
            params![next, s.revision, serde_json::to_string(&answered)?],
        )?;
        tx.commit()?;
        Ok(json!({"candidate":next}))
    }
}
