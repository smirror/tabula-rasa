//! One opportunistic slot per listener, no connection or policy state. A
//! path, actor and epoch can all survive a partial copy. The new connection
//! must prove coverage of every indexed commit from its own physical store.
use super::Ancestry;
use crate::Repo;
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
            && cache.original_bytes <= BYTE_LIMIT
            && let Ok(mut slot) = self.0.try_lock()
            && slot.is_none()
        {
            *slot = Some(cache);
        }
        result
    }
}

impl Ancestry {
    fn matches(&self, repo: &Repo) -> Result<bool> {
        #[cfg(feature = "hub-trials")]
        let _phase = repo.prepare.phase("physical");
        // combine checks again before the first use and on return. A miss,
        // changed epoch or incomplete index falls back to ordered walks.
        Ok(repo.epoch()? == self.epoch
            && self
                .ordinary
                .covered(repo, self.epoch, self.entries.len())?
            && repo.epoch()? == self.epoch)
    }
}
