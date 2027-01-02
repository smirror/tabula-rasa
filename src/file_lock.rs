use std::fs::File;

/// Wrap an already locked file. An unrelated concurrent spawn may still
/// reference the same open file description until exec. Explicitly unlock at
/// the end of the critical section rather than waiting for its last close.
pub(crate) struct FileLock(pub(crate) File);

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
