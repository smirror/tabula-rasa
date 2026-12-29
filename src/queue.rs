//! Target-local inbox. Accepting an immutable source is not advancing a ref.
use crate::{
    Candidate, Conflict, Id, Repo, Tip,
    resolve::{Combination, Review, Ticket},
};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod differential;
mod ready;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Submission {
    pub request: String,
    pub source: Id,
    pub after: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubmissionStatus {
    pub target: String,
    pub submission: Submission,
    /// The exact publication, not the target's current tip.
    pub adopted: Option<Tip>,
}

/// Server-only provenance from the first applied answer onwards. Later
/// stages fence off paths changed after the owner made their decision.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct AnswerStage {
    pub request: String,
    pub head: Id,
    pub paths: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Batch {
    pub candidate: Option<Id>,
    pub included: Vec<String>,
    pub waiting: BTreeMap<String, Vec<String>>,
    pub conflicts: BTreeMap<String, String>,
    #[serde(default)]
    pub details: BTreeMap<String, Conflict>,
    #[serde(default)]
    pub reused: Vec<String>,
    #[serde(skip)]
    pub(crate) answer_stages: Vec<AnswerStage>,
    pub deferred: Vec<String>,
    /// Pending payloads decoded by the inbox scan, not SQLite page visits.
    #[serde(skip)]
    pub rows_decoded: usize,
    /// Submissions passed to the merge comparison (including ready work).
    #[serde(skip)]
    pub rows_compared: usize,
    /// Unchanged pending conflicts omitted from this report by ready_batch.
    #[serde(skip)]
    pub rows_suppressed: usize,
}

impl Repo {
    pub fn status(&self, target: &str, request: &str) -> Result<Option<SubmissionStatus>> {
        let row: Option<(String, Option<String>)> = self
            .db
            .query_row(
                "SELECT payload,adopted FROM submissions WHERE target=? AND request=?",
                [target, request],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(data, published)| {
            Ok(SubmissionStatus {
                target: target.into(),
                submission: serde_json::from_str(&data)?,
                adopted: published.as_deref().map(serde_json::from_str).transpose()?,
            })
        })
        .transpose()
    }

    pub fn submit(
        &self,
        target: &str,
        source: &str,
        request: &str,
        after: &[String],
    ) -> Result<SubmissionStatus> {
        self.tip(target)?;
        crate::check_path(request)?;
        let mut deps = BTreeSet::new();
        for key in after {
            crate::check_path(key)?;
            ensure!(deps.insert(key.clone()), "duplicate dependency");
        }
        let entry = Submission {
            request: request.into(),
            source: source.into(),
            after: deps.into_iter().collect(),
        };
        let replay = || -> Result<Option<SubmissionStatus>> {
            let old = self.status(target, request)?;
            if let Some(s) = &old {
                ensure!(
                    s.submission == entry,
                    "submission ID reused with another payload"
                );
            }
            Ok(old)
        };
        if let Some(old) = replay()? {
            return Ok(old);
        }
        // Missing *requests* can arrive later; the submitted version itself must exist.
        let epoch = self.require_complete(source)?;
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        if let Some(old) = replay()? {
            return Ok(old);
        }
        // Check under the same lock as insertion. Only a path back to this new
        // request can close a cycle, including through out-of-order arrivals.
        let mut stack = entry.after.clone();
        let mut seen = BTreeSet::new();
        while let Some(key) = stack.pop() {
            ensure!(key != request, "submission dependency cycle");
            if seen.insert(key.clone())
                && let Some(dep) = self.status(target, &key)?
                && dep.adopted.is_none()
            {
                stack.extend(dep.submission.after);
            }
        }
        self.db.execute(
            "INSERT INTO submissions(target,request,payload) VALUES(?,?,?)",
            params![target, request, serde_json::to_string(&entry)?],
        )?;
        if self.hub_guard.get().is_some() {
            // Only a genuinely new receipt gets ownership. In particular, a
            // replay of a legacy local name can never be claimed remotely.
            self.bind_owner(target, &entry)?;
        }
        #[cfg(test)]
        stop("before-submit");
        #[cfg(feature = "hub-trials")]
        if self.hub_guard.get().is_some() {
            crate::hub::trials::gate("before-submit");
        }
        tx.commit()?;
        #[cfg(feature = "hub-trials")]
        if self.hub_guard.get().is_some() {
            crate::hub::trials::gate("after-submit");
        }
        #[cfg(test)]
        stop("after-submit");
        Ok(SubmissionStatus {
            target: target.into(),
            submission: entry,
            adopted: None,
        })
    }

