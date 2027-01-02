//! Invert a verified integration stage without rewinding the published ref.
mod evidence;
mod inverse;
#[cfg(test)]
mod races;

use crate::{
    Answer, Candidate, Change, Commit, ErrorCode, Id, Origin, Repo, Submission, SubmissionStatus,
    Tip,
    error::failure,
    queue::Authority,
    store::{COMMIT, digest},
};
use anyhow::{Context, Result, ensure};
use evidence::Stage;
use serde::{Deserialize, Serialize};

// Only this bounded subset of a planning error may cross a remote boundary.
// The reason is local; never serialize internal errors or arbitrary messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Conflict {
    path: String,
    before: Id,
    after: Id,
    current: Id,
    #[serde(skip)]
    reason: Option<String>,
}

impl Conflict {
    pub(crate) fn validate(&self) -> Result<()> {
        crate::check_path(&self.path)?;
        ensure!(
            [&self.before, &self.after, &self.current]
                .into_iter()
                .all(|id| crate::store::valid_id(id)),
            "invalid revert evidence"
        );
        Ok(())
    }
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} (before {}, after {}, current {})",
            self.reason.as_deref().unwrap_or("revert conflict"),
            self.path,
            self.before,
            self.after,
            self.current
        )
    }
}
impl std::error::Error for Conflict {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    stage: Stage,
    expected: Tip,
    submission: Submission,
}

impl Intent {
    fn stamp(&self) -> Result<Id> {
        Ok(digest("inverse-intent", &serde_json::to_vec(self)?))
    }
}

// An append can introduce a new rewrite without changing the deletion epoch.
// Fence both facts; keep even a conflict private until authority is rechecked.
pub(crate) struct Plan {
    stage: Stage,
    expected: Tip,
    rewrites: Vec<Id>,
    answer: Result<Answer>,
}

// Admission has already traversed every edge in the ordinary prefix. Check
// guards in that prefix by membership; only certified boundaries need a walk.
pub(crate) struct GuardCheck {
    head: Id,
    epoch: i64,
    reserved: std::collections::BTreeSet<Id>,
    frontier: std::collections::BTreeSet<Id>,
    conflict: bool,
}

impl GuardCheck {
    pub(crate) fn frontier(&mut self, id: &str) {
        self.frontier.insert(id.into());
    }

    pub(crate) fn cover(&mut self, visited: &std::collections::BTreeMap<Id, (String, usize)>) {
        self.conflict = self
            .reserved
            .iter()
            .any(|id| visited.get(id).is_some_and(|(kind, _)| kind == COMMIT));
    }

    fn stamp(&self) -> Result<Id> {
        Ok(digest(
            "inverse-guards",
            &serde_json::to_vec(&self.reserved)?,
        ))
    }
}

impl Repo {
    pub(crate) fn guard_check(&self, source: &str, epoch: i64) -> Result<Option<GuardCheck>> {
        let guards = self.db.scan::<[String; 2]>("inverse_sources", &[])?;
        if guards.is_empty() {
            return Ok(None);
        }
        let mut reserved = std::collections::BTreeSet::new();
        for (key, _) in guards {
            let [id] = key.as_slice() else {
                anyhow::bail!("invalid inverse source key")
            };
            reserved.insert(id.clone());
        }
        Ok(Some(GuardCheck {
            head: source.into(),
            epoch,
            reserved,
            frontier: Default::default(),
            conflict: false,
        }))
    }

    pub(crate) fn stage_guard_check(&self, check: GuardCheck) -> Result<()> {
        // The caller has pinned the walk's epoch under the receipt lock. A
        // changed reservation set falls back to the normal check at insertion.
        let Some(current) = self.guard_check(&check.head, self.epoch()?)? else {
            return Ok(());
        };
        if check.epoch != current.epoch
            || check.reserved != current.reserved
            || check.conflict
            || check.frontier.contains(&check.head)
        {
            return Ok(());
        }
        for id in &check.frontier {
            self.require_ordinary_source(id)?;
        }
        self.db.put(
            "inverse_checked",
            &[&check.head],
            &(check.epoch, check.stamp()?),
        )
    }

