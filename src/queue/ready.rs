//! Negative results for the unstaged target only. These are disposable hints,
//! not tickets, decisions, or proof that a submission can be published.
use super::{Batch, Repo, Submission, Tip};
use anyhow::{Result, ensure};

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
            for (key, (_, context)) in tx.scan::<(String, String)>("queue_blocked", &[target])? {
                ensure!(key.len() == 2, "invalid queue hint key");
                if context != self.context {
                    tx.delete("queue_blocked", &[target, &key[1]])?;
                }
            }
            for (request, payload) in self.blocked {
                tx.put(
                    "queue_blocked",
                    &[target, &request],
                    &(payload, &self.context),
                )?;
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
        let answers = self.db.scan::<String>("resolutions", &[])?.len();
        let rewrites = self.db.object_ids(Some(crate::history::REWRITE))?.len();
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
        // Pin receipts and the answer revision together. Stamp new hints with
        // this *pre-review* context, never a later revision read during save.
        let tx = self.db.unchecked_transaction()?;
        let expected = self.tip(target)?;
        let context = self.queue_context(&expected)?;
        let pending = self.pending(target)?;
        // The first miss might contribute a staged left. Even a cache hit
        // after it must go through normal dependency, limit and merge checks.
        let mut suppressed = 0;
        for row in &pending {
            let hint = tx.get::<(String, String)>("queue_blocked", &[target, &row.request])?;
            if !hint.is_some_and(|(payload, stamp)| payload == row.payload && stamp == context) {
                break;
            }
            suppressed += 1;
        }
        let todo = Self::decode_pending(pending.into_iter().skip(suppressed))?;
        tx.commit()?;
        let skips = Skips {
            context,
            suppressed,
            blocked: vec![],
        };
        self.pick_batch(
            target,
            limit,
            expected,
            todo,
            super::Selection::Local,
            Some(skips),
        )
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
    let cached = r.ready_batch("target", 2)?;
    assert_eq!(cached.rows_suppressed, 2);
    assert_eq!(cached.rows_decoded, 0);
    assert_eq!(cached.rows_compared, 0);
    assert_eq!(r.batch("target", 2)?.details.len(), 2);

    let (kind, data) = r.db.object(&old.head)?.unwrap();
    r.db.replace_object(&old.head, &kind, &data)?;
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