    /// Greedy topological order, with receipt order as the tie breaker. Keep
    /// the target pinned even when another integrator wins during preparation.
    pub fn batch(&self, target: &str, limit: usize) -> Result<Batch> {
        ensure!((1..=256).contains(&limit), "batch size must be 1..256");
        let expected = self.tip(target)?;
        let mut q = self.db.prepare(
            "SELECT payload FROM submissions WHERE target=? AND adopted IS NULL ORDER BY rowid",
        )?;
        let todo = Self::decode_pending(q.query([target])?)?;
        self.pick_batch(target, limit, expected, todo, None)
    }

    pub(crate) fn managed_batch(
        &self,
        session: &crate::hub::Session,
        limit: usize,
    ) -> Result<Batch> {
        ensure!((1..=256).contains(&limit), "batch size must be 1..256");
        #[cfg(feature = "hub-trials")]
        let tickets = self.prepare.phase("tickets");
        let expected = self.tip("main")?;
        let mut q = self.db.prepare(
            "SELECT s.payload, h.owner FROM submissions s JOIN hub_owners h ON h.request=s.request AND h.payload=s.payload
             WHERE s.target='main' AND s.adopted IS NULL ORDER BY s.rowid",
        )?;
        let mut rows = q.query([])?;
        let mut todo = Vec::new();
        while let Some(row) = rows.next()? {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.rows += 1);
            #[cfg(feature = "hub-trials")]
            let auth = self.prepare.phase("authorization");
            if session.allows(&row.get::<_, String>(1)?, "submit") {
                #[cfg(feature = "hub-trials")]
                drop(auth);
                #[cfg(feature = "hub-trials")]
                self.prepare.count(|c| c.authorized += 1);
                todo.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
            }
        }
        drop(rows);
        drop(q);
        #[cfg(feature = "hub-trials")]
        drop(tickets);
        self.pick_batch("main", limit, expected, todo, None)
    }

    pub(crate) fn batch_item(&self, item: Submission) -> Result<Batch> {
        self.pick_batch("main", 1, self.tip("main")?, vec![item], None)
    }

    fn decode_pending(mut rows: rusqlite::Rows<'_>) -> Result<Vec<Submission>> {
        let mut todo = Vec::new();
        while let Some(row) = rows.next()? {
            todo.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
        Ok(todo)
    }

    fn pick_batch(
        &self,
        target: &str,
        limit: usize,
        expected: Tip,
        mut todo: Vec<Submission>,
        mut skips: Option<ready::Skips>,
    ) -> Result<Batch> {
        let mut report = Batch {
            rows_decoded: todo.len(),
            ..Batch::default()
        };
        let mut chosen = vec![];
        let mut head = expected.head.clone();
        let mut base = String::new();
        while !todo.is_empty() {
            let count = chosen.len();
            let mut later = vec![];
            for item in todo {
                #[cfg(feature = "hub-trials")]
                let deps = self.prepare.phase("dependencies");
                #[cfg(feature = "hub-trials")]
                self.prepare.count(|c| c.dependencies += item.after.len());
                let mut missing = vec![];
                for key in &item.after {
                    if !report.included.contains(key)
                        && !self
                            .status(target, key)?
                            .is_some_and(|s| s.adopted.is_some())
                    {
                        missing.push(key.clone());
                    }
                }
                if !missing.is_empty() {
                    #[cfg(feature = "hub-trials")]
                    self.prepare.count(|c| c.waiting += 1);
                    report.waiting.insert(item.request.clone(), missing);
                    later.push(item);
                    continue;
                }
                report.waiting.remove(&item.request);
                if chosen.len() == limit {
                    #[cfg(feature = "hub-trials")]
                    self.prepare.count(|c| c.deferred += 1);
                    report.deferred.push(item.request);
                    continue;
                }
                #[cfg(feature = "hub-trials")]
                drop(deps);
                report.rows_compared += 1;
                let locate = |e| self.comparison_failure(e, None);
                let mut answered = Vec::new();
                let (b, next) = match self
                    .combine(target, &head, &item.source, false)
                    .map_err(locate)?
                {
                    Combination::Ready(b, next) => (b, next),
                    Combination::NoBase(issue) => {
                        report.conflicts.insert(item.request, issue.reason().into());
                        continue;
                    }
                    Combination::Blocked(plan, automatic) => {
                        #[cfg(feature = "hub-trials")]
                        let _phase = self.prepare.phase("conflict");
                        let b = plan.base.clone();
                        let reason = plan.reason(&head, &item.source);
                        match self
                            .review(
                                Ticket {
                                    target: target.into(),
                                    expected: expected.clone(),
                                    left: head.clone(),
                                    prefix: chosen.clone(),
                                    item: item.clone(),
                                    plan,
                                },
                                &automatic,
                            )
                            .map_err(locate)?
                        {
                            Review::Reused(next, paths) => {
                                #[cfg(feature = "hub-trials")]
                                self.prepare.count(|c| c.reused += 1);
                                answered = paths;
                                report.reused.push(item.request.clone());
                                (b, next)
                            }
                            Review::Pending(conflict) => {
                                #[cfg(feature = "hub-trials")]
                                self.prepare.count(|c| c.pending += 1);
                                if chosen.is_empty()
                                    && item.after.is_empty()
                                    && let Some(cache) = &mut skips
                                {
                                    cache.remember(&item)?;
                                }
                                report.details.insert(item.request.clone(), conflict);
                                report.conflicts.insert(item.request, reason);
                                continue;
                            }
                        }
                    }
                };
                if !answered.is_empty() || !report.answer_stages.is_empty() {
                    report.answer_stages.push(AnswerStage {
                        request: item.request.clone(),
                        head: next.clone(),
                        paths: answered,
                    });
                }
                base = b;
                head = next;
                report.included.push(item.request.clone());
                chosen.push(item);
            }
            if chosen.len() == count {
                break;
            }
            todo = later;
        }
        if let Some(cache) = skips {
            report.rows_suppressed = cache.save(self, target)?;
        }
        if let Some(last) = chosen.last() {
            #[cfg(feature = "hub-trials")]
            let _phase = self.prepare.phase("save");
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.included += chosen.len());
            // The candidate address binds every receipt and the final snapshot.
            report.candidate = Some(self.save_candidate(&Candidate {
                target: target.into(),
                expected,
                head,
                base,
                source: last.source.clone(),
                submissions: chosen,
            })?);
        }
        Ok(report)
    }

