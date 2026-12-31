use crate::{
    Change, Commit, File, Id, Repo, Tip, scope,
    store::{BLOB, COMMIT, MAX_BYTES, Prepared, digest},
    tree::Patch,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, time::Instant};

/// Serializable confirmation receipt. Do not accept receipts from untrusted writers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub store: Id,
    pub task: String,
    pub expected: Tip,
    pub before: Patch,
    pub changes: Vec<Change<Id>>,
    pub outside_checked: bool,
}

impl Plan {
    fn payload(&self, only: &[String], message: &str) -> Result<Id> {
        Ok(digest(
            "record",
            &serde_json::to_vec(&(self, only, message))?,
        ))
    }

    fn select(&self, only: &[String]) -> Result<Vec<&Change<Id>>> {
        let all = scope(&self.changes)?;
        let keys: BTreeSet<_> = only.iter().map(String::as_str).collect();
        ensure!(
            keys.len() == only.len() && keys.is_subset(&all),
            "selection outside confirmation or duplicate"
        );
        let mut out = Vec::new();
        for c in &self.changes {
            let p = match c {
                Change::Put(p, _) | Change::Delete(p) => p,
                Change::Rename(p, q) => {
                    ensure!(
                        keys.contains(p.as_str()) == keys.contains(q.as_str()),
                        "select both rename endpoints"
                    );
                    p
                }
            };
            if keys.is_empty() || keys.contains(p.as_str()) {
                out.push(c);
            }
        }
        Ok(out)
    }
}

impl Repo {
    /// Explicit paths only. No implicit deletions or scanning of the rest of the view.
    pub fn confirm(&self, task: &str, edits: Vec<Change<Vec<u8>>>) -> Result<Plan> {
        let expected = self.tip(task)?;
        let root = self.commit(&expected.head)?.snapshot;
        let mut before = Patch::new();
        for p in scope(&edits)? {
            before.insert(p.to_owned(), self.lookup(&root, p)?);
        }
        let mut changes = Vec::new();
        for c in edits {
            changes.push(match c {
                Change::Put(p, f) => {
                    ensure!(f.data.len() <= MAX_BYTES, "oversize file");
                    Change::Put(
                        p,
                        File {
                            data: digest(BLOB, &f.data),
                            executable: f.executable,
                        },
                    )
                }
                Change::Delete(p) => {
                    ensure!(before[&p].is_some(), "absent: {p}");
                    Change::Delete(p)
                }
                Change::Rename(p, q) => {
                    ensure!(
                        before[&p].is_some() && before[&q].is_none(),
                        "invalid rename"
                    );
                    Change::Rename(p, q)
                }
            });
        }
        Ok(Plan {
            store: self.actor.clone(),
            task: task.into(),
            expected,
            before,
            changes,
            outside_checked: false,
        })
    }

