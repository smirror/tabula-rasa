//! Negative results for the unstaged target only. These are disposable hints,
//! not tickets, decisions, or proof that a submission can be published.
use super::{Batch, Repo, Submission, Tip};
use anyhow::{Result, ensure};
use rusqlite::params;

pub(super) struct Skips {
    context: String,
    suppressed: usize,
    blocked: Vec<(String, String)>,
}

impl Skips {
    pub(super) fn remember(&mut self, item: &Submission) -> Result<()> {
        self.blocked
            .push((item.request.clone(), serde_json::to_string(item)?));
        Ok(())
    }

    pub(super) fn save(self, repo: &Repo, target: &str) -> Result<usize> {
        if !self.blocked.is_empty() {
            let tx = repo.write()?;
            repo.db.execute(
                "DELETE FROM queue_blocked WHERE target=? AND context<>?",
                params![target, self.context],
            )?;
            let mut insert = repo.db.prepare(
                "INSERT OR REPLACE INTO queue_blocked(target,request,payload,context)
                 VALUES(?,?,?,?)",
            )?;
            for (request, payload) in self.blocked {
                insert.execute(params![target, request, payload, self.context])?;
            }
            tx.commit()?;
        }
        Ok(self.suppressed)
    }
}

impl Repo {
    // Decisions are append-only, and review creates resolutions lazily. A new
    // answer to *any* ticket (including one with a different prefix) wakes all
    // comparisons. Newly received rewrite events also affect merge ancestry.
    fn queue_context(&self, expected: &Tip) -> Result<String> {
        let has_answers: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='resolutions')",
            [],
            |r| r.get(0),
        )?;
        let answers: i64 = if has_answers {
            self.db
                .query_row("SELECT count(*) FROM resolutions", [], |r| r.get(0))?
        } else {
            0
        };
        let rewrites: i64 = self.db.query_row(
            "SELECT count(*) FROM objects WHERE kind='rewrite'",
            [],
            |r| r.get(0),
        )?;
        Ok(serde_json::to_string(&(
            expected,
            self.epoch()?,
            answers,
            rewrites,
        ))?)
    }

    /// Pick work in batch order, omitting only a leading run of unchanged,
    /// unanswered conflicts. Use `batch` for the complete ticket diagnostics.
    pub fn ready_batch(&self, target: &str, limit: usize) -> Result<Batch> {
        ensure!((1..=256).contains(&limit), "batch size must be 1..256");
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS queue_blocked(
                target TEXT NOT NULL, request TEXT NOT NULL, payload TEXT NOT NULL,
                context TEXT NOT NULL, PRIMARY KEY(target,request)) WITHOUT ROWID;",
        )?;
        // Pin receipts and the answer revision together. Stamp new hints with
        // this *pre-review* context, never a later revision read during save.
        let tx = self.db.unchecked_transaction()?;
        let expected = self.tip(target)?;
        let context = self.queue_context(&expected)?;
        let pending: usize = self
            .db
            .query_row(
                "SELECT count(*) FROM submissions WHERE target=? AND adopted IS NULL",
                [target],
                |r| r.get::<_, i64>(0),
            )?
            .try_into()?;
        // The first miss might contribute a staged left. Even a cache hit
        // after it must go through normal dependency, limit and merge checks.
        let mut q = self.db.prepare(
            "SELECT payload FROM submissions
             WHERE target=?1 AND adopted IS NULL AND rowid >= (
                SELECT s.rowid FROM submissions s
                WHERE s.target=?1 AND s.adopted IS NULL AND NOT EXISTS (
                    SELECT 1 FROM queue_blocked b
                    WHERE b.target=s.target AND b.request=s.request
                      AND b.payload=s.payload AND b.context=?2)
                ORDER BY s.rowid LIMIT 1)
             ORDER BY rowid",
        )?;
        let todo = Self::decode_pending(q.query(params![target, context])?)?;
        tx.commit()?;
        let skips = Skips {
            context,
            suppressed: pending - todo.len(),
            blocked: vec![],
        };
        self.pick_batch(target, limit, expected, todo, Some(skips))
    }
}

#[test]
fn warmed_conflicts_wake_on_epoch_generation_and_an_answer_before_new_work() -> Result<()> {
    use crate::{Answer, Change, File};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub");
    let r = Repo::init(&path)?;
    let base = r.tip("main")?;
    let edit = |name: &str, key: &str| -> Result<Tip> {
        r.branch(name, &base.head)?;
        let file = File::plain(name.as_bytes().to_vec());
        let plan = r.confirm(name, vec![Change::Put(key.into(), file.clone())])?;
        r.record(&plan, &[], name, name, |_| Ok(file.clone()))
    };
    let target = edit("target", "x")?;
    let old = edit("old", "x")?;
    let fresh = edit("fresh", "y")?;
    r.submit("target", &old.head, "first", &[])?;
    r.submit("target", &old.head, "second", &[])?;
    let warm = r.ready_batch("target", 2)?;
    assert_eq!(warm.details.len(), 2);
    assert_eq!(r.ready_batch("target", 2)?.rows_suppressed, 2);
    assert_eq!(r.batch("target", 2)?.details.len(), 2);

    r.db.execute("UPDATE objects SET data=data WHERE id=?", [&old.head])?;
    assert_eq!(r.ready_batch("target", 2)?.rows_compared, 2);
    let tx = r.write()?;
    r.advance("target", &target, &target.head)?;
    tx.commit()?;
    let renewed = r.ready_batch("target", 2)?;
    let ticket = &renewed.details["first"].id;
    assert_ne!(ticket, &warm.details["first"].id);
    assert_eq!(r.ready_batch("target", 2)?.rows_suppressed, 2);

    // Another connection answers the oldest ticket. Its staged result also
    // makes the second conflict ready, before the new independent receipt.
    let other = Repo::open(&path)?;
    let answer = Answer::from([("x".into(), Some(r.read(&old.head, "x")?))]);
    other.resolve(ticket, &answer)?;
    other.submit("target", &fresh.head, "child", &["fresh".into()])?;
    other.submit("target", &fresh.head, "fresh", &[])?;
    let next = r.ready_batch("target", 2)?;
    assert_eq!(next.rows_suppressed, 0);
    assert_eq!(next.reused, ["first"]);
    assert_eq!(next.included, ["first", "second"]);
    assert_eq!(next.deferred, ["fresh"]);
    assert_eq!(next.waiting["child"], ["fresh"]);
    assert_eq!(next.candidate, r.batch("target", 2)?.candidate);
    let all = r.ready_batch("target", 4)?;
    assert_eq!(all.included, ["first", "second", "fresh", "child"]);
    assert_eq!(all.candidate, r.batch("target", 4)?.candidate);
    Ok(())
}
