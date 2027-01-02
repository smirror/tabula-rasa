//! Target-local inbox. Accepting an immutable source is not advancing a ref.
use crate::{
    Candidate, Conflict, Id, Repo, Tip,
    resolve::{Combination, Review, Ticket},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod compatibility;
#[cfg(test)]
mod differential;
mod ready;
#[cfg(test)]
mod recheck;
#[cfg(test)]
mod recovery;
mod retire;
pub(crate) use retire::Authority;
pub use retire::Retirement;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Submission {
    pub request: String,
    pub source: Id,
    pub after: Vec<String>,
}

// Candidates and conflict tickets embed submissions, so the rule belongs to
// the type: only a named record is accepted, never Serde's positional array.
impl<'de> Deserialize<'de> for Submission {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            request: String,
            source: Id,
            after: Vec<String>,
        }
        struct Named;
        impl<'de> serde::de::Visitor<'de> for Named {
            type Value = Fields;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a named submission record")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Fields, A::Error> {
                Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        let Fields {
            request,
            source,
            after,
        } = input.deserialize_map(Named)?;
        Ok(Self {
            request,
            source,
            after,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubmissionStatus {
    pub target: String,
    pub submission: Submission,
    /// The exact publication, not the target's current tip.
    pub adopted: Option<Tip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired: Option<Retirement>,
}

impl SubmissionStatus {
    pub fn is_pending(&self) -> bool {
        self.adopted.is_none() && self.retired.is_none()
    }
}

// A guarded pending inverse must also fail closed for an older scheduler.
// Neither marker has the fields of a Tip. Reject mixtures and future forms.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Publication {
    Adopted { head: Id, generation: i64 },
    Retired { retired: Retirement },
    Guarded { inverse: Id },
}

fn publication(raw: Option<&str>) -> Result<Option<Publication>> {
    raw.map(|s| crate::store::decode_record(s.as_bytes()))
        .transpose()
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
    /// Pending submission payloads decoded, not storage records scanned.
    #[serde(skip)]
    pub rows_decoded: usize,
    /// Submissions passed to the merge comparison (including ready work).
    #[serde(skip)]
    pub rows_compared: usize,
    /// Unchanged pending conflicts omitted from this report by ready_batch.
    #[serde(skip)]
    pub rows_suppressed: usize,
}

enum Selection {
    Local,
    Managed(i64),
    Explicit,
}

type Receipt = (String, Option<String>, i64);

// Only a checked pending row can change its marker. Keep its original bytes
// and sequence together with the key throughout the caller's write transaction.
pub(crate) struct PendingReceipt<'a> {
    repo: &'a Repo,
    key: [&'a str; 2],
    payload: String,
    sequence: i64,
}

impl PendingReceipt<'_> {
    pub(crate) fn guard(self, inverse: Id) -> Result<()> {
        self.mark(Publication::Guarded { inverse })
    }

    fn mark(self, state: Publication) -> Result<()> {
        let marker = serde_json::to_string(&state)?;
        self.repo.db.put(
            "submissions",
            &self.key,
            &(self.payload, Some(marker), self.sequence),
        )?;
        if !matches!(state, Publication::Guarded { .. })
            && !self.repo.db.delete("pending_submissions", &self.key)?
        {
            return Err(crate::error::failure(
                crate::ErrorCode::InvalidData,
                "missing pending submission",
            ));
        }
        Ok(())
    }
}

struct Pending {
    request: String,
    payload: String,
    sequence: i64,
}

impl Submission {
    fn new(source: &str, request: &str, after: &[String]) -> Result<Self> {
        crate::check_path(request)?;
        let mut deps = BTreeSet::new();
        for key in after {
            crate::check_path(key)?;
            ensure!(deps.insert(key.clone()), "duplicate dependency");
        }
        Ok(Self {
            request: request.into(),
            source: source.into(),
            after: deps.into_iter().collect(),
        })
    }

    // The key and the full, immutable value must agree. The original writer
    // sorted dependencies and rejected duplicates before writing. Do not fix
    // up malformed stored evidence or silently accept future fields.
    pub(crate) fn decode_receipt(request: &str, payload: &str) -> Result<Self> {
        let item: Self = crate::store::decode_record(payload.as_bytes())?;
        if item.request != request
            || crate::check_path(request).is_err()
            || !crate::store::valid_id(&item.source)
            || !item.after.windows(2).all(|pair| pair[0] < pair[1])
            || item
                .after
                .iter()
                .any(|key| key == request || crate::check_path(key).is_err())
        {
            return Err(crate::error::failure(
                crate::ErrorCode::InvalidData,
                "invalid submission receipt",
            ));
        }
        Ok(item)
    }
}

impl Pending {
    fn decode(self) -> Result<Submission> {
        Submission::decode_receipt(&self.request, &self.payload)
    }
}

impl Repo {
    pub fn status(&self, target: &str, request: &str) -> Result<Option<SubmissionStatus>> {
        let row = self.db.get::<Receipt>("submissions", &[target, request])?;
        row.map(|(data, published, _)| {
            let submission = Submission::decode_receipt(request, &data)?;
            let mut status = SubmissionStatus {
                target: target.into(),
                submission,
                adopted: None,
                retired: None,
            };
            match publication(published.as_deref())? {
                Some(Publication::Adopted { head, generation }) => {
                    ensure!(
                        crate::store::valid_id(&head) && generation >= 0,
                        "invalid publication"
                    );
                    status.adopted = Some(Tip { head, generation });
                }
                Some(Publication::Retired { retired }) => {
                    if let Retirement::Replaced { request: next } = &retired {
                        crate::check_path(next)?;
                        ensure!(next != request, "invalid replacement");
                    }
                    status.retired = Some(retired);
                }
                Some(Publication::Guarded { inverse }) => {
                    self.check_inverse_guard(target, &status.submission, &inverse)?
                }
                None => (),
            }
            Ok(status)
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
        let actor = if let Some(session) = self.session() {
            session.check_revision(self)?;
            if !session.allows(&session.principal, "submit") {
                return Err(crate::error::failure(
                    crate::ErrorCode::Refused,
                    "submit grant required",
                ));
            }
            Authority::Managed(&session.principal)
        } else {
            Authority::Local
        };
        self.submit_as(actor, target, source, request, after)
    }

    pub(crate) fn submit_as(
        &self,
        actor: Authority<'_>,
        target: &str,
        source: &str,
        request: &str,
        after: &[String],
    ) -> Result<SubmissionStatus> {
        self.tip(target)?;
        let entry = Submission::new(source, request, after)?;
        if let Authority::Managed(_) = actor {
            self.check_namespace(actor, target, &entry)?;
        }
        let replay = || -> Result<Option<SubmissionStatus>> {
            let old = self.status(target, request)?;
            if let Some(s) = &old
                && s.submission != entry
            {
                return Err(crate::error::failure(
                    crate::ErrorCode::Conflict,
                    "submission ID reused with another payload",
                ));
            }
            Ok(old)
        };
        if let Some(old) = replay()? {
            return Ok(old);
        }
        // Missing *requests* can arrive later; the submitted version itself must exist.
        let (epoch, proofs) = self.submission_proofs(source)?;
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        if let Some(old) = replay()? {
            return Ok(old);
        }
        proofs.tail.stage(&tx, epoch)?;
        if let Some(check) = proofs.guarded {
            self.stage_guard_check(check)?;
        }
        self.insert_submission(&tx, target, &entry, actor)?;
        #[cfg(test)]
        stop("before-submit");
        #[cfg(feature = "hub-trials")]
        if self.session().is_some() {
            crate::hub::trials::gate("before-submit");
        }
        tx.commit()?;
        #[cfg(feature = "hub-trials")]
        if self.session().is_some() {
            crate::hub::trials::gate("after-submit");
        }
        #[cfg(test)]
        stop("after-submit");
        Ok(SubmissionStatus {
            target: target.into(),
            submission: entry,
            adopted: None,
            retired: None,
        })
    }

    // The caller checks source completeness and pins the epoch. Keep the
    // primary row, scheduling index and ownership in the same transaction.
    pub(crate) fn insert_submission(
        &self,
        tx: &crate::kv::Transaction<'_>,
        target: &str,
        entry: &Submission,
        actor: Authority<'_>,
    ) -> Result<()> {
        self.require_ordinary_source(&entry.source)?;
        let request = entry.request.as_str();
        // Check under the same lock as insertion. Only a path back to this new
        // request can close a cycle, including through out-of-order arrivals.
        let mut stack = entry.after.clone();
        let mut seen = BTreeSet::new();
        while let Some(key) = stack.pop() {
            ensure!(key != request, "submission dependency cycle");
            if seen.insert(key.clone())
                && let Some(dep) = self.status(target, &key)?
                && dep.is_pending()
            {
                stack.extend(dep.submission.after);
            }
        }
        let sequence = tx
            .get::<i64>("meta", &["submission_seq"])?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("submission sequence exhausted"))?;
        tx.put("meta", &["submission_seq"], &sequence)?;
        tx.insert(
            "submissions",
            &[target, request],
            &(serde_json::to_string(entry)?, None::<String>, sequence),
        )?;
        tx.insert("pending_submissions", &[target, request], &sequence)?;
        self.bind_receipt(actor, target, entry)
    }

    pub(crate) fn pending_receipt<'a>(
        &'a self,
        target: &'a str,
        item: &'a Submission,
    ) -> Result<PendingReceipt<'a>> {
        let key = [target, item.request.as_str()];
        let stale = || crate::error::failure(crate::ErrorCode::Conflict, "stale submission");
        let (payload, marker, sequence) = self
            .db
            .get::<Receipt>("submissions", &key)?
            .ok_or_else(stale)?;
        match publication(marker.as_deref())? {
            None => (),
            Some(Publication::Guarded { inverse }) => {
                self.check_inverse_guard(target, item, &inverse)?
            }
            _ => return Err(stale()),
        }
        if Submission::decode_receipt(&item.request, &payload)? != *item {
            return Err(stale());
        }
        ensure!(
            self.db.required::<i64>("pending_submissions", &key)? == sequence,
            "inconsistent pending submission"
        );
        Ok(PendingReceipt {
            repo: self,
            key,
            payload,
            sequence,
        })
    }

    /// Greedy topological order, with receipt order as the tie breaker. Keep
    /// the target pinned even when another integrator wins during preparation.
    pub fn batch(&self, target: &str, limit: usize) -> Result<Batch> {
        ensure!((1..=256).contains(&limit), "batch size must be 1..256");
        // Pin the index scan and primary lookups against concurrent adoption.
        let tx = self.db.unchecked_transaction()?;
        let expected = self.tip(target)?;
        let pending = self.pending(target)?;
        tx.commit()?;
        let todo = Self::decode_pending(pending)?;
        self.pick_batch(target, limit, expected, todo, Selection::Local, None)
    }

    pub(crate) fn managed_batch(&self, limit: usize) -> Result<Batch> {
        let session = self.managed_session()?;
        ensure!((1..=256).contains(&limit), "batch size must be 1..256");
        let tickets = self.prepare.phase("tickets");
        let tx = self.db.unchecked_transaction()?;
        let expected = self.tip("main")?;
        let mut todo = Vec::new();
        for row in self.pending("main")? {
            let Some((owner, payload)) =
                tx.get::<(String, String)>("hub_owners", &[&row.request])?
            else {
                continue;
            };
            if payload != row.payload {
                continue;
            }
            self.prepare.count(|c| c.rows += 1);
            let auth = self.prepare.phase("authorization");
            if session.allows(&owner, "submit") {
                drop(auth);
                self.prepare.count(|c| c.authorized += 1);
                todo.push(row.decode()?);
            }
        }
        tx.commit()?;
        drop(tickets);
        self.pick_batch(
            "main",
            limit,
            expected,
            todo,
            Selection::Managed(session.revision),
            None,
        )
    }

    pub(crate) fn batch_item(&self, item: Submission) -> Result<Batch> {
        self.pick_batch(
            "main",
            1,
            self.tip("main")?,
            vec![item],
            Selection::Explicit,
            None,
        )
    }

    // Keep payloads opaque until ownership and ready-cache filtering are done.
    fn pending(&self, target: &str) -> Result<Vec<Pending>> {
        let mut pending = Vec::new();
        for (mut key, indexed) in self.db.scan::<i64>("pending_submissions", &[target])? {
            ensure!(key.len() == 2, "invalid pending submission key");
            let request = key.remove(1);
            let (payload, adopted, sequence) = self
                .db
                .required::<Receipt>("submissions", &[target, &request])?;
            ensure!(
                matches!(
                    publication(adopted.as_deref())?,
                    None | Some(Publication::Guarded { .. })
                ) && sequence == indexed,
                "inconsistent pending submission"
            );
            pending.push(Pending {
                request,
                payload,
                sequence,
            });
        }
        pending.sort_unstable_by_key(|row| row.sequence);
        ensure!(
            pending
                .windows(2)
                .all(|pair| pair[0].sequence != pair[1].sequence),
            "duplicate pending submission sequence"
        );
        Ok(pending)
    }

    fn decode_pending(rows: impl IntoIterator<Item = Pending>) -> Result<Vec<Submission>> {
        rows.into_iter().map(Pending::decode).collect()
    }

    fn pick_batch(
        &self,
        target: &str,
        limit: usize,
        expected: Tip,
        mut todo: Vec<Submission>,
        selection: Selection,
        mut skips: Option<ready::Skips>,
    ) -> Result<Batch> {
        let mut report = Batch {
            rows_decoded: todo.len(),
            ..Batch::default()
        };
        let mut chosen = vec![];
        let mut stages = vec![];
        let mut isolated = false;
        let mut head = expected.head.clone();
        let mut base = String::new();
        while !todo.is_empty() {
            let count = chosen.len();
            let mut later = vec![];
            for item in todo {
                let deps = self.prepare.phase("dependencies");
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
                    self.prepare.count(|c| c.waiting += 1);
                    report.waiting.insert(item.request.clone(), missing);
                    later.push(item);
                    continue;
                }
                report.waiting.remove(&item.request);
                let inverse = self.inverse_base(target, &item)?;
                if let Some(tip) = &inverse
                    && *tip != expected
                {
                    report
                        .conflicts
                        .insert(item.request, "stale inverse; withdraw and replan".into());
                    continue;
                }
                if isolated || (inverse.is_some() && !chosen.is_empty()) || chosen.len() == limit {
                    self.prepare.count(|c| c.deferred += 1);
                    report.deferred.push(item.request);
                    continue;
                }
                drop(deps);
                report.rows_compared += 1;
                let locate = |e| self.comparison_failure(e, None);
                let mut reused = false;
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
                                reused = true;
                                answered = paths;
                                (b, next)
                            }
                            Review::Pending(conflict) => {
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
                // Test the exact staged candidate, not its individual receipts.
                // Defer only the extension that would recreate a rejection;
                // later independent work may still fit the accepted prefix.
                let request = item.request.clone();
                let source = item.source.clone();
                chosen.push(item);
                let staged = Candidate {
                    target: target.into(),
                    expected: expected.clone(),
                    source,
                    base: b,
                    head: next,
                    submissions: chosen,
                };
                let failed = match selection {
                    Selection::Explicit => false,
                    Selection::Local => self.local_rejection(&Self::candidate_id(&staged)?)?,
                    Selection::Managed(revision) => {
                        self.managed_rejection(&Self::candidate_id(&staged)?, revision, &request)?
                    }
                };
                chosen = staged.submissions;
                if failed {
                    self.prepare.count(|c| c.deferred += 1);
                    chosen.pop();
                    report.deferred.push(request);
                    continue;
                }
                if reused {
                    self.prepare.count(|c| c.reused += 1);
                    report.reused.push(request.clone());
                }
                isolated = inverse.is_some();
                base = staged.base;
                head = staged.head;
                stages.push(head.clone());
                if !answered.is_empty() || !report.answer_stages.is_empty() {
                    report.answer_stages.push(AnswerStage {
                        request: request.clone(),
                        head: head.clone(),
                        paths: answered,
                    });
                }
                report.included.push(request);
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
            let _phase = self.prepare.phase("save");
            self.prepare.count(|c| c.included += chosen.len());
            // The candidate address binds every receipt and the final snapshot.
            let candidate = Candidate {
                target: target.into(),
                expected,
                head,
                base,
                source: last.source.clone(),
                submissions: chosen,
            };
            let id = self.save_candidate(&candidate)?;
            if report.reused.is_empty() {
                self.save_stages(&id, &stages)?;
            }
            report.candidate = Some(id);
        }
        Ok(report)
    }

    pub(crate) fn finish_batch(
        &self,
        c: &Candidate,
        tip: &Tip,
        mut inverse: Option<crate::revert::Plan>,
    ) -> Result<()> {
        for item in &c.submissions {
            for key in &item.after {
                ensure!(
                    self.status(&c.target, key)?
                        .is_some_and(|s| s.adopted.is_some()),
                    "unpublished dependency"
                );
            }
            let receipt = self.pending_receipt(&c.target, item)?;
            self.validate_inverse(c, item, inverse.take())?;
            receipt.mark(Publication::Adopted {
                head: tip.head.clone(),
                generation: tip.generation,
            })?;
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
fn receipt_order_survives_replay_rollback_and_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    let head = r.tip("work")?.head;
    r.submit("main", &head, "z", &[])?;
    let first = r.db.required::<i64>("meta", &["submission_seq"])?;
    r.submit("main", &head, "z", &[])?;
    r.db.fail_next("pending_submissions");
    assert!(r.submit("main", &head, "a", &[]).is_err());
    drop(r);
    let r = Repo::open(path)?;
    assert!(r.status("main", "a")?.is_none());
    assert_eq!(r.db.required::<i64>("meta", &["submission_seq"])?, first);
    r.submit("main", &head, "a", &[])?;
    assert_eq!(
        r.db.required::<i64>("meta", &["submission_seq"])?,
        first + 1
    );
    assert_eq!(r.batch("main", 2)?.included, ["z", "a"]);
    assert_eq!(r.ready_batch("main", 2)?.included, ["z", "a"]);
    Ok(())
}

#[test]
fn pending_index_excludes_adopted_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repo");
    let r = Repo::init(&path)?;
    let head = r.tip("work")?.head;
    r.submit("main", &head, "old", &[])?;
    r.submit("main", &head, "next", &[])?;
    let proof = r.verify(
        &r.batch("main", 1)?.candidate.unwrap(),
        &[],
        &["/usr/bin/true".into()],
    )?;
    r.db.fail_next("pending_submissions");
    assert!(r.adopt(&proof, "publish").is_err());
    assert_eq!(r.batch("main", 2)?.included, ["old", "next"]);
    let tip = r.adopt(&proof, "publish")?;
    drop(r);

    let r = Repo::open(path)?;
    assert_eq!(r.submit("main", &head, "old", &[])?.adopted, Some(tip));
    let key = ["main", "old"];
    assert!(!r.db.contains("pending_submissions", &key)?);
    // A scan of primary history would try to deserialize this receipt.
    r.db.put("submissions", &key, "not a receipt")?;
    assert_eq!(r.batch("main", 2)?.included, ["next"]);
    assert_eq!(r.ready_batch("main", 2)?.included, ["next"]);
    r.db.put("pending_submissions", &["main", "next"], &0_i64)?;
    assert!(r.batch("main", 2).is_err());
    Ok(())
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
        if matches!(stage, "before-submit" | "after-submit") {
            assert_eq!(
                r.certified(r.epoch()?, &id, crate::store::COMMIT, "")?,
                stage == "after-submit"
            );
        }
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