    pub(crate) fn finish_batch(&self, c: &Candidate, tip: &Tip) -> Result<()> {
        for item in &c.submissions {
            for key in &item.after {
                ensure!(
                    self.status(&c.target, key)?
                        .is_some_and(|s| s.adopted.is_some()),
                    "unpublished dependency"
                );
            }
            let changed=self.db.execute("UPDATE submissions SET adopted=? WHERE target=? AND request=? AND payload=? AND adopted IS NULL",params![serde_json::to_string(tip)?,c.target,item.request,serde_json::to_string(item)?])?;
            ensure!(changed == 1, "stale submission");
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn stop(stage: &str) {
    if std::env::var("TABULA_QUEUE_STOP").as_deref() == Ok(stage) {
        std::process::exit(82);
    }
}

#[test]
fn receipt_and_publication_survive_response_loss() -> Result<()> {
    if let Ok(db) = std::env::var("TABULA_QUEUE_DB") {
        let r = Repo::open(db)?;
        let id = r.tip("work")?.head;
        r.submit("main", &id, "entry", &[])?;
        let proof = r.verify(
            &r.batch("main", 1)?.candidate.unwrap(),
            &[],
            &["/usr/bin/true".into()],
        )?;
        r.adopt(&proof, "publish")?;
        panic!("stop did not fire");
    }
    for stage in [
        "before-submit",
        "after-submit",
        "before-adopt",
        "after-adopt",
    ] {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("db");
        drop(Repo::init(&db)?);
        let rc = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "queue::receipt_and_publication_survive_response_loss",
            ])
            .env("TABULA_QUEUE_DB", &db)
            .env("TABULA_QUEUE_STOP", stage)
            .status()?;
        assert_eq!(rc.code(), Some(82));
        let r = Repo::open(&db)?;
        let old = r.status("main", "entry")?;
        assert_eq!(old.is_some(), stage != "before-submit");
        assert_eq!(
            old.and_then(|s| s.adopted).is_some(),
            stage == "after-adopt"
        );
        assert_eq!(r.tip("main")?.generation, i64::from(stage == "after-adopt"));
        let id = r.tip("work")?.head;
        if r.submit("main", &id, "entry", &[])?.adopted.is_none() {
            let proof = r.verify(
                &r.batch("main", 1)?.candidate.unwrap(),
                &[],
                &["/usr/bin/true".into()],
            )?;
            r.adopt(&proof, "publish")?;
        }
        assert_eq!(r.tip("main")?.generation, 1);
        assert_eq!(
            r.status("main", "entry")?.unwrap().adopted,
            Some(r.tip("main")?)
        );
    }
    Ok(())
}
