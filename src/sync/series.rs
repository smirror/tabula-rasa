//! Receiver-driven delivery of single-parent work after an agreed immutable
//! base. The wire description contains path transitions, not a full inventory.
//! Never transmit a ref, a certificate or a command from the author.
#[cfg(test)]
#[path = "series_tests.rs"]
mod tests;

use super::{FrameBatch, MAX_TRANSFER};
use crate::{
    Commit, Edit, Id, Origin, Repo, Rewrite,
    history::{Producers, REWRITE},
    store::{BLOB, COMMIT, MAX_BYTES},
    tree::{Index, Patch},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize)]
pub struct SeriesReport {
    pub base: Id,
    pub head: Id,
    pub complete: bool,
    pub replay: bool,
    pub commits: usize,
    pub edits: usize,
    pub changed_paths: usize,
    /// JSON envelope including commits, edits and path declarations.
    pub manifest_bytes: usize,
    pub history_bytes: usize,
    pub path_bytes: usize,
    pub need_bytes: usize,
    pub blob_bytes: usize,
    pub blobs: usize,
    pub remaining: usize,
}

#[derive(Serialize, Deserialize)]
struct Step {
    commit: Commit,
    before: Index,
    after: Index,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Series {
    steps: BTreeMap<Id, Step>,
    edits: BTreeMap<Id, Rewrite>,
}

pub(super) struct Delivery<'a> {
    pub sender: &'a str,
    pub base: &'a str,
    pub head: &'a str,
    pub request: &'a str,
    pub max_blobs: Option<usize>,
}

impl Series {
    pub(super) fn outputs(&self) -> BTreeSet<&str> {
        self.steps
            .values()
            .flat_map(|s| s.after.values().map(|f| f.data.as_str()))
            .collect()
    }

    fn check_limit(&self, limit: usize) -> Result<()> {
        ensure!(
            self.steps.len() + self.edits.len() + self.outputs().len() <= limit,
            "too many objects in series"
        );
        Ok(())
    }

    // Verify exact membership independently of the sender's walk. Even a
    // valid extra branch must not install a successor for an unrelated task.
    fn validate_membership(&self, base: &str, head: &str) -> Result<()> {
        let events: Vec<_> = self
            .edits
            .iter()
            .map(|(id, event)| (id.clone(), event.clone()))
            .collect();
        let producers = Producers::new(&events)?;
        let mut pending = vec![head];
        let mut seen = BTreeSet::new();
        let mut edits = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if id == base || !seen.insert(id) {
                continue;
            }
            let step = self
                .steps
                .get(id)
                .with_context(|| format!("missing series dependency {id}"))?;
            pending.extend(step.commit.parents.iter().map(String::as_str));
            if let Some((key, event)) = producers.get(id, &step.commit)?
                && edits.insert(key)
            {
                pending.extend(event.old.iter().map(String::as_str));
                if let Edit::Amend {
                    draft: Some(draft), ..
                } = &event.edit
                {
                    pending.push(draft);
                }
                ensure!(
                    event.new.iter().all(|id| self.steps.contains_key(id)),
                    "rewrite crosses series boundary"
                );
            }
        }
        ensure!(
            seen.len() == self.steps.len() && edits.len() == self.edits.len(),
            "unrelated branch or rewrite"
        );
        Ok(())
    }
}

