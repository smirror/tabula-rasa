//! First admission is immutable, even if GC later removes the commit bytes.
use crate::{Commit, Id, Repo, kv::Db, store::COMMIT};
use anyhow::{Result, ensure};

pub(crate) struct Admission<'a>(Option<&'a str>);

impl Admission<'_> {
    pub(crate) const ANONYMOUS: Self = Self(None);

    pub(crate) fn record(self, repo: &Repo, kind: &str, id: &str) -> Result<()> {
        if kind == COMMIT
            && repo.tracks_delivery()?
            && !repo.db.contains("hub_deliveries", &[id])?
        {
            repo.db.put("hub_deliveries", &[id], &self.0)?;
        }
        Ok(())
    }
}

impl Repo {
    pub(crate) fn put_series_commit(&self, commit: &Commit, sender: &str) -> Result<Id> {
        // Only the managed transport binds the series sender to a principal.
        let admission = Admission(self.session().map(|_| sender));
        self.put_with_admission(COMMIT, &serde_json::to_vec(commit)?, admission)
    }
}

/// Migration restores the original ledger first. Never fill a gap with NULL.
pub(crate) fn verify_import(db: &Db, tracked: bool, kind: &str, id: &str) -> Result<()> {
    if tracked && kind == COMMIT {
        ensure!(
            db.contains("hub_deliveries", &[id])?,
            "missing delivery record"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Prepared, digest};

    fn sender(repo: &Repo, id: &str) -> Result<Option<String>> {
        repo.db.required("hub_deliveries", &[id])
    }

    #[test]
    fn anonymous_first_admission_survives_replay_and_reimport() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("db"))?;
        let head = repo.tip("main")?.head;
        let mut commit = repo.commit(&head)?;
        commit.message = "unmanaged".into();
        let id = repo.put_series_commit(&commit, "hub/alice")?;
        let body = serde_json::to_vec(&commit)?;
        for key in [&head, &id] {
            assert_eq!(sender(&repo, key)?, None);
        }
        repo.put_with_admission(COMMIT, &body, Admission(Some("hub/alice")))?;
        assert_eq!(sender(&repo, &id)?, None);
        assert!(repo.db.remove_object(&id)?);
        repo.put_with_admission(COMMIT, &body, Admission(Some("hub/bob")))?;
        assert_eq!(sender(&repo, &id)?, None);
        Ok(())
    }

    #[test]
    fn enrollment_rolls_back_with_object_and_preserves_first_sender() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("db"))?;
        let mut commit = repo.commit(&repo.tip("main")?.head)?;
        commit.message = "new".into();
        let body = serde_json::to_vec(&commit)?;
        let id = digest(COMMIT, &body);
        let bound = repo.db.required::<i64>("meta", &["bound"])?;
        repo.db.fail_next("hub_deliveries");
        assert!(repo.put(COMMIT, &body).is_err());
        assert!(!repo.db.contains("objects", &[&id])?);
        {
            let _tx = repo.write()?;
            repo.put_with_admission(COMMIT, &body, Admission(Some("hub/alice")))?;
            verify_import(&repo.db, true, COMMIT, &id)?;
        }
        assert!(!repo.db.contains("objects", &[&id])?);
        assert_eq!(repo.db.required::<i64>("meta", &["bound"])?, bound);
        assert!(verify_import(&repo.db, true, COMMIT, &id).is_err());
        repo.put_with_admission(COMMIT, &body, Admission(Some("hub/bob")))?;
        assert!(repo.db.remove_object(&id)?);
        Prepared::store_all(&repo, std::iter::once(Prepared::new(COMMIT, body)?))?;
        assert_eq!(sender(&repo, &id)?.as_deref(), Some("hub/bob"));
        Ok(())
    }
}
