use crate::{
    scope,
    store::{digest, BLOB, COMMIT, MAX_BYTES},
    tree::Patch,
    Change, Commit, File, Id, Repo, Tip,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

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
        let payload = digest("record", &serde_json::to_vec(&(plan, only, message))?);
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
        let tx = self.write()?;
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
        ensure!(self.tip(&plan.task)? == plan.expected, "stale tip");
        for data in contents {
            self.put(BLOB, &data)?;
        }
        let snapshot = self.patch(&root, &patch)?;
        let head = self.put_json(
            COMMIT,
            &Commit {
                snapshot,
                parents: vec![plan.expected.head.clone()],
                author: self.actor.clone(),
                message: message.into(),
                operation: request.into(),
                renames: Some(renames),
                origin: crate::Origin::Ordinary,
            },
        )?;
        #[cfg(test)]
        crash_at("objects");
        let result = self.advance(&plan.task, &plan.expected, &head)?;
        self.remember(&self.actor, request, &payload, &result)?;
        #[cfg(test)]
        crash_at("ref");
        tx.commit()?;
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
        competing.db.busy_timeout(std::time::Duration::ZERO)?;
        let f = File::plain(vec![7]);
        let plan = competing.confirm("work", vec![Change::Put("x".into(), f.clone())])?;
        let attempt = || competing.record(&plan, &[], "retry", "msg", |_| Ok(f.clone()));
        let lock = writer.write()?;
        let error = attempt().unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code()),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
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
            let plan = repo
                .confirm("work", vec![Change::Put("a".into(), file())])
                .unwrap();
            repo.record(&plan, &[], "r", "m", |_| Ok(file())).unwrap();
            panic!("did not stop");
        }
        for stage in ["objects", "ref", "reply"] {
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
                "recovery {stage} open+inspect+retry_us={}",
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
