//! Closure proofs are local to an object epoch. A destructive mutation also
//! invalidates proofs for untouched ancestors of the affected object.
use crate::{Id, Repo};
use anyhow::{Result, ensure};

type Certificate = (String, i64, Option<String>);

fn proof_kind(kind: &str) -> &str {
    if kind == crate::store::COMMIT {
        "commit:moves-v1"
    } else {
        kind
    }
}

impl Repo {
    pub(crate) fn within_closure_bound(&self) -> Result<bool> {
        Ok(self.db.required::<usize>("meta", &["bound"])? <= self.closure_limit)
    }
    pub(crate) fn epoch(&self) -> Result<i64> {
        self.db.required("meta", &["epoch"])
    }
    pub(crate) fn check_epoch(&self, epoch: i64) -> Result<()> {
        ensure!(
            epoch == self.epoch()?,
            "object store changed during validation; retry"
        );
        Ok(())
    }
    pub(crate) fn certified(&self, epoch: i64, id: &str, kind: &str, prefix: &str) -> Result<bool> {
        let want = proof_kind(kind);
        Ok(self
            .db
            .get::<Certificate>("certified", &[id])?
            .is_some_and(|(k, e, p)| {
                e == epoch
                    && p.as_deref() == Some(prefix)
                    && (k == want || (want == "index" && k == "node"))
            }))
    }
    // Only after the complete walk succeeded. Chunks bound the lock duration
    // on first publication. A partial cache is safe; it is not a receipt.
    pub(crate) fn certify<'a>(
        &self,
        epoch: i64,
        objects: impl Iterator<Item = (&'a Id, &'a str, &'a str)>,
    ) -> Result<()> {
        let mut rows = objects.peekable();
        while rows.peek().is_some() {
            let tx = self.write()?;
            self.check_epoch(epoch)?;
            for (id, kind, prefix) in rows.by_ref().take(4096) {
                // Don't replace a stronger proof or infer one for another prefix.
                if let Some((k, e, Some(_))) = tx.get::<Certificate>("certified", &[id])?
                    && e == epoch
                    && !matches!(k.as_str(), "index" | "commit")
                {
                    continue;
                }
                tx.put("certified", &[id], &(proof_kind(kind), epoch, prefix))?;
            }
            tx.commit()?;
        }
        self.check_epoch(epoch)
    }
}
