//! One opportunistic slot per listener, no connection or policy state. A
//! path, actor and epoch can all survive a partial copy. Validate every
//! cached input byte under one SQLite snapshot before reusing the DAG.
use super::{Ancestry, HISTORY_CAPACITY};
use crate::{Repo, store::COMMIT};
use anyhow::Result;
use std::sync::Mutex;

const BYTE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct HistorySlot(Mutex<Option<Ancestry>>);

impl HistorySlot {
    pub(crate) fn with_verified<T>(
        &self,
        repo: &Repo,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let prior = self.0.try_lock().ok().and_then(|mut slot| slot.take());
        if let Some(cache) = prior
            && cache.matches(repo).unwrap_or(false)
        {
            repo.ancestry.replace(cache);
        }
        let result = work();
        let cache = repo.ancestry.take();
        if result.is_ok()
            && !cache.entries.is_empty()
            && cache.entries.len() == cache.originals.len()
            && let Ok(mut slot) = self.0.try_lock()
            && slot.is_none()
        {
            *slot = Some(cache);
        }
        result
    }
}

impl Ancestry {
    pub(super) fn remember(&mut self, id: &str, bytes: Vec<u8>) {
        self.original_bytes += bytes.len();
        if self.original_bytes <= BYTE_LIMIT {
            self.originals.insert(id.into(), bytes);
        }
    }

    fn matches(&self, repo: &Repo) -> Result<bool> {
        #[cfg(feature = "hub-trials")]
        let _phase = repo.prepare.phase("physical");
        // A destructive write during or after this read changes the epoch
        // checked by combine before lookup and again on return. A miss, busy
        // reader, foreign copy or excessive scan falls back to ordered walks.
        if repo.epoch()? != self.epoch {
            return Ok(false);
        }
        let mut q = repo
            .db
            .prepare("SELECT id,data FROM objects WHERE kind=? LIMIT ?")?;
        let mut rows = q.query((COMMIT, 2 * HISTORY_CAPACITY as i64))?;
        let mut remaining = self.originals.len();
        let mut scanned = 0;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            let data = row.get_ref(1)?.as_blob()?;
            repo.account_read(COMMIT, data.len());
            scanned += data.len();
            if scanned > 2 * BYTE_LIMIT {
                return Ok(false);
            }
            if let Some(original) = self.originals.get(id) {
                if data != original {
                    return Ok(false);
                }
                remaining -= 1;
                if remaining == 0 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}
