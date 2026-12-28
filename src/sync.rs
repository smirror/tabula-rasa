//! Offline transport between trusted peers. No refs, commands or verification
//! receipts cross the boundary. Frames may arrive in any dependency order.
use crate::{
    Commit, Edit, Id, Origin, Repo, Rewrite, Tip,
    history::{Producers, REWRITE},
    store::{BLOB, COMMIT, MAX_BYTES, NODE, digest},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
};

mod delta;
mod manifest;
pub mod net;
mod series;
pub use delta::SyncReport;
pub use series::SeriesReport;

// Older clients cannot enforce mandatory history dependencies.
const MAGIC: &[u8; 8] = b"TABULA02";
pub(crate) const MAX_OBJECTS: usize = 2_000_000;
#[cfg(test)]
#[path = "sync_limits.rs"]
mod limits;
const MAX_TRANSFER: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Header {
    actor: Id,
    head: Id,
    // Lengths also make the transfer self-delimiting. The object ID includes the kind.
    objects: BTreeMap<Id, (String, usize)>,
}

/// Stage only verified, inert objects. A writer lock lasts for a bounded
/// local batch, never for an input read. Completion and rewrite publication
/// remain a separate all-or-nothing transaction.
#[derive(Default)]
struct FrameBatch<'a> {
    frames: Vec<(&'a str, Vec<u8>)>,
    bytes: usize,
}
impl<'a> FrameBatch<'a> {
    fn push(&mut self, repo: &Repo, kind: &'a str, body: Vec<u8>) -> Result<()> {
        self.bytes += body.len();
        self.frames.push((kind, body));
        if self.frames.len() >= 512 || self.bytes >= 2 * 1024 * 1024 {
            self.flush(repo)?;
        }
        Ok(())
    }
    fn flush(&mut self, repo: &Repo) -> Result<()> {
        if self.frames.is_empty() {
            return Ok(());
        }
        let tx = repo.write()?;
        for (kind, body) in self.frames.drain(..) {
            repo.put(kind, &body)?;
        }
        tx.commit()?;
        self.bytes = 0;
        Ok(())
    }
}

