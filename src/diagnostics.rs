//! Non-destructive probes for the standalone experiments. Keep these scans outside
//! measured operations; none of the results authorize reclamation.
use crate::{Id, Repo};
use anyhow::{Context, Result, ensure};
use serde::de::IgnoredAny;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

type Inventory = BTreeMap<Id, (String, i64)>;

impl Repo {
    /// Object address to (kind, payload bytes), plus the insertion upper bound.
    #[doc(hidden)]
    pub fn diagnostic_inventory(&self) -> Result<(Inventory, i64)> {
        let tx = self.db.unchecked_transaction()?;
        let mut objects = BTreeMap::new();
        for id in self.db.object_ids(None)? {
            let (kind, data) = self.db.object(&id)?.context("missing object")?;
            objects.insert(id, (kind, data.len() as i64));
        }
        let bound = self.db.required("meta", &["bound"])?;
        tx.commit()?;
        Ok((objects, bound))
    }

    /// Request IDs in durable receipt order, paired with whether still pending.
    #[doc(hidden)]
    pub fn diagnostic_submissions(&self, target: &str) -> Result<Vec<(String, bool)>> {
        let mut rows = self
            .db
            .scan::<(IgnoredAny, IgnoredAny, i64)>("submissions", &[target])?;
        rows.sort_unstable_by_key(|(_, (_, _, seq))| *seq);
        rows.into_iter()
            .map(|(mut key, _)| {
                ensure!(key.len() == 2, "invalid submission key");
                let request = key.pop().unwrap();
                let status = self.status(target, &request)?.context("missing receipt")?;
                Ok((request, status.is_pending()))
            })
            .collect()
    }

    /// Simulate object loss only in a private disposable checkpoint. The caller
    /// cannot select an existing target, or remove anything from the source.
    #[doc(hidden)]
    pub fn diagnostic_recovery<T>(
        &self,
        omitted: &[&str],
        check: impl FnOnce(&Repo, Duration) -> Result<T>,
    ) -> Result<T> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("copy");
        self.checkpoint(&path)?;
        let copy = Repo::open(&path)?;
        let start = Instant::now();
        let tx = copy.write()?;
        for id in omitted {
            copy.db.delete("certified", &[id])?;
            ensure!(copy.db.remove_object(id)?, "unknown object");
        }
        tx.commit()?;
        let elapsed = start.elapsed();
        drop(copy);
        let reopened = Repo::open(&path)?;
        check(&reopened, elapsed)
    }
}