impl Step {
    fn patch(&self, hub: &Repo, parent: &str) -> Result<Patch> {
        let mut patch = Patch::new();
        for path in self.before.keys().chain(self.after.keys()) {
            if patch.contains_key(path) {
                continue;
            }
            let old = hub.entry_at(parent, path)?;
            ensure!(
                old.as_ref() == self.before.get(path),
                "wrong previous entry: {path}"
            );
            let new = self.after.get(path).cloned();
            ensure!(old != new, "redundant path change: {path}");
            patch.insert(path.clone(), new);
        }
        // A direct record can move an entry but cannot silently replace its
        // contents. Rewrites instead carry the original input commits/edges.
        if self.commit.origin == Origin::Ordinary {
            let mut seen = BTreeSet::new();
            for (src, dst) in self
                .commit
                .renames
                .as_ref()
                .context("missing move information")?
            {
                ensure!(
                    seen.insert(src)
                        && seen.insert(dst)
                        && self.before.contains_key(src)
                        && !self.after.contains_key(src)
                        && !self.before.contains_key(dst)
                        && self.after.get(dst) == self.before.get(src),
                    "invalid move {src} -> {dst}"
                );
            }
        }
        Ok(patch)
    }
}
impl Repo {
    pub(super) fn describe_series(&self, base: &str, head: &str) -> Result<Series> {
        let events = self.relations()?;
        let producers = Producers::new(&events)?;
        let mut series = Series::default();
        let mut pending = vec![head.to_owned()];
        let mut bytes = 0;
        while let Some(id) = pending.pop() {
            if id == base || series.steps.contains_key(&id) {
                continue;
            }
            let commit = self
                .commit(&id)
                .with_context(|| format!("need commit {id} before base {base}"))?;
            ensure!(
                commit.parents.len() == 1,
                "expected a work series rooted at {base}, got {} parent(s) for {id}",
                commit.parents.len()
            );
            // A compact series carries typed commits, not their original
            // encoding. Never send a representation that changes the ID.
            if crate::store::digest(COMMIT, &serde_json::to_vec(&commit)?) != id {
                return Err(crate::error::failure(
                    crate::ErrorCode::UnsupportedFormat,
                    "commit requires a byte-preserving full bundle",
                ));
            }
            let parent = &commit.parents[0];
            pending.push(parent.clone());
            if let Some((key, event)) = producers.get(&id, &commit)?
                && !series.edits.contains_key(key)
            {
                pending.extend(event.old.iter().cloned());
                if let Edit::Amend {
                    draft: Some(draft), ..
                } = &event.edit
                {
                    pending.push(draft.clone());
                }
                bytes += serde_json::to_vec(event)?.len();
                series.edits.insert(key.clone(), event.clone());
            }
            let [before, after] = self
                .changed_indexes(&self.commit(parent)?.snapshot, &commit.snapshot)
                .with_context(|| format!("need paths for transition {parent} -> {id}"))?;
            let step = Step {
                commit,
                before,
                after,
            };
            bytes += serde_json::to_vec(&step)?.len();
            ensure!(
                bytes <= MAX_BYTES && series.steps.len() < self.transfer_limit,
                "series too large"
            );
            series.steps.insert(id, step);
        }
        for edit in series.edits.values() {
            ensure!(
                edit.new.iter().all(|id| series.steps.contains_key(id)),
                "incomplete rewrite; include the final output"
            );
        }
        series.check_limit(self.transfer_limit)?;
        Ok(series)
    }

    /// A failed or interrupted transfer can retain only a request binding and
    /// immutable payloads. Only a complete, independently checked history is
    /// admitted. Augment missing data explicitly; never fall back to full sync.
    pub fn sync_since(
        &self,
        source: &Repo,
        base: &str,
        head: &str,
        request: &str,
        max_blobs: Option<usize>,
    ) -> Result<SeriesReport> {
        source.require_source()?;
        self.receive_series(
            Delivery {
                sender: &source.actor,
                base,
                head,
                request,
                max_blobs,
            },
            || source.describe_series(base, head),
            |id| source.get(BLOB, id),
        )
    }

