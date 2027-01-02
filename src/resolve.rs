//! Resolve immutable inbox comparisons, never refs. A decision covers exactly
//! the disputed entries. The remainder is recomputed on every new comparison.
use crate::{
    Candidate, Commit, File, Id, Origin, Repo, Submission, Tip,
    store::{BLOB, COMMIT, digest},
    tree::{Index, Patch},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod managed;

const CONFLICT: &str = "conflict";
const DECISION: &str = "decision";

pub type Answer = BTreeMap<String, Option<File<Vec<u8>>>>;
pub(crate) type Moves = BTreeSet<(String, String)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    Content,
    AddAdd,
    DeleteModify,
    Rename,
    Namespace,
    ParallelAmend,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ConflictPath<T> {
    pub kind: ConflictKind,
    pub base: Option<File<T>>,
    pub left: Option<File<T>>,
    pub right: Option<File<T>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Conflict {
    pub id: Id,
    pub base: Id,
    pub left: Id,
    pub right: Id,
    pub left_moves: Moves,
    pub right_moves: Moves,
    pub paths: BTreeMap<String, ConflictPath<Vec<u8>>>,
}

pub(crate) enum Combination {
    Ready(Id, Id),
    Blocked(Box<MergePlan>, Answer),
    NoBase(BaseIssue),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BaseIssue {
    Disjoint,
    Multiple,
}
impl BaseIssue {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Disjoint => "no common merge base: disjoint histories",
            Self::Multiple => "ambiguous merge base: multiple common ancestors",
        }
    }
}

pub(crate) enum Review {
    Reused(Id, Vec<String>),
    Pending(Conflict),
}

pub(crate) struct MergeBase {
    pub base: Id,
    pub left_moves: Moves,
    pub right_moves: Moves,
    pub parallel_amend: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct MergePlan {
    pub base: Id,
    pub patch: Patch,
    pub paths: BTreeMap<String, ConflictPath<Id>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    namespace: Option<Id>,
    left_moves: Moves,
    right_moves: Moves,
}

impl MergePlan {
    pub fn reason(&self, left: &str, right: &str) -> String {
        let names = self.paths.keys().cloned().collect::<Vec<_>>().join(", ");
        format!(
            "conflict: {names}; base={}, left={left}, right={right}",
            self.base
        )
    }
}

// The staged left can already contain ready submissions, including prerequisites.
// Bind them to the answer even if other items later enter the queue.
#[derive(Serialize, Deserialize)]
pub(crate) struct Ticket {
    pub target: String,
    pub expected: Tip,
    pub left: Id,
    pub prefix: Vec<Submission>,
    pub item: Submission,
    pub plan: Box<MergePlan>,
}

impl Ticket {
    // Retirement doesn't advance the tip. Check the entire staged comparison
    // under the same writer that records or reuses the decision.
    fn check_pending(&self, repo: &Repo) -> Result<()> {
        for item in self.prefix.iter().chain([&self.item]) {
            repo.pending_receipt(&self.target, item)?;
        }
        Ok(())
    }

    // A different target generation needs a fresh candidate and proof. Only
    // the decision is portable, and only across identical conflict inputs.
    fn key(&self) -> Result<Id> {
        let plan = &self.plan;
        let inputs = (
            &self.target,
            &self.item,
            &plan.base,
            &plan.patch,
            &plan.paths,
            &plan.left_moves,
            &plan.right_moves,
        );
        // Only absent left endpoints need the stronger key. Existing content
        // decisions remain replayable; old unguarded absence decisions do not.
        let bytes = match &plan.namespace {
            None => serde_json::to_vec(&inputs)?,
            Some(namespace) => serde_json::to_vec(&(inputs, namespace))?,
        };
        Ok(digest("comparison", &bytes))
    }
}

// Accept only aligned, distinct substitutions. No insertions, arbitrary
// binary data, mode changes, changed line endings or moves of existing lines.
pub(crate) fn distinct_lines(base: &[u8], left: &[u8], right: &[u8]) -> Option<Vec<u8>> {
    let lines = |bytes: &[u8]| {
        bytes.len() <= 1024 * 1024
            && std::str::from_utf8(bytes).is_ok()
            && !bytes
                .iter()
                .any(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\t'))
            && bytes.ends_with(b"\n") == base.ends_with(b"\n")
    };
    if ![base, left, right].into_iter().all(lines) {
        return None;
    }
    let mut old = BTreeSet::new();
    for line in base.split_inclusive(|b| *b == b'\n') {
        if !old.insert(line) {
            return None;
        }
    }
    let mut l = left.split_inclusive(|b| *b == b'\n');
    let mut r = right.split_inclusive(|b| *b == b'\n');
    let mut out = Vec::new();
    for a in base.split_inclusive(|b| *b == b'\n') {
        let (l, r) = (l.next()?, r.next()?);
        let line = match (a == l, a == r) {
            (true, true) => a,
            (false, true) if !old.contains(l) => l,
            (true, false) if !old.contains(r) => r,
            _ => return None,
        };
        out.extend_from_slice(line);
    }
    (l.next().is_none() && r.next().is_none()).then_some(out)
}

// Deletion of the same path on both sides is not agreement when one side
// moved it. Include the entire connected move, not just the shared endpoint.
fn disputed_moves(
    common: &MergeBase,
    [base, left, right]: &[Index; 3],
    paths: &mut BTreeMap<String, ConflictKind>,
) {
    let mut graph = BTreeMap::<_, Vec<_>>::new();
    let mut pending = vec![];
    for (moves, peers, ours, theirs) in [
        (&common.left_moves, &common.right_moves, left, right),
        (&common.right_moves, &common.left_moves, right, left),
    ] {
        let touched: BTreeSet<_> = peers.iter().flat_map(|(a, b)| [a, b]).collect();
        for edge @ (from, to) in moves {
            graph.entry(from).or_default().push(to);
            graph.entry(to).or_default().push(from);
            for p in [from, to] {
                let conflict = if peers.contains(edge) {
                    ours.get(p) != theirs.get(p)
                } else {
                    touched.contains(p) || base.get(p) != theirs.get(p)
                };
                if conflict || paths.contains_key(p) {
                    pending.push(p);
                }
            }
        }
    }
    while let Some(p) = pending.pop() {
        if let Some(next) = graph.remove(p) {
            paths.entry(p.clone()).or_insert(ConflictKind::Rename);
            pending.extend(next);
        }
    }
}

fn namespace_guard(
    base: &Index,
    left: &Index,
    paths: &BTreeMap<String, ConflictPath<Id>>,
) -> Result<Option<Id>> {
    // An absent endpoint might be a directory or below a file. Bind
    // the decision to those blockers too, without making them editable.
    // The fixed base plus left-side differences is exact even when the
    // comparison walk pruned common subtrees.
    let mut missing = paths
        .iter()
        .filter(|(_, entry)| entry.left.is_none())
        .peekable();
    if missing.peek().is_none() {
        return Ok(None);
    }
    let mut neighbors = BTreeMap::new();
    for (p, _) in missing {
        let prefix = format!("{p}/");
        let descendants = [base, left].into_iter().flat_map(|index| {
            index
                .range(prefix.clone()..)
                .take_while(|(path, _)| path.starts_with(&prefix))
                .map(|(path, _)| path.as_str())
        });
        let ancestors = p.match_indices('/').map(|(end, _)| &p[..end]);
        for path in ancestors.chain(descendants) {
            if base.get(path) != left.get(path) {
                neighbors.insert(path, left.get(path));
            }
        }
    }
    Ok(Some(digest("namespace", &serde_json::to_vec(&neighbors)?)))
}

impl Repo {
    fn contents(&self, entry: &File<Id>) -> Result<File<Vec<u8>>> {
        Ok(File {
            data: self.get(BLOB, &entry.data)?,
            executable: entry.executable,
        })
    }

    pub(crate) fn compare(
        &self,
        common: MergeBase,
        indexes: [Index; 3],
        tips: [&str; 2],
    ) -> Result<(MergePlan, Answer)> {
        let mut blocked = BTreeMap::new();
        let [base, left, right] = &indexes;
        // Cross-branch file/directory collisions must be held here, not
        // mistaken for a storage error that stops unrelated submissions.
        for (files, peers) in [(left, right), (right, left)] {
            for path in files.keys() {
                for (end, _) in path.match_indices('/') {
                    let parent = &path[..end];
                    if peers.contains_key(parent)
                        && files.get(path) != base.get(path)
                        && peers.get(parent) != base.get(parent)
                    {
                        blocked.insert(parent.into(), ConflictKind::Namespace);
                        blocked.insert(path.clone(), ConflictKind::Namespace);
                    }
                }
            }
        }
        disputed_moves(&common, &indexes, &mut blocked);
        let mut patch = Patch::new();
        let mut automatic = Answer::new();
        for p in base.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
            let (a, l, r) = (base.get(p), left.get(p), right.get(p));
            if blocked.contains_key(p) || a == r || l == r {
                continue;
            }
            if a == l {
                patch.insert(p.clone(), r.cloned());
                continue;
            }
            let kind = match (a, l, r) {
                _ if common.parallel_amend => ConflictKind::ParallelAmend,
                (None, _, _) => ConflictKind::AddAdd,
                (_, None, _) | (_, _, None) => ConflictKind::DeleteModify,
                (Some(a), Some(l), Some(r)) => {
                    let read = |version: &str, id: &str| {
                        self.get(BLOB, id)
                            .map_err(|e| crate::gap::Missing::locate(e, Some(version), p))
                    };
                    if a.executable == l.executable
                        && l.executable == r.executable
                        && let Some(data) = distinct_lines(
                            &read(&common.base, &a.data)?,
                            &read(tips[0], &l.data)?,
                            &read(tips[1], &r.data)?,
                        )
                    {
                        automatic.insert(
                            p.clone(),
                            Some(File {
                                data,
                                executable: a.executable,
                            }),
                        );
                        continue;
                    }
                    ConflictKind::Content
                }
            };
            blocked.insert(p.clone(), kind);
        }
        let relevant =
            |(from, to): &(String, String)| blocked.contains_key(from) || blocked.contains_key(to);
        let left_moves = common.left_moves.into_iter().filter(relevant).collect();
        let right_moves = common.right_moves.into_iter().filter(relevant).collect();
        let mut paths = BTreeMap::new();
        for (p, kind) in blocked {
            let mut entry = ConflictPath {
                kind,
                base: base.get(&p).cloned(),
                left: left.get(&p).cloned(),
                right: right.get(&p).cloned(),
            };
            // Equal subtrees are pruned from comparison indexes. A move chain
            // can still involve an unchanged endpoint; don't call it absent.
            if entry.base.is_none() && entry.left.is_none() && entry.right.is_none() {
                let original = self.entry_at(&self.commit(&common.base)?.snapshot, &p)?;
                entry.base = original.clone();
                entry.left = original.clone();
                entry.right = original;
            }
            paths.insert(p, entry);
        }
        let namespace = namespace_guard(base, left, &paths)?;
        Ok((
            MergePlan {
                base: common.base,
                patch,
                paths,
                namespace,
                left_moves,
                right_moves,
            },
            automatic,
        ))
    }

    pub(crate) fn merge_commit(
        &self,
        target: &str,
        left: &str,
        right: &str,
        patch: &Patch,
    ) -> Result<Id> {
        let snapshot = self.patch_version(left, patch)?;
        self.put_json(
            COMMIT,
            &Commit {
                snapshot,
                parents: vec![left.into(), right.into()],
                author: self.actor.clone(),
                message: format!("merge into {target}"),
                operation: "merge".into(),
                origin: Origin::Ordinary,
                renames: None,
            },
        )
    }

    pub(crate) fn store_answer(&self, answer: &Answer) -> Result<Patch> {
        let mut patch = Patch::new();
        for (path, file) in answer {
            crate::check_path(path)?;
            let entry = match file {
                Some(f) => Some(File {
                    data: self.put(BLOB, &f.data)?,
                    executable: f.executable,
                }),
                None => None,
            };
            patch.insert(path.clone(), entry);
        }
        Ok(patch)
    }

    /// Return either a fresh merge using an exact prior answer or a local
    /// ticket with only the disputed data. No decision crosses a store boundary.
    pub(crate) fn review(&self, mut ticket: Ticket, automatic: &Answer) -> Result<Review> {
        if self.session().is_some() {
            return self.review_managed(ticket, automatic);
        }
        let tx = self.write()?;
        ticket.check_pending(self)?;
        ticket.plan.patch.extend(self.store_answer(automatic)?);
        let key = ticket.key()?;
        let old = tx.get::<Id>("resolutions", &[&key])?;
        if let Some(id) = old {
            let (prior, answer): (Id, Patch) = serde_json::from_slice(&self.get(DECISION, &id)?)?;
            ensure!(
                key == prior && ticket.plan.paths.keys().eq(answer.keys()),
                "invalid decision"
            );
            ticket.plan.patch.extend(answer);
            let head = self.merge_commit(
                &ticket.target,
                &ticket.left,
                &ticket.item.source,
                &ticket.plan.patch,
            )?;
            tx.commit()?;
            return Ok(Review::Reused(head, vec![]));
        }
        let id = self.put_json(CONFLICT, &ticket)?;
        tx.commit()?;
        self.pending_review(ticket, id)
    }

    fn pending_review(&self, ticket: Ticket, id: Id) -> Result<Review> {
        let mut paths = BTreeMap::new();
        let right = ticket.item.source;
        for (p, entry) in ticket.plan.paths {
            let load = |f: Option<File<Id>>| f.as_ref().map(|f| self.contents(f)).transpose();
            paths.insert(
                p,
                ConflictPath {
                    kind: entry.kind,
                    base: load(entry.base)?,
                    left: load(entry.left)?,
                    right: load(entry.right)?,
                },
            );
        }
        Ok(Review::Pending(Conflict {
            id,
            base: ticket.plan.base,
            left: ticket.left,
            right,
            paths,
            left_moves: ticket.plan.left_moves,
            right_moves: ticket.plan.right_moves,
        }))
    }

    /// Answer all and only the disputed paths. A repeat must be identical;
    /// later corrections get their own candidate, never a mutated decision.
    pub fn resolve(&self, id: &str, answer: &Answer) -> Result<Id> {
        let mut ticket: Ticket = serde_json::from_slice(&self.get(CONFLICT, id)?)?;
        ensure!(
            ticket.plan.paths.keys().eq(answer.keys()),
            "answer every conflict path and no others"
        );
        let key = ticket.key()?;
        let tx = self.write()?;
        ensure!(
            self.tip(&ticket.target)? == ticket.expected,
            "stale conflict; repeat batch"
        );
        ticket.check_pending(self)?;
        let patch = self.store_answer(answer)?;
        let decision = self.put_json(DECISION, &(&key, &patch))?;
        if let Some(old) = tx.get::<Id>("resolutions", &[&key])? {
            ensure!(old == decision, "conflict already answered differently");
        } else {
            tx.insert("resolutions", &[&key], &decision)?;
        }
        ticket.plan.patch.extend(patch);
        let source = ticket.item.source.clone();
        let head = self.merge_commit(&ticket.target, &ticket.left, &source, &ticket.plan.patch)?;
        ticket.prefix.push(ticket.item);
        let candidate = self.save_candidate(&Candidate {
            target: ticket.target,
            expected: ticket.expected,
            base: ticket.plan.base,
            source,
            head,
            submissions: ticket.prefix,
        })?;
        tx.commit()?;
        Ok(candidate)
    }

    // Multiple failures can cover different inputs for the same candidate.
    // A single legacy scope is the original JSON string, not a set of paths
    // to merge with later scopes.
    fn failed_checks(&self, id: &str) -> Result<BTreeSet<String>> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Checks {
            One(String),
            Many(BTreeSet<String>),
        }
        Ok(match self.db.get::<Checks>("failed_checks", &[id])? {
            None => BTreeSet::new(),
            Some(Checks::One(inputs)) => BTreeSet::from([inputs]),
            Some(Checks::Many(all)) => all,
        })
    }

    // A failed command grants no proof. Remember only its declared scope so
    // a correction cannot smuggle unrelated files into the failed batch.
    pub(crate) fn note_failure(
        &self,
        id: &str,
        attempt: i64,
        paths: &[String],
        absent: &[String],
    ) -> Result<()> {
        let tx = self.write()?;
        self.check_attempt(id, attempt)?;
        let inputs = serde_json::to_string(&paths.iter().chain(absent).collect::<BTreeSet<_>>())?;
        let mut checks = self.failed_checks(id)?;
        if checks.is_empty() {
            tx.put("failed_checks", &[id], &inputs)?;
        } else if checks.insert(inputs) {
            tx.put("failed_checks", &[id], &checks)?;
        }
        self.record_local_failure(id)?;
        tx.commit()?;
        Ok(())
    }

    /// Correct the checked inputs, keeping the rejected combination itself
    /// as parent and all of its receipts pending until fresh verification.
    pub fn correct(&self, id: &str, answer: &Answer) -> Result<Id> {
        let mut candidate = self.candidate(id)?;
        ensure!(!answer.is_empty(), "empty correction");
        let tx = self.write()?;
        ensure!(
            self.tip(&candidate.target)? == candidate.expected,
            "stale candidate"
        );
        for sub in &candidate.submissions {
            self.pending_receipt(&candidate.target, sub)?;
        }
        // Keep independent failures replayable, but don't union their scopes.
        let mut covered = false;
        for inputs in self.failed_checks(id)? {
            let scope: BTreeSet<String> = serde_json::from_str(&inputs)?;
            if answer.keys().all(|p| scope.contains(p)) {
                covered = true;
                break;
            }
        }
        ensure!(covered, "outside failed check");
        let root = self.commit(&candidate.head)?.snapshot;
        let snapshot = self.patch_version(&candidate.head, &self.store_answer(answer)?)?;
        ensure!(snapshot != root, "unchanged correction");
        candidate.head = self.put_json(
            COMMIT,
            &Commit {
                snapshot,
                parents: vec![candidate.head],
                author: self.actor.clone(),
                operation: "correct".into(),
                message: format!("correct failed check for {id}"),
                origin: Origin::Ordinary,
                renames: Some(vec![]),
            },
        )?;
        let next = self.save_candidate(&candidate)?;
        tx.commit()?;
        Ok(next)
    }
}