    // Bind the source as well as the receipt. A second request name (or a
    // direct proposal) must not turn a stale inverse into unguarded work.
    pub(crate) fn require_ordinary_source(&self, source: &str) -> Result<()> {
        // A message-only amend has a different ID and the same *physical*
        // parents. Follow rewrite inputs as well, including partial splits.
        // Do not impose a history walk on stores without outstanding guards.
        let epoch = self.epoch()?;
        let Some(check) = self.guard_check(source, epoch)? else {
            return Ok(());
        };
        // A local proof covers only ordinary ancestry, not rewrite provenance.
        // Hash the actual reserved IDs (including legacy reservations): neither
        // withdrawal nor another handle creating a guard changes the object epoch.
        let stamp = check.stamp()?;
        let clean = |id: &str| -> Result<bool> {
            Ok(self
                .db
                .get::<(i64, Id)>("inverse_checked", &[id])?
                .is_some_and(|(e, s)| e == epoch && s == stamp))
        };
        let events = self.relations()?;
        let producers = crate::history::Producers::new(&events)?;
        let mut ordinary = true;
        let mut stack = vec![source.to_owned()];
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            ensure!(
                !check.reserved.contains(&id),
                failure(
                    ErrorCode::Conflict,
                    "inverse source requires its original receipt"
                )
            );
            if clean(&id)? {
                if id == source {
                    return Ok(());
                }
                continue;
            }
            let commit = self.commit(&id)?;
            ordinary &= commit.origin == Origin::Ordinary;
            if matches!(commit.origin, Origin::Rewrite(_))
                && let Some((_, event)) = producers.get(&id, &commit)?
            {
                stack.extend(event.old.iter().cloned());
                if let crate::Edit::Amend {
                    draft: Some(draft), ..
                } = &event.edit
                {
                    stack.push(draft.clone());
                }
            }
            stack.extend(commit.parents);
        }
        // Write only alongside a receipt or publication. A proposal alone must
        // not commit a result read across multiple concurrent mutations.
        if ordinary && !self.db.is_autocommit() {
            self.db.put("inverse_checked", &[source], &(epoch, stamp))?;
        }
        Ok(())
    }

    fn intent(&self, target: &str, item: &Submission) -> Result<Option<Intent>> {
        let found = self
            .db
            .get::<Intent>("inverse_intents", &[target, &item.request])?;
        if let Some(intent) = &found {
            ensure!(intent.submission == *item, "inconsistent inverse receipt");
        }
        Ok(found)
    }

    pub(crate) fn inverse_base(&self, target: &str, item: &Submission) -> Result<Option<Tip>> {
        Ok(self.intent(target, item)?.map(|i| i.expected))
    }

    pub(crate) fn check_inverse_guard(
        &self,
        target: &str,
        item: &Submission,
        stamp: &str,
    ) -> Result<()> {
        let intent = self
            .intent(target, item)?
            .context("missing inverse intent")?;
        ensure!(intent.stamp()? == stamp, "invalid inverse intent");
        Ok(())
    }

    fn plan_inverse(&self, stage: Stage, expected: &Tip, epoch: i64) -> Result<Plan> {
        ensure!(self.db.is_autocommit(), "inverse planning inside writer");
        self.reset_history(epoch, false);
        let rewrites = self.db.object_ids(Some(crate::history::REWRITE))?;
        let answer = self.inverse_answer(&stage, expected);
        Ok(Plan {
            stage,
            expected: expected.clone(),
            rewrites,
            answer,
        })
    }

    pub(crate) fn plan_publication(
        &self,
        c: &Candidate,
        epoch: Option<i64>,
    ) -> Result<Option<Plan>> {
        let [item] = c.submissions.as_slice() else {
            return Ok(None);
        };
        let Some(intent) = self.intent(&c.target, item)? else {
            return Ok(None);
        };
        ensure!(
            c.expected == intent.expected && c.head == item.source,
            failure(ErrorCode::Conflict, "stale or recomposed inverse")
        );
        self.plan_inverse(
            intent.stage,
            &c.expected,
            epoch.context("missing publication epoch")?,
        )
        .map(Some)
    }

    fn inverse_answer(&self, stage: &Stage, expected: &Tip) -> Result<Answer> {
        #[cfg(test)]
        races::during_plan();
        let mut answer = Answer::new();
        for edit in inverse::plan(self, &stage.before, &stage.after, &expected.head)? {
            match edit {
                Change::Put(path, file) => answer.insert(path, Some(file)),
                Change::Delete(path) => answer.insert(path, None),
                Change::Rename(..) => anyhow::bail!("unexpected inverse rename"),
            };
        }
        Ok(answer)
    }

    fn inverse_commit(
        &self,
        target: &str,
        stage: &Stage,
        expected: &Tip,
        request: &str,
        plan: Plan,
    ) -> Result<Commit> {
        ensure!(
            plan.stage == *stage
                && plan.expected == *expected
                && plan.rewrites == self.db.object_ids(Some(crate::history::REWRITE))?,
            failure(ErrorCode::Conflict, "inverse evidence changed")
        );
        let patch = self.store_answer(&plan.answer?)?;
        Ok(Commit {
            snapshot: self.patch_version(&expected.head, &patch)?,
            parents: vec![expected.head.clone()],
            author: self.actor.clone(),
            message: format!(
                "Revert submission {} on {target:?} at {}",
                stage.original.request, stage.publication.head
            ),
            operation: request.into(),
            renames: Some(vec![]),
            origin: Origin::Ordinary,
        })
    }

    /// Queue an inverse of one automatic publication stage, never move a ref.
    pub fn revert(
        &self,
        target: &str,
        request: &str,
        new_request: &str,
    ) -> Result<SubmissionStatus> {
        self.revert_as(Authority::Local, target, request, new_request)
    }

    pub(crate) fn revert_as(
        &self,
        actor: Authority<'_>,
        target: &str,
        request: &str,
        new_request: &str,
    ) -> Result<SubmissionStatus> {
        self.require_cancellation()?;
        crate::check_path(new_request)?;
        let original = || -> Result<_> {
            let old = self
                .status(target, request)?
                .context("unknown submission")?;
            self.authorize_receipt(actor, target, &old.submission)?;
            let tip = old.adopted.context("submission has not been adopted")?;
            Ok((old.submission, tip))
        };
        let replay = |item: &Submission, published: &Tip| -> Result<Option<SubmissionStatus>> {
            let Some(status) = self.status(target, new_request)? else {
                return Ok(None);
            };
            self.authorize_receipt(actor, target, &status.submission)?;
            if !self
                .intent(target, &status.submission)?
                .is_some_and(|i| i.stage.original == *item && i.stage.publication == *published)
            {
                return Err(failure(ErrorCode::Conflict, "inverse request reused"));
            }
            Ok(Some(status))
        };
        let (item, published) = original()?;
        if let Some(result) = replay(&item, &published)? {
            return Ok(result);
        }
        let expected = self.tip(target)?;
        let epoch = self.require_complete(&expected.head)?;
        let plan = self
            .published_stage(target, &item, &published)
            .and_then(|stage| self.plan_inverse(stage, &expected, epoch));
        let tx = self.write()?;
        self.require_cancellation()?;
        let (item, published) = original()?;
        if let Some(result) = replay(&item, &published)? {
            return Ok(result);
        }
        self.check_epoch(epoch)?;
        ensure!(
            self.tip(target)? == expected,
            failure(ErrorCode::Conflict, "stale inverse base")
        );
        let stage = self.published_stage(target, &item, &published)?;
        let commit = self.inverse_commit(target, &stage, &expected, new_request, plan?)?;
        let submission = Submission {
            request: new_request.into(),
            source: self.put_json(COMMIT, &commit)?,
            after: vec![],
        };
        self.insert_submission(&tx, target, &submission, actor)?;
        let intent = Intent {
            stage,
            expected,
            submission: submission.clone(),
        };
        let key = [target, new_request];
        let receipt = self.pending_receipt(target, &submission)?;
        tx.insert("inverse_intents", &key, &intent)?;
        tx.insert("inverse_sources", &[&submission.source], &key)?;
        receipt.guard(intent.stamp()?)?;
        #[cfg(test)]
        crate::queue::stop("before-inverse");
        tx.commit()?;
        #[cfg(test)]
        crate::queue::stop("after-inverse");
        Ok(SubmissionStatus {
            target: target.into(),
            submission,
            adopted: None,
            retired: None,
        })
    }

    pub(crate) fn validate_inverse(
        &self,
        c: &Candidate,
        item: &Submission,
        plan: Option<Plan>,
    ) -> Result<()> {
        let Some(intent) = self.intent(&c.target, item)? else {
            ensure!(plan.is_none(), "inverse intent changed");
            return self.require_ordinary_source(&item.source);
        };
        let owner = self
            .db
            .required::<[String; 2]>("inverse_sources", &[&item.source])?;
        ensure!(
            owner == [c.target.clone(), item.request.clone()],
            "inverse binding changed"
        );
        ensure!(
            c.expected == intent.expected && c.submissions.len() == 1 && c.head == item.source,
            failure(ErrorCode::Conflict, "stale or recomposed inverse")
        );
        let stage = &intent.stage;
        let old = self
            .status(&c.target, &stage.original.request)?
            .context("missing original receipt")?;
        ensure!(
            old.submission == stage.original
                && old.adopted.as_ref() == Some(&stage.publication)
                && self.published_stage(&c.target, &old.submission, &stage.publication)? == *stage,
            "inverse evidence changed"
        );
        let expected = self.inverse_commit(
            &c.target,
            stage,
            &intent.expected,
            &item.request,
            plan.context("missing inverse plan")?,
        )?;
        ensure!(self.commit(&c.head)? == expected, "inverse content changed");
        // Only the guarded adoption releases this history for ordinary use.
        // Withdrawal keeps it fenced. The immutable intent remains for replay.
        ensure!(
            self.db.delete("inverse_sources", &[&item.source])?,
            "missing inverse source"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::inverse;
    use crate::{Change, File, Repo};
    use anyhow::Result;

    #[test]
    fn publication_without_intact_stage_evidence_is_not_reversible() -> Result<()> {
        for enabled in [false, true] {
            let tmp = tempfile::tempdir()?;
            let repo = Repo::init(tmp.path().join("hub"))?;
            if enabled {
                repo.enable_cancellation()?;
            }
            let file = File::plain(b"added".to_vec());
            let edit = repo.record_fast(
                "work",
                &repo.tip("work")?,
                vec![Change::Put("a".into(), file.clone())],
                "make",
                "make",
                |_| Ok(file.clone()),
            )?;
            repo.submit("main", &edit.head, "a", &[])?;
            let id = repo.batch("main", 1)?.candidate.unwrap();
            let proof = repo.verify(&id, &["a".into()], &["/usr/bin/true".into()])?;
            let published = repo.adopt(&proof, "publish")?;
            if enabled {
                // Corrupt only a synthetic stage record, not the published proof.
                let (stamp, mut stages) = repo
                    .db
                    .required::<(String, serde_json::Value)>("batch_stages", &[&id])?;
                stages["heads"][0] = serde_json::json!("0".repeat(64));
                repo.db.put("batch_stages", &[&id], &(stamp, stages))?;
            } else {
                repo.enable_cancellation()?;
            }
            assert!(repo.revert("main", "a", "undo").is_err());
            assert!(repo.status("main", "undo")?.is_none());
            assert_eq!(repo.tip("main")?, published);
            assert_eq!(repo.read(&published.head, "a")?, file);
        }
        Ok(())
    }

    #[test]
    fn inverse_preserves_another_authors_line_through_verified_publication() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("hub");
        let hub = Repo::init(&path)?;
        let record = |repo: &Repo, task: &str, request: &str, data: &[u8]| {
            let file = File {
                data: data.to_vec(),
                executable: true,
            };
            repo.record_fast(
                task,
                &repo.tip(task)?,
                vec![Change::Put("shared".into(), file.clone())],
                request,
                request,
                |_| Ok(file.clone()),
            )
        };
        let verify = |repo: &Repo, expected: &[&str]| -> Result<_> {
            let batch = repo.batch("main", 4)?;
            assert_eq!(batch.included, expected);
            let candidate = batch.candidate.unwrap();
            repo.verify(&candidate, &["shared".into()], &["/usr/bin/true".into()])
        };
        let seed = record(&hub, "work", "seed", b"one\ntwo\n")?;
        hub.submit("main", &seed.head, "seed", &[])?;
        let base = hub.adopt(&verify(&hub, &["seed"])?, "publish-seed")?;
        let mut sources = Vec::new();
        for (name, data) in [("a", b"aaa\ntwo\n"), ("b", b"one\nbbb\n")] {
            let author = Repo::init(tmp.path().join(name))?;
            assert!(author.sync_from(&hub, &base.head, "base", None)?.complete);
            author.branch(name, &base.head)?;
            let t = record(&author, name, name, data)?;
            assert!(hub.sync_from(&author, &t.head, name, None)?.complete);
            hub.submit("main", &t.head, name, &[])?;
            sources.push(t.head);
        }
        let both = hub.adopt(&verify(&hub, &["a", "b"])?, "publish-both")?;
        assert_eq!(hub.commit(&both.head)?.parents, sources);
        assert_eq!(hub.read(&both.head, "shared")?.data, b"aaa\nbbb\n");
        // Only this fixture knows the intermediate heads. No inference from
        // a receipt's final tip, which is identical for both authors.
        let inverse = inverse::plan(&hub, &base.head, &sources[0], &both.head)?;
        let expected = File {
            data: b"one\nbbb\n".to_vec(),
            executable: true,
        };
        assert_eq!(inverse, [Change::Put("shared".into(), expected.clone())]);
        let start = hub.branch("inverse", &both.head)?;
        let change = hub.record_fast("inverse", &start, inverse, "remove-a", "remove a", |_| {
            Ok(expected.clone())
        })?;
        assert_eq!(
            hub.commit(&change.head)?.parents,
            std::slice::from_ref(&both.head)
        );
        let receipt = hub.submit("main", &change.head, "inverse", &[])?;
        assert_eq!(hub.submit("main", &change.head, "inverse", &[])?, receipt);
        let proof = verify(&hub, &["inverse"])?;
        assert_eq!(hub.tip("main")?, both);
        let result = hub.adopt(&proof, "publish-inverse")?;
        drop(hub);
        let reopened = Repo::open(path)?;
        assert_eq!(reopened.adopt(&proof, "publish-inverse")?, result);
        assert_eq!(reopened.tip("main")?, result);
        assert_eq!(result.generation, both.generation + 1);
        assert_eq!(reopened.read(&result.head, "shared")?, expected);
        for name in ["a", "b"] {
            assert_eq!(
                reopened.status("main", name)?.unwrap().adopted.as_ref(),
                Some(&both)
            );
        }
        assert_eq!(reopened.read(&both.head, "shared")?.data, b"aaa\nbbb\n");
        assert_eq!(reopened.read(&sources[0], "shared")?.data, b"aaa\ntwo\n");
        assert_eq!(reopened.read(&sources[1], "shared")?, expected);
        Ok(())
    }

    #[test]
    fn published_overlap_keeps_the_whole_change_and_all_three_versions_inspectable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("hub");
        let hub = Repo::init(&path)?;
        let publish = |name: &str, data: &[u8], add_other: bool| -> Result<_> {
            let shared = File::plain(data.to_vec());
            let other = File::plain(b"keep me".to_vec());
            let mut edits = vec![Change::Put("shared".into(), shared.clone())];
            if add_other {
                // This path sorts before the conflict and could be undone in isolation.
                edits.push(Change::Put("other".into(), other.clone()));
            }
            let t = hub.record_fast("work", &hub.tip("work")?, edits, name, name, |p| {
                Ok(if p == "shared" {
                    shared.clone()
                } else {
                    other.clone()
                })
            })?;
            hub.submit("main", &t.head, name, &[])?;
            let batch = hub.batch("main", 1)?;
            assert_eq!(batch.included, [name]);
            let proof = hub.verify(
                &batch.candidate.unwrap(),
                &["shared".into()],
                &["/usr/bin/true".into()],
            )?;
            hub.adopt(&proof, &format!("publish-{name}"))
        };
        let before = publish("base", b"one\ntwo\n", false)?;
        let after = publish("target", b"first\ntwo\n", true)?;
        let current = publish("later", b"another\ntwo\n", false)?;
        let receipt = hub.status("main", "target")?.unwrap();
        assert_eq!(receipt.adopted.as_ref(), Some(&after));
        let err = inverse::plan(&hub, &before.head, &after.head, &current.head).unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorCode::Conflict);
        let message = err.to_string();
        assert!(message.contains("shared"), "{message}");
        drop(hub);
        let reopened = Repo::open(path)?;
        for (version, contents) in [
            (&before, &b"one\ntwo\n"[..]),
            (&after, &b"first\ntwo\n"[..]),
            (&current, &b"another\ntwo\n"[..]),
        ] {
            assert!(message.contains(&version.head), "{message}");
            assert_eq!(reopened.read(&version.head, "shared")?.data, contents);
        }
        assert_eq!(reopened.read(&current.head, "other")?.data, b"keep me");
        assert_eq!(reopened.tip("main")?, current);
        assert_eq!(reopened.status("main", "target")?.unwrap(), receipt);
        assert!(reopened.batch("main", 1)?.candidate.is_none());
        Ok(())
    }

    #[test]
    fn reverse_either_integration_step_without_resetting_the_batch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let hub = Repo::init(tmp.path().join("hub"))?;
        let initial = hub.tip("main")?;
        let mut sources = vec![];
        for path in ["a", "b"] {
            let r = Repo::init(tmp.path().join(path))?;
            let f = File {
                data: path.as_bytes().to_vec(),
                executable: path == "a",
            };
            let t = r.record_fast(
                "work",
                &r.tip("work")?,
                vec![Change::Put(path.into(), f.clone())],
                path,
                path,
                |_| Ok(f.clone()),
            )?;
            assert!(hub.sync_from(&r, &t.head, path, None)?.complete);
            hub.submit("main", &t.head, path, &[])?;
            sources.push(t.head);
        }
        let batch = hub.batch("main", 2)?;
        assert_eq!(batch.included, ["a", "b"]);
        let proof = hub.verify(
            &batch.candidate.unwrap(),
            &["a".into(), "b".into()],
            &["/usr/bin/true".into()],
        )?;
        let both = hub.adopt(&proof, "both")?;
        assert_eq!(hub.commit(&both.head)?.parents, sources);
        // A fast-forward followed by a merge: the right parent alone is
        // not the snapshot immediately after integrating the second item.
        for (name, from, to, survivor) in [
            ("undo-a", &initial.head, &sources[0], "b"),
            ("undo-b", &sources[0], &both.head, "a"),
        ] {
            hub.branch(name, &both.head)?;
            let edits = inverse::plan(&hub, from, to, &both.head)?;
            let fresh = hub.record_fast(name, &hub.tip(name)?, edits, name, name, |_| {
                unreachable!("only a deletion is expected")
            })?;
            assert_eq!(
                hub.commit(&fresh.head)?.parents,
                std::slice::from_ref(&both.head)
            );
            assert_eq!(hub.index(&fresh.head)?.len(), 1);
            assert_eq!(
                hub.read(&fresh.head, survivor)?,
                hub.read(&both.head, survivor)?
            );
            assert_eq!(hub.tip("main")?, both);
        }
        Ok(())
    }
}