    /// Confirm and immediately record every explicit edit at a pinned tip.
    /// Supply the first reads, then reread each Put in `read`. To retry use
    /// the original tip, edits, request and message, even if the task moved.
    pub fn record_fast(
        &self,
        task: &str,
        expected: &Tip,
        edits: Vec<Change<Vec<u8>>>,
        request: &str,
        message: &str,
        mut read: impl FnMut(&str) -> Result<File<Vec<u8>>>,
    ) -> Result<Tip> {
        let start = Instant::now();
        ensure!(task != "main", "use a task, not main");
        scope(&edits)?;
        let tx = self.db.unchecked_transaction()?;
        let epoch = self.epoch()?;
        let root = self.commit(&expected.head)?.snapshot;
        let mut patch = Patch::new();
        let mut renames = vec![];
        let mut blobs = vec![];
        let mut changes = Vec::with_capacity(edits.len());
        for edit in edits {
            changes.push(match edit {
                Change::Put(p, f) => {
                    let blob = Prepared::new(BLOB, f.data)?;
                    let file = File {
                        data: blob.id().clone(),
                        executable: f.executable,
                    };
                    patch.insert(p.clone(), Some(file.clone()));
                    blobs.push((p.clone(), f.executable, blob));
                    Change::Put(p, file)
                }
                Change::Delete(p) => {
                    patch.insert(p.clone(), None);
                    Change::Delete(p)
                }
                Change::Rename(p, q) => {
                    // The destination may sort before the source in the walk.
                    let source = self.lookup(&root, &p)?.context("absent source")?;
                    patch.insert(p.clone(), None);
                    patch.insert(q.clone(), Some(source));
                    renames.push((p.clone(), q.clone()));
                    Change::Rename(p, q)
                }
            });
        }
        let (snapshot, pending) = self.prepare_patch(&root, &patch)?;
        for change in &changes {
            match change {
                Change::Delete(p) => ensure!(pending.before[p].is_some(), "absent: {p}"),
                Change::Rename(_, q) => {
                    ensure!(pending.before[q].is_none(), "occupied destination")
                }
                Change::Put(..) => {}
            }
        }
        // Identical to confirm + record with an empty `only`, including the
        // operation receipt. A replay needs no second read of the editor.
        let plan = Plan {
            store: self.actor.clone(),
            task: task.into(),
            expected: expected.clone(),
            before: pending.before,
            changes,
            outside_checked: false,
        };
        let payload = plan.payload(&[], message)?;
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
        tx.commit()?;
        // The patch already determines the commit bytes. Serialize and hash
        // before competing for the writer; publish only after revalidation.
        let commit = Self::record_commit(&plan, request, message, renames, snapshot)?;
        let head = commit.id().clone();
        self.count(|s| s.record_prepare_us += start.elapsed().as_micros() as u64);
        for (path, executable, blob) in &blobs {
            let current = read(path)?;
            ensure!(
                current.executable == *executable && current.data == blob.bytes(),
                "changed since confirmation: {path}"
            );
        }
        self.finish_record(&plan, request, &payload, || {
            // Append-only inserts are safe; reject destructive changes since
            // the read snapshot before trusting its proofs or skipping nodes.
            self.check_epoch(epoch)?;
            Prepared::store_all(
                self,
                blobs
                    .into_iter()
                    .map(|(_, _, blob)| blob)
                    .chain(pending.nodes)
                    .chain([commit]),
            )?;
            Ok(head)
        })
    }

    pub fn record(
        &self,
        plan: &Plan,
        only: &[String],
        request: &str,
        message: &str,
        mut read: impl FnMut(&str) -> Result<File<Vec<u8>>>,
    ) -> Result<Tip> {
        ensure!(
            plan.store == self.actor,
            "confirmation belongs to another store"
        );
        ensure!(plan.task != "main", "use a task, not main");
        let payload = plan.payload(only, message)?;
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
        let root = self.commit(&plan.expected.head)?.snapshot;
        let mut patch = Patch::new();
        let mut renames = vec![];
        let mut contents = Vec::new();
        // Neither reading the editor's files nor checking namespace proofs holds the writer lock.
        for c in plan.select(only)? {
            let old = |p: &str| -> Result<_> {
                let entry = self.lookup(&root, p)?;
                ensure!(
                    plan.before.get(p) == Some(&entry),
                    "old state mismatch: {p}"
                );
                Ok(entry)
            };
            match c {
                Change::Put(p, entry) => {
                    old(p)?;
                    let f = read(p)?;
                    ensure!(
                        entry.data == digest(BLOB, &f.data) && entry.executable == f.executable,
                        "changed since confirmation: {p}"
                    );
                    contents.push(f.data);
                    patch.insert(p.clone(), Some(entry.clone()));
                }
                Change::Delete(p) => {
                    old(p)?.context("absent source")?;
                    patch.insert(p.clone(), None);
                }
                Change::Rename(p, q) => {
                    let file = old(p)?.context("absent source")?;
                    ensure!(old(q)?.is_none(), "occupied destination");
                    patch.insert(p.clone(), None);
                    patch.insert(q.clone(), Some(file));
                    renames.push((p.clone(), q.clone()));
                }
            }
        }
        self.finish_record(plan, request, &payload, || {
            for data in contents {
                self.put(BLOB, &data)?;
            }
            let snapshot = self.patch(&root, &patch)?;
            let commit = Self::record_commit(plan, request, message, renames, snapshot)?;
            let head = commit.id().clone();
            Prepared::store_all(self, [commit].into_iter())?;
            Ok(head)
        })
    }

    fn record_commit(
        plan: &Plan,
        request: &str,
        message: &str,
        renames: Vec<(String, String)>,
        snapshot: Id,
    ) -> Result<Prepared> {
        Prepared::new(
            COMMIT,
            serde_json::to_vec(&Commit {
                snapshot,
                parents: vec![plan.expected.head.clone()],
                author: plan.store.clone(),
                message: message.into(),
                operation: request.into(),
                renames: Some(renames),
                origin: crate::Origin::Ordinary,
            })?,
        )
    }

