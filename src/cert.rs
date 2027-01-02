//! Closure proofs are local to an object epoch. A destructive mutation also
//! invalidates proofs for untouched ancestors of the affected object.
use crate::{Id, Repo};
use anyhow::{Result, ensure};

type Certificate = (String, i64, Option<String>);
const CHUNK: usize = 4096;

#[derive(Default)]
pub(crate) struct CertificateTail(Vec<(Id, &'static str, String)>);

impl CertificateTail {
    // The submission writer has rechecked the walk's epoch and replay status.
    pub(crate) fn stage(self, tx: &crate::kv::Transaction<'_>, epoch: i64) -> Result<()> {
        for (id, kind, prefix) in self.0 {
            stage_certificate(tx, epoch, &id, kind, &prefix)?;
        }
        Ok(())
    }
}

fn proof_kind(kind: &str) -> &str {
    if kind == crate::store::COMMIT {
        "commit:moves-v1"
    } else {
        kind
    }
}

fn stage_certificate(
    tx: &crate::kv::Transaction<'_>,
    epoch: i64,
    id: &Id,
    kind: &str,
    prefix: &str,
) -> Result<()> {
    // Don't replace a stronger proof or infer one for another prefix.
    if let Some((k, e, Some(_))) = tx.get::<Certificate>("certified", &[id])?
        && e == epoch
        && !matches!(k.as_str(), "index" | "commit")
    {
        return Ok(());
    }
    tx.put("certified", &[id], &(proof_kind(kind), epoch, prefix))
}

impl Repo {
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
    pub(crate) fn certify<'a, 'kind>(
        &self,
        epoch: i64,
        objects: impl Iterator<Item = (&'a Id, &'kind str, &'a str)>,
    ) -> Result<()> {
        let mut rows = objects.peekable();
        while rows.peek().is_some() {
            let tx = self.write()?;
            self.check_epoch(epoch)?;
            for (id, kind, prefix) in rows.by_ref().take(CHUNK) {
                stage_certificate(&tx, epoch, id, kind, prefix)?;
            }
            tx.commit()?;
        }
        self.check_epoch(epoch)
    }

    pub(crate) fn defer_certificates<'a>(
        &self,
        epoch: i64,
        objects: impl Iterator<Item = (&'a Id, &'static str, &'a str)>,
        tail: &mut CertificateTail,
    ) -> Result<()> {
        let mut rows = objects.peekable();
        let mut chunk = Vec::new();
        loop {
            chunk.extend(rows.by_ref().take(CHUNK));
            if rows.peek().is_none() {
                tail.0 = chunk
                    .into_iter()
                    .map(|(id, kind, prefix)| (id.clone(), kind, prefix.to_owned()))
                    .collect();
                return Ok(());
            }
            self.certify(epoch, chunk.drain(..))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defer_only_flushes_chunks_before_the_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::init(dir.path().join("db"))?;
        let epoch = repo.epoch()?;
        let ids: Vec<Id> = (0..4097).map(|i| format!("{i:064x}")).collect();
        let mut tail = CertificateTail::default();
        for (count, flushed) in [(4096, 0), (0, 0), (4097, 4096)] {
            repo.defer_certificates(
                epoch,
                ids[..count].iter().map(|id| (id, "node", "ab")),
                &mut tail,
            )?;
            assert_eq!(tail.0.len(), count - flushed);
            for ((id, kind, prefix), expected) in tail.0.iter().zip(&ids[flushed..count]) {
                assert_eq!(id, expected);
                assert_eq!((*kind, prefix.as_str()), ("node", "ab"));
            }
            for (i, id) in ids.iter().enumerate() {
                assert_eq!(repo.certified(epoch, id, "node", "ab")?, i < flushed);
            }
        }
        Ok(())
    }

    #[test]
    fn dropping_writer_rolls_back_staged_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::init(dir.path().join("db"))?;
        let epoch = repo.epoch()?;
        let id = "a".repeat(64);
        let mut tail = CertificateTail::default();
        repo.defer_certificates(epoch, std::iter::once((&id, "node", "ab")), &mut tail)?;
        {
            let tx = repo.write()?;
            tail.stage(&tx, epoch)?;
            assert!(tx.get::<Certificate>("certified", &[&id])?.is_some());
        }
        assert!(!repo.certified(epoch, &id, "node", "ab")?);
        Ok(())
    }
}