impl Repo {
    /// Count each object once, but validate every distinct node path.
    /// An export includes predecessors of
    /// rewritten versions, not unrelated work or local verification records.
    fn closure(
        &self,
        head: &str,
        events: &[(Id, Rewrite)],
        cached: Option<i64>,
    ) -> Result<BTreeMap<Id, (String, usize)>> {
        let producers = Producers::new(events)?;
        // Verified events may still be staged. Use their canonical bytes so
        // the receiver can validate the graph before taking a writer lock.
        let relations: BTreeMap<_, _> = events.iter().map(|(id, event)| (id, event)).collect();
        let mut required = BTreeSet::new();
        let mut pending = vec![(
            COMMIT,
            head.to_owned(),
            String::new(),
            None::<std::rc::Rc<str>>,
        )];
        let mut found = BTreeMap::<Id, (String, usize)>::new();
        // Only the first validated prefix per node is persisted. Remember
        // additional aliases for this walk, without counting extra objects.
        let mut prefixes = BTreeMap::<Id, String>::new();
        let mut aliases = BTreeSet::new();
        while let Some((kind, id, prefix, version)) = pending.pop() {
            if let Some((seen, _)) = found.get(&id) {
                ensure!(seen == kind, "dependency type mismatch");
                if kind != NODE
                    || prefixes[&id] == prefix
                    || !aliases.insert((id.clone(), prefix.clone()))
                {
                    continue;
                }
            }
            // A split's two outputs can be reached by different paths. Never
            // prune commit/event edges when provenance is present. Transfers
            // and explicit audits always enumerate their entire closure.
            if let Some(epoch) = cached
                && (matches!(kind, NODE | BLOB) || (kind == COMMIT && events.is_empty()))
                && self.certified(epoch, &id, kind, if kind == NODE { &prefix } else { "" })?
            {
                continue;
            }
            let body = if kind == REWRITE {
                let bytes = serde_json::to_vec(relations.get(&id).context("missing event")?)?;
                ensure!(digest(kind, &bytes) == id, "noncanonical rewrite");
                bytes
            } else {
                self.get(kind, &id)
                    .map_err(|e| crate::gap::Missing::locate(e, version.as_deref(), &prefix))?
            };
            match kind {
                COMMIT => {
                    let c: Commit = serde_json::from_slice(&body)?;
                    ensure!(c.parents.len() <= 2, "unsupported parents");
                    // A false move can silently distort later three-way comparisons.
                    // Check ordinary edges on full transfer/audit as well as on
                    // sparse admission. Rewrites compose edges and are checked below.
                    if c.origin == crate::Origin::Ordinary
                        && let Some(edges) = &c.renames
                        && !edges.is_empty()
                    {
                        let [parent] = c.parents.as_slice() else {
                            anyhow::bail!("move without a unique parent")
                        };
                        let old = self.commit(parent)?.snapshot;
                        let mut seen = BTreeSet::new();
                        let lookup = |version: &str, root: &str, path: &str| {
                            self.lookup_with(root, path, true, |key, prefix| {
                                self.node(key).map_err(|e| {
                                    crate::gap::Missing::locate(e, Some(version), prefix)
                                })
                            })
                        };
                        for (from, to) in edges {
                            let source =
                                lookup(parent, &old, from)?.context("absent move source")?;
                            ensure!(
                                seen.insert(from)
                                    && seen.insert(to)
                                    && lookup(parent, &old, to)?.is_none()
                                    && lookup(&id, &c.snapshot, from)?.is_none()
                                    && lookup(&id, &c.snapshot, to)? == Some(source),
                                "invalid move {from} -> {to}"
                            );
                        }
                    }
                    if let Some((rid, event)) = producers.get(&id, &c)? {
                        required.insert(rid.clone());
                        // Never expand from the first part of a split into a
                        // later, unrequested tip. Its event must be reachable
                        // from the chosen history independently.
                        if event.result.head == id {
                            pending.push((REWRITE, rid.clone(), String::new(), None));
                        }
                    }
                    pending.push((
                        NODE,
                        c.snapshot,
                        String::new(),
                        Some(std::rc::Rc::from(id.as_str())),
                    ));
                    pending.extend(
                        c.parents
                            .into_iter()
                            .map(|p| (COMMIT, p, String::new(), None)),
                    );
                }
                NODE => {
                    let n: crate::tree::Node = serde_json::from_slice(&body)?;
                    n.validate_at(&prefix)?;
                    if let Some(f) = n.file {
                        self.count(|s| s.closure_files += 1);
                        pending.push((BLOB, f.data, prefix.clone(), version.clone()));
                    }
                    for (edge, child) in n.children {
                        let mut path = prefix.clone();
                        path.push(edge.into());
                        pending.push((NODE, child, path, version.clone()));
                    }
                    prefixes.entry(id.clone()).or_insert(prefix);
                }
                REWRITE => {
                    let r: Rewrite = serde_json::from_slice(&body)?;
                    ensure!(
                        r.new.last() == Some(&r.result.head)
                            && r.old.last() == Some(&r.expected.head),
                        "invalid relation"
                    );
                    ensure!(
                        r.expected.generation.checked_add(1) == Some(r.result.generation),
                        "invalid rewrite generation"
                    );
                    let output = self.commit(&r.result.head)?;
                    ensure!(
                        output.author == r.actor
                            && output.operation == r.request
                            && output.origin == Origin::Rewrite(r.intent()?),
                        "rewrite producer mismatch"
                    );
                    let prior = self.commit(&r.expected.head)?;
                    ensure!(prior.parents.len() == 1, "invalid rewrite parent");
                    match &r.edit {
                        Edit::Split { .. } => {
                            ensure!(
                                r.old.len() == 1
                                    && r.new.len() == 2
                                    && output.parents == r.new[..1],
                                "invalid split dependency"
                            );
                            let first = self.commit(&r.new[0])?;
                            ensure!(
                                first.parents == prior.parents
                                    && first.author == r.actor
                                    && first.operation == r.request
                                    && first.origin == output.origin
                                    && output.snapshot == prior.snapshot,
                                "inconsistent split"
                            );
                        }
                        Edit::Squash { .. } => {
                            ensure!(
                                r.new.len() == 1
                                    && r.old.len() == 2
                                    && prior.parents == r.old[..1]
                                    && self.commit(&r.old[0])?.parents == output.parents
                                    && output.snapshot == prior.snapshot,
                                "invalid squash dependency"
                            );
                        }
                        Edit::Amend { draft, .. } => {
                            ensure!(
                                r.old.len() == 1
                                    && r.new.len() == 1
                                    && output.parents == prior.parents,
                                "invalid amend dependency"
                            );
                            if let Some(draft) = draft {
                                let input = self.commit(draft)?;
                                ensure!(
                                    input.parents == r.old && input.snapshot == output.snapshot,
                                    "invalid draft dependency"
                                );
                                pending.push((COMMIT, draft.clone(), String::new(), None));
                            } else {
                                ensure!(output.snapshot == prior.snapshot, "invalid amendment");
                            }
                        }
                        Edit::Undo { .. } => anyhow::bail!("undo is local only"),
                    }
                    self.validate_transformation(&r)?;
                    // New versions are already on the selected parent chain.
                    pending.extend(r.old.into_iter().map(|c| (COMMIT, c, String::new(), None)));
                }
                BLOB => {}
                _ => anyhow::bail!("unknown type"),
            }
            found.insert(id, (kind.to_owned(), body.len()));
            ensure!(found.len() <= self.closure_limit, "too many objects");
        }
        ensure!(
            required.iter().all(|rid| found.contains_key(rid)),
            "incomplete split; select its final version"
        );
        if let Some(epoch) = cached {
            // A fetch can append dependencies during the walk. If the bound
            // changed, leave no new certificates; the caller will count in full.
            // A series being validated inside its admission transaction may
            // read existing certificates but must not publish provisional ones.
            if self.db.is_autocommit() && self.within_closure_bound()? {
                self.certify(
                    epoch,
                    found
                        .iter()
                        .filter_map(|(id, (kind, _))| match kind.as_str() {
                            NODE => Some((id, NODE, prefixes[id].as_str())),
                            BLOB => Some((id, BLOB, "")),
                            COMMIT if events.is_empty() => Some((id, COMMIT, "")),
                            _ => None,
                        }),
                )?;
            }
        }
        Ok(found)
    }
    /// Explicit local full-history restore, never a fallback for sparse work.
    /// Copy only the selected closure into a *new* store. Unlike a bundle no
    /// single serialized inventory crosses a transport boundary. Keep object,
    /// count and total payload limits, and never copy authority or proofs.
    pub fn archive_local(&self, head: &str, path: impl AsRef<std::path::Path>) -> Result<usize> {
        let epoch = self.epoch()?;
        let required = self.closure(head, &self.relations()?, None)?;
        let total: u64 = required.values().map(|(_, len)| *len as u64).sum();
        ensure!(total <= MAX_TRANSFER, "archive too large");
        let fresh = Repo::init(path)?;
        let tx = fresh.write()?;
        for (id, (kind, _)) in &required {
            let body = self.get(kind, id)?;
            ensure!(fresh.put(kind, &body)? == *id, "invalid archive object");
        }
        fresh.audit_full(head)?;
        self.check_epoch(epoch)?;
        tx.commit()?;
        Ok(required.len())
    }