    fn finish_record(
        &self,
        plan: &Plan,
        request: &str,
        payload: &str,
        write_commit: impl FnOnce() -> Result<Id>,
    ) -> Result<Tip> {
        let tx = self.write()?;
        let locked = Instant::now();
        if let Some(t) = self.replay(&self.actor, request, payload)? {
            return Ok(t);
        }
        ensure!(
            self.tip(&plan.task)? == plan.expected,
            crate::error::failure(crate::ErrorCode::Conflict, "stale tip")
        );
        let head = write_commit()?;
        #[cfg(test)]
        crash_at("objects");
        let result = self.advance(&plan.task, &plan.expected, &head)?;
        self.remember(&self.actor, request, payload, &result)?;
        #[cfg(test)]
        crash_at("ref");
        tx.commit()?;
        self.count(|s| s.record_lock_us += locked.elapsed().as_micros() as u64);
        #[cfg(test)]
        crash_at("reply");
        Ok(result)
    }
}

#[cfg(test)]
fn crash_at(stage: &str) {
    if std::env::var("TABULA_TEST_STOP").as_deref() == Ok(stage) {
        std::process::exit(81);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    #[test]
    fn a09_lock_refusal_keeps_receipt_retryable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let writer = Repo::init(&path)?;
        let competing = Repo::open(&path)?;
        competing.db.refuse_contention();
        let f = File::plain(vec![7]);
        let plan = competing.confirm("work", vec![Change::Put("x".into(), f.clone())])?;
        let attempt = || competing.record(&plan, &[], "retry", "msg", |_| Ok(f.clone()));
        let lock = writer.write()?;
        let error = attempt().unwrap_err();
        assert!(error.to_string().contains("store busy"), "{error:#}");
        assert_eq!(crate::classify_error(&error), crate::ErrorCode::Busy);
        assert_eq!(competing.tip("work")?, plan.expected);
        lock.rollback()?;
        let result = attempt()?;
        assert_eq!(result.generation, 1);
        assert_eq!(attempt()?, result);
        Ok(())
    }
    #[test]
    fn a09_process_stop() {
        let file = || File::plain(vec![1, 2]);
        if let Ok(path) = std::env::var("TABULA_TEST_CHILD") {
            let repo = Repo::open(path).unwrap();
            let edits = vec![Change::Put("a".into(), file())];
            if std::env::var("TABULA_TEST_API").as_deref() == Ok("fast") {
                let tip = repo.tip("work").unwrap();
                repo.record_fast("work", &tip, edits, "r", "m", |_| Ok(file()))
                    .unwrap();
            } else {
                let plan = repo.confirm("work", edits).unwrap();
                repo.record(&plan, &[], "r", "m", |_| Ok(file())).unwrap();
            }
            panic!("did not stop");
        }
        for (stage, api) in ["objects", "ref", "reply"]
            .into_iter()
            .flat_map(|stage| [(stage, "plan"), (stage, "fast")])
        {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("db");
            let repo = Repo::init(&db).unwrap();
            let plan = repo
                .confirm("work", vec![Change::Put("a".into(), file())])
                .unwrap();
            drop(repo);
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "record::tests::a09_process_stop"])
                .env("TABULA_TEST_CHILD", &db)
                .env("TABULA_TEST_STOP", stage)
                .env("TABULA_TEST_API", api)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(81));
            let start = std::time::Instant::now();
            let repo = Repo::open(&db).unwrap();
            assert_eq!(
                repo.tip("work").unwrap().generation,
                i64::from(stage == "reply")
            );
            let t = repo.record(&plan, &[], "r", "m", |_| Ok(file())).unwrap();
            println!(
                "recovery {api} {stage} open+inspect+retry_us={}",
                start.elapsed().as_micros()
            );
            assert_eq!(t.generation, 1);
            assert_eq!(repo.record(&plan, &[], "r", "m", |_| panic!()).unwrap(), t);
            assert!(repo.record(&plan, &[], "r", "other", |_| panic!()).is_err());
            drop(repo);
            assert_eq!(Repo::open(&db).unwrap().read(&t.head, "a").unwrap(), file());
        }
    }
}