    pub(super) fn receive_series(
        &self,
        delivery: Delivery<'_>,
        describe: impl FnOnce() -> Result<Series>,
        mut read: impl FnMut(&str) -> Result<Vec<u8>>,
    ) -> Result<SeriesReport> {
        let Delivery {
            sender,
            base,
            head,
            request,
            max_blobs,
        } = delivery;
        crate::check_path(request)?;
        ensure!(
            self.actor != sender && base != head,
            "expected independent stores and nonempty work"
        );
        let limit = max_blobs.unwrap_or(usize::MAX);
        ensure!(limit > 0, "positive --max-blobs required");
        let key = [sender, request];
        let tx = self.write()?;
        let replay = match self
            .db
            .get::<(String, String, bool)>("series_requests", &key)?
        {
            Some((prior_base, prior_head, done)) => {
                ensure!(
                    prior_base == base && prior_head == head,
                    "series request reused with another base or head"
                );
                done
            }
            None => {
                self.db
                    .insert("series_requests", &key, &(base, head, false))?;
                false
            }
        };
        tx.commit()?;
        let epoch = self
            .require_complete(base)
            .map_err(|e| crate::gap::Need::for_operation(e, "push-base", base))
            .with_context(|| {
                format!("receiver must restore base {base}; retry sync-since with the same IDs")
            })?;
        let series=describe().with_context(||{
            format!("supply the indicated dependencies on the source; retry {request} from {base} to {head}")
        })?;
        series.check_limit(self.transfer_limit)?;
        series.validate_membership(base, head)?;
        let manifest_bytes = serde_json::to_vec(&(sender, request, base, head, &series))?.len();
        ensure!(manifest_bytes <= MAX_BYTES, "series manifest exceeds limit");
        let mut report = SeriesReport {
            base: base.into(),
            head: head.into(),
            complete: false,
            replay,
            commits: series.steps.len(),
            edits: series.edits.len(),
            changed_paths: 0,
            manifest_bytes,
            history_bytes: 0,
            path_bytes: 0,
            need_bytes: 0,
            blob_bytes: 0,
            blobs: 0,
            remaining: 0,
        };
        let mut dependencies = BTreeMap::new();
        for (id, step) in &series.steps {
            report.history_bytes += serde_json::to_vec(&step.commit)?.len();
            report.path_bytes += serde_json::to_vec(&(&step.before, &step.after))?.len();
            report.changed_paths += step
                .before
                .keys()
                .chain(step.after.keys())
                .collect::<BTreeSet<_>>()
                .len();
            for (path, file) in &step.after {
                dependencies.entry(&file.data).or_insert((id, path));
            }
        }
        for edit in series.edits.values() {
            report.history_bytes += serde_json::to_vec(edit)?.len();
        }
        let mut needed = vec![];
        for (id, location) in dependencies {
            if self.db.contains("objects", &[id])? {
                self.get(BLOB, id)
                    .with_context(|| format!("repair receiver body {id}; retry {request}"))?;
            } else {
                needed.push((id, location));
            }
        }
        report.need_bytes =
            serde_json::to_vec(&needed.iter().map(|x| x.0).collect::<Vec<_>>())?.len();
        report.remaining = needed.len().saturating_sub(limit);
        let mut batch = FrameBatch::default();
        for (id, (version, path)) in needed.into_iter().take(limit) {
            let body = match read(id) {
                Ok(body) => body,
                Err(error) => {
                    // Preserve verified progress across an interrupted stream.
                    batch.flush(self)?;
                    return Err(error).with_context(|| {
                        format!("supply {version}:{path} on source; retry {request}")
                    });
                }
            };
            report.blob_bytes += body.len();
            report.blobs += 1;
            ensure!(
                report.blob_bytes as u64 <= MAX_TRANSFER,
                "series payload exceeds limit"
            );
            ensure!(body.len() <= MAX_BYTES, "oversize object");
            ensure!(crate::store::digest(BLOB, &body) == *id, "wrong body");
            batch.push(self, BLOB, body)?;
        }
        // Retries after a partial delivery or a crash just before admission
        // must not fetch the last verified bodies again.
        batch.flush(self)?;
        if report.remaining > 0 {
            return Ok(report);
        }
        self.admit_series(&series, epoch, sender, request, base, head)?;
        report.complete = true;
        Ok(report)
    }

    fn admit_series(
        &self,
        series: &Series,
        epoch: i64,
        sender: &str,
        request: &str,
        base: &str,
        head: &str,
    ) -> Result<()> {
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        let mut children = BTreeMap::<&str, Vec<&Id>>::new();
        for (id, step) in &series.steps {
            let [parent] = &step.commit.parents[..] else {
                anyhow::bail!("expected one parent")
            };
            children.entry(parent).or_default().push(id);
        }
        let mut stack = vec![base];
        let mut admitted = 0;
        while let Some(parent) = stack.pop() {
            let Some(ids) = children.remove(parent) else {
                continue;
            };
            let snapshot = self.commit(parent)?.snapshot;
            for id in ids {
                let step = &series.steps[id];
                let patch = step.patch(self, &snapshot)?;
                ensure!(
                    self.patch(&snapshot, &patch)? == step.commit.snapshot,
                    "incorrect inherited paths at {id}"
                );
                ensure!(
                    self.put_series_commit(&step.commit, sender)? == *id,
                    "incorrect commit {id}"
                );
                stack.push(id);
                admitted += 1;
            }
        }
        ensure!(
            children.is_empty()
                && admitted == series.steps.len()
                && series.steps.contains_key(head),
            "unrelated or missing parent"
        );
        for (id, event) in &series.edits {
            ensure!(self.put_json(REWRITE, event)? == *id, "invalid rewrite");
        }
        // Revalidate dependencies using local objects only.
        self.require_complete(head)?;
        let key = [sender, request];
        ensure!(
            self.db
                .get::<(String, String, bool)>("series_requests", &key)?
                .is_some_and(|(b, h, _)| b == base && h == head),
            "lost delivery binding"
        );
        self.db.put("series_requests", &key, &(base, head, true))?;
        #[cfg(test)]
        tests::stop("before");
        tx.commit()?;
        #[cfg(test)]
        tests::stop("after");
        Ok(())
    }
}