    /// Re-read every reachable object, bypassing all local certificates.
    pub fn audit_full(&self, head: &str) -> Result<()> {
        let epoch = self.epoch()?;
        self.closure(head, &self.relations()?, None)?;
        self.check_epoch(epoch)
    }
    pub(crate) fn require_complete(&self, head: &str) -> Result<i64> {
        let epoch = self.epoch()?;
        let events = self.relations()?;
        // A certificate proves the subtree is intact, not how many distinct
        // objects it shares with other branches. If the store as a whole can
        // exceed the cap, count the exact reachable union without pruning.
        if !self.within_closure_bound()? {
            self.closure(head, &events, None)?;
            self.check_epoch(epoch)?;
            return Ok(epoch);
        }
        self.closure(head, &events, Some(epoch))?;
        if !self.within_closure_bound()? {
            self.closure(head, &events, None)?;
        }
        self.check_epoch(epoch)?;
        Ok(epoch)
    }
    fn manifest(&self, head: &str) -> Result<Header> {
        let header = Header {
            actor: self.actor.clone(),
            head: head.into(),
            objects: self.closure(head, &self.relations()?, None)?,
        };
        header.validate(self.closure_limit)?;
        Ok(header)
    }
    /// Offline file or stream; the caller owns transport authentication.
    pub fn send(&self, head: &str, out: impl Write) -> Result<usize> {
        let header = self.manifest(head)?;
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, out);
        header.write(&mut out)?;
        for (id, (kind, _)) in &header.objects {
            out.write_all(id.as_bytes())?;
            out.write_all(&self.get(kind, id)?)?;
        }
        out.flush()?;
        Ok(header.objects.len())
    }
    /// Do not hold a DB write lock while waiting for input. A truncated stream
    /// can leave verified inert objects, but never a receipt, ref or rewrite.
    pub fn receive(&self, mut input: impl Read, request: &str) -> Result<Id> {
        let header = Header::read(&mut input, self.closure_limit)?;
        let sender = format!("receive:{}", header.actor);
        let (payload, _) = header.fingerprint("receive")?;
        self.replay(&sender, request, &payload)?;
        let mut relations = vec![];
        let mut seen = BTreeSet::new();
        let mut batch = FrameBatch::default();
        for _ in 0..header.objects.len() {
            let mut id = [0; 64];
            input.read_exact(&mut id)?;
            let id = String::from_utf8(id.to_vec())?;
            let (kind, size) = header.objects.get(&id).context("unexpected object")?;
            ensure!(seen.insert(id.clone()), "duplicate frame");
            // The complete inventory is bounded and validated before any body allocation.
            let mut body = vec![0; *size];
            input.read_exact(&mut body)?;
            ensure!(digest(kind, &body) == id, "corrupt frame");
            if kind == REWRITE {
                let event: Rewrite = serde_json::from_slice(&body)?;
                ensure!(
                    !matches!(event.edit, Edit::Undo { .. }),
                    "undo is local only"
                );
                ensure!(serde_json::to_vec(&event)? == body, "noncanonical event");
                relations.push((id, event));
            } else {
                batch.push(self, kind, body)?;
            }
        }
        ensure!(input.read(&mut [0])? == 0, "trailing bytes");
        batch.flush(self)?;
        // Validate a pinned local snapshot without blocking writers for the
        // entire history walk. If another writer wins, SQLite refuses the
        // promotion to a writer; the caller can retry with the same request.
        let tx = self.db.unchecked_transaction()?;
        let prior = self.replay(&sender, request, &payload)?;
        let mut events = self.relations()?;
        let existing: BTreeSet<_> = events.iter().map(|(id, _)| id.clone()).collect();
        let first_new = events.len();
        events.extend(
            relations
                .into_iter()
                .filter(|(id, _)| !existing.contains(id)),
        );
        ensure!(
            // Include existing producers: two valid but divergent bundles
            // must not poison unrelated histories by reusing a rewrite ID.
            self.closure(&header.head, &events, None)? == header.objects,
            "incomplete or unrelated graph"
        );
        // A receipt is not a proof that the prior delivery is still intact.
        for (_, event) in &events[first_new..] {
            self.put_json(REWRITE, event)?;
        }
        if let Some(prior) = prior {
            ensure!(prior.head == header.head, "wrong receive receipt");
        } else {
            self.remember(
                &sender,
                request,
                &payload,
                &Tip {
                    head: header.head.clone(),
                    generation: 0,
                },
            )?;
        }
        tx.commit()?;
        Ok(header.head)
    }
}
