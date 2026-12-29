use crate::{
    Commit, Edit, Id, Repo, Tip, View,
    history::Producers,
    resolve::{BaseIssue, Combination, MergeBase, Moves},
    work,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    process::Command,
};

mod ordinary;
mod reuse;
pub(crate) use reuse::HistorySlot;
#[cfg(test)]
mod traversal_tests;

const CANDIDATE: &str = "candidate";
pub(crate) const VERIFIED: &str = "verified";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    pub target: String,
    pub expected: Tip,
    pub source: Id,
    pub base: Id,
    pub head: Id,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submissions: Vec<crate::Submission>,
}

const CHECK_ATTEMPTS: &str = "CREATE TABLE IF NOT EXISTS check_attempts(candidate TEXT PRIMARY KEY, attempt INTEGER NOT NULL) WITHOUT ROWID;";

// Local bookkeeping only, never a grant. A NULL binding remembers loss of
// an older proof whose bytes were already unavailable on the first read.
const PROOF_ATTEMPTS: &str = "CREATE TABLE IF NOT EXISTS proof_attempts(
    proof TEXT PRIMARY KEY, candidate TEXT, attempt INTEGER) WITHOUT ROWID;";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verification {
    pub candidate: Id,
    /// A new verification supersedes older evidence, even on failure or crash.
    #[serde(default)]
    pub attempt: i64,
    pub snapshot: Id,
    pub inputs: Vec<String>,
    #[serde(default)]
    pub absent: Vec<String>,
    pub command: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PhaseStats {
    pub stats: crate::Stats,
    pub us: u128,
}

#[test]
fn unversioned_proof_is_readable_but_cannot_start_a_new_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = Repo::init(tmp.path().join("legacy"))?;
    let initial = repo.tip("main")?;
    let candidate = repo.propose("main", &initial.head)?;
    let snapshot = repo.commit(&initial.head)?.snapshot;
    let legacy=repo.put_json(VERIFIED,&serde_json::json!({"candidate":candidate,"snapshot":snapshot,"inputs":[],"absent":[],"command":["/usr/bin/true"]}))?;
    repo.db
        .execute_batch("CREATE TABLE failed_checks(candidate TEXT PRIMARY KEY,inputs TEXT)")?;
    repo.db
        .execute("INSERT INTO failed_checks VALUES(?,'[]')", [&candidate])?;
    assert_eq!(repo.verification(&legacy)?.attempt, 0);
    let error = repo.adopt(&legacy, "publish").unwrap_err();
    assert!(
        error.to_string().contains("legacy verification"),
        "{error:#}"
    );
    assert_eq!(repo.tip("main")?, initial);
    let fresh = repo.verify(&candidate, &[], &["/usr/bin/true".into()])?;
    repo.adopt(&fresh, "publish")?;
    Ok(())
}

/// Compare the same logical parent edges for merging and for sparse file
/// provenance. Never select an arbitrary ancestor in a criss-cross graph.
pub(crate) fn unique_base(a: &HashMap<Id, Vec<Id>>, b: &HashMap<Id, Vec<Id>>) -> Option<Id> {
    let mut common: BTreeSet<_> = a.keys().filter(|id| b.contains_key(*id)).collect();
    for (id, parents) in a {
        if b.contains_key(id) {
            for parent in parents {
                common.remove(parent);
            }
        }
    }
    if common.len() != 1 {
        return None;
    }
    common.pop_first().cloned()
}

const HISTORY_CAPACITY: usize = 4096;

/// Verified commit reads and physical reachability only. Neither
/// certifies snapshots, grants, or completeness for publication.
#[derive(Default)]
pub(crate) struct Ancestry {
    epoch: i64,
    ordinary: ordinary::Index,
    original_bytes: usize,
    entries: HashMap<Id, std::sync::Arc<Commit>>,
}

impl Ancestry {
    fn clear(&mut self) {
        // Indexed move positions refer to commits in this same cache.
        self.ordinary = ordinary::Index::default();
        self.entries.clear();
        self.original_bytes = 0;
    }
}

impl Repo {
    fn history_commit(&self, id: &str) -> Result<std::sync::Arc<Commit>> {
        let mut cache = self.ancestry.borrow_mut();
        if let Some(c) = cache.entries.get(id) {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.ancestry_hits += 1);
            return Ok(c.clone());
        }
        let bytes = self.get(crate::store::COMMIT, id)?;
        let c = std::sync::Arc::new(serde_json::from_slice::<Commit>(&bytes)?);
        if cache.entries.len() >= HISTORY_CAPACITY {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.capacity_clears += 1);
            cache.clear();
        }
        cache.original_bytes += bytes.len();
        cache.entries.insert(id.into(), c.clone());
        Ok(c)
    }
    /// Physical parents decide fast-forwards. For three-way comparisons, trace
    /// edits through their snapshot inputs instead: an amend's physical parent
    /// can predate the very file that two drafts are changing.
    fn ancestors(
        &self,
        head: &str,
        producers: Option<&Producers<'_>>,
    ) -> Result<HashMap<Id, Vec<Id>>> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase(if producers.is_some() {
            "logical"
        } else {
            "physical"
        });
        // Keep the side of the original walk for physical parents, logical
        // rewrite inputs and missing producer evidence alike.
        self.walk_ancestors(head, producers)
            .map_err(|e| self.comparison_failure(e, Some(head)))
    }
    fn walk_ancestors(
        &self,
        head: &str,
        producers: Option<&Producers<'_>>,
    ) -> Result<HashMap<Id, Vec<Id>>> {
        let mut seen = HashMap::new();
        let mut stack = vec![head.to_string()];
        while let Some(id) = stack.pop() {
            if seen.contains_key(&id) {
                continue;
            }
            let commit = self.history_commit(&id)?;
            let producer = match producers {
                None => None,
                Some(events) => events.get(&id, &commit)?,
            };
            let parents = if let Some((_, edit)) = producer {
                let input = edit.comparison_input(&id)?;
                ensure!(
                    self.commit(input)?.snapshot == commit.snapshot,
                    "inconsistent rewrite input: {id}"
                );
                vec![input.clone()]
            } else {
                commit.parents.clone()
            };
            stack.extend(parents.iter().cloned());
            seen.insert(id, parents);
        }
        #[cfg(feature = "hub-trials")]
        self.prepare.count(|c| c.visited += seen.len());
        Ok(seen)
    }
    // Only commits exclusive to this side contribute edges. A merge carries
    // both parent histories, so do not stop at the first merge commit.
    fn moves_since(
        &self,
        ours: &HashMap<Id, Vec<Id>>,
        theirs: &HashMap<Id, Vec<Id>>,
    ) -> Result<Moves> {
        let mut moves = Moves::new();
        for id in ours.keys().filter(|id| !theirs.contains_key(*id)) {
            let c = self.history_commit(id)?;
            // Rewrites repeat their inputs' rename metadata. Count only the
            // original edges, or a move before the base looks like a new one.
            if c.origin == crate::Origin::Ordinary && c.parents.len() == 1 {
                moves.extend(
                    c.renames
                        .as_ref()
                        .context("missing rename provenance")?
                        .iter()
                        .cloned(),
                );
            }
        }
        Ok(moves)
    }
    fn merge_base(
        &self,
        left: &str,
        right: &str,
        full: bool,
    ) -> Result<Result<MergeBase, BaseIssue>> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase("base");
        let events = self.relations()?;
        let producers = Producers::new(&events)?;
        // Always read and validate the current relations, including unrelated
        // events. Insertions need not advance the destructive-change epoch.
        if !full && let Some(result) = self.ancestry.borrow().ordinary_base(left, right, &events)? {
            return Ok(result);
        }
        let a = self.ancestors(left, Some(&producers))?;
        let b = self.ancestors(right, Some(&producers))?;
        // Missing objects have already stopped the walk with a typed error.
        // No amount of re-fetching fixes a complete disjoint or criss-cross DAG.
        let Some(base) = unique_base(&a, &b) else {
            return Ok(Err(if a.keys().any(|id| b.contains_key(id)) {
                BaseIssue::Multiple
            } else {
                BaseIssue::Disjoint
            }));
        };
        let parallel_amend = parallel_amend(&events, &base, |id| {
            [a.contains_key(id), b.contains_key(id)]
        });
        Ok(Ok(MergeBase {
            base,
            left_moves: self.moves_since(&a, &b)?,
            right_moves: self.moves_since(&b, &a)?,
            parallel_amend,
        }))
    }
}

fn parallel_amend(
    events: &[(Id, crate::Rewrite)],
    base: &str,
    contains: impl Fn(&str) -> [bool; 2],
) -> bool {
    // Two independent replacements of the same old version can have
    // identical physical parents. Use only events on these two histories.
    let mut amended = [false; 2];
    for (_, event) in events {
        if matches!(event.edit, Edit::Amend { .. }) && event.expected.head == base {
            let [left, right] = contains(&event.result.head);
            amended[0] |= left;
            amended[1] |= right;
        }
    }
    amended == [true; 2]
}

impl Repo {
    /// Prepare an integration without moving either ref. Inputs are immutable IDs.
    pub fn propose(&self, target: &str, source: &str) -> Result<Id> {
        self.proposal(target, source, false)
    }
    /// Reference path for comparison tests: enumerate all three indexes.
    pub fn propose_full(&self, target: &str, source: &str) -> Result<Id> {
        self.proposal(target, source, true)
    }
    fn proposal(&self, target: &str, source: &str, full: bool) -> Result<Id> {
        let expected = self.tip(target)?;
        let (base, head) = match self.combine(target, &expected.head, source, full)? {
            Combination::Ready(base, head) => (base, head),
            Combination::Blocked(plan, _) => bail!("{}", plan.reason(&expected.head, source)),
            Combination::NoBase(issue) => bail!("{}", issue.reason()),
        };
        self.save_candidate(&Candidate {
            target: target.into(),
            expected,
            source: source.into(),
            base,
            head,
            submissions: vec![],
        })
    }
    pub(crate) fn save_candidate(&self, candidate: &Candidate) -> Result<Id> {
        self.put_json(CANDIDATE, candidate)
    }
    pub(crate) fn combine(
        &self,
        target: &str,
        left_tip: &str,
        source: &str,
        full: bool,
    ) -> Result<Combination> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase("combine");
        let epoch = self.epoch()?;
        {
            let mut cache = self.ancestry.borrow_mut();
            if full || cache.epoch != epoch {
                #[cfg(feature = "hub-trials")]
                if !cache.entries.is_empty() && cache.epoch != epoch {
                    self.prepare.count(|c| c.epoch_clears += 1);
                }
                cache.clear();
                cache.epoch = epoch;
            }
        }
        // Logical ancestry is not permission to discard a physical parent.
        // Only a real fast-forward needs no comparison of the two histories.
        let result = if self.physical_contains(source, left_tip, full)? {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.fast_forward += 1);
            Combination::Ready(left_tip.into(), source.into())
        } else if self.physical_contains(left_tip, source, full)? {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.already_included += 1);
            Combination::Ready(source.into(), left_tip.into())
        } else {
            let common = match self.merge_base(left_tip, source, full)? {
                Ok(common) => common,
                Err(issue) => {
                    #[cfg(feature = "hub-trials")]
                    self.prepare.count(|c| c.no_base += 1);
                    self.check_epoch(epoch)?;
                    return Ok(Combination::NoBase(issue));
                }
            };
            #[cfg(feature = "hub-trials")]
            let comparison = self.prepare.phase("comparison");
            let indexes = if full {
                #[cfg(test)]
                let index = Self::full_comparison_index;
                #[cfg(not(test))]
                let index = Self::index;
                [
                    index(self, &common.base)?,
                    index(self, left_tip)?,
                    index(self, source)?,
                ]
            } else {
                self.comparison_indexes([&common.base, left_tip, source], epoch)?
            };
            let (mut plan, automatic) = self.compare(common, indexes, [left_tip, source])?;
            #[cfg(feature = "hub-trials")]
            drop(comparison);
            if plan.paths.is_empty() {
                let tx = self.write()?;
                self.check_epoch(epoch)?;
                plan.patch.extend(self.store_answer(&automatic)?);
                let head = self.merge_commit(target, left_tip, source, &plan.patch)?;
                tx.commit()?;
                Combination::Ready(plan.base, head)
            } else {
                Combination::Blocked(Box::new(plan), automatic)
            }
        };
        self.check_epoch(epoch)?;
        Ok(result)
    }
    pub fn candidate(&self, id: &str) -> Result<Candidate> {
        Ok(serde_json::from_slice(&self.get(CANDIDATE, id)?)?)
    }
    // Callers must keep the same transaction through binding or retirement.
    pub(crate) fn read_verification(&self, id: &str) -> Result<Verification> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        Ok(serde_json::from_slice(&self.get(VERIFIED, id)?)?)
    }
    pub(crate) fn save_verification(&self, v: &Verification) -> Result<Id> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        let id = self.put_json(VERIFIED, v)?;
        self.db.execute_batch(PROOF_ATTEMPTS)?;
        // Only actual verification may replace an earlier miss for a not-yet
        // issued ID. Restoring object bytes cannot do so.
        self.db.execute(
            "INSERT OR REPLACE INTO proof_attempts VALUES(?,?,?)",
            params![id, v.candidate, v.attempt],
        )?;
        Ok(id)
    }
    // Backfill pre-index successes under the caller's evidence read lock.
    // Return false if this exact proof was already observed unreadable.
    pub(crate) fn bind_verification(&self, id: &str, v: &Verification) -> Result<bool> {
        self.db.execute_batch(PROOF_ATTEMPTS)?;
        self.db.execute(
            "INSERT OR IGNORE INTO proof_attempts VALUES(?,?,?)",
            params![id, v.candidate, v.attempt],
        )?;
        Ok(self.db.query_row(
            "SELECT candidate IS NOT NULL FROM proof_attempts WHERE proof=?",
            [id],
            |r| r.get(0),
        )?)
    }
    fn retire_attempt(&self, candidate: &str, attempt: i64) -> Result<()> {
        if self.db.table_exists(None, "check_attempts")? {
            self.db.execute(
                "UPDATE check_attempts SET attempt=attempt+1 WHERE candidate=? AND attempt=?",
                (candidate, attempt),
            )?;
        }
        Ok(())
    }
    pub(crate) fn retire_proof(&self, id: &str) -> Result<()> {
        ensure!(!self.db.is_autocommit(), "missing transaction");
        self.db.execute_batch(PROOF_ATTEMPTS)?;
        let mut bound: Option<(Id, i64)> = self.db.query_row(
            "SELECT candidate,attempt FROM proof_attempts WHERE proof=? AND candidate IS NOT NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        if bound.is_none() && self.db.table_exists(None, "hub_attempts")? {
            bound = self.db.query_row(
                "SELECT candidate,attempt FROM hub_attempts WHERE proof=? AND attempt IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
        }
        if let Some((candidate, attempt)) = bound {
            self.retire_attempt(&candidate, attempt)?;
        } else if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            self.db.execute(
                "INSERT OR IGNORE INTO proof_attempts(proof) VALUES(?)",
                [id],
            )?;
        }
        Ok(())
    }
    pub fn verification(&self, id: &str) -> Result<Verification> {
        let tx = self.write()?;
        let result = self.read_verification(id);
        match &result {
            Ok(v) if !self.bind_verification(id, v)? => {
                self.retire_attempt(&v.candidate, v.attempt)?;
            }
            Ok(_) => {}
            Err(_) => self.retire_proof(id)?,
        }
        tx.commit()?;
        result
    }
    // Both verification engines cross the same durable boundary. Even a
    // failed first read must supersede any success for this candidate.
    pub(crate) fn begin_verification(
        &self,
        id: &str,
        session: Option<&crate::hub::Session>,
    ) -> Result<(i64, Candidate)> {
        let attempt = self.start_check(id)?;
        let candidate = match session {
            Some(s) => self.check_candidate(s, id, attempt)?,
            None => self.candidate(id)?,
        };
        Ok((attempt, candidate))
    }
    pub(crate) fn start_check(&self, id: &str) -> Result<i64> {
        // Persist invalidation *before* invoking the command. No writer lock
        // spans execution. A later check may supersede a slow earlier one.
        let tx = self.write()?;
        self.db.execute_batch(CHECK_ATTEMPTS)?;
        let attempt=self.db.query_row(
            "INSERT INTO check_attempts VALUES(?,1) ON CONFLICT(candidate) DO UPDATE SET attempt=attempt+1 RETURNING attempt",
            [id],|r|r.get(0),
        )?;
        // A legacy gap before the first managed check had no attempt number.
        // Both local and managed starts fence every preceding attempt here.
        // Bound only that unknown gap; never clear a numbered invalidation.
        if tx.table_exists(None, "hub_attempts")? {
            tx.execute(
                "UPDATE hub_attempts SET attempt=?-1 WHERE candidate=? AND incomplete=1
                 AND proof IS NULL AND attempt IS NULL",
                (attempt, id),
            )?;
        }
        tx.commit()?;
        Ok(attempt)
    }
    // A local proof consumer can be the first observer, even if no new
    // verification was requested. Retire only the attempt it actually read.
    pub(crate) fn proof_candidate(&self, proof: &Verification) -> Result<Candidate> {
        let tx = self.write()?;
        let result = self.candidate(&proof.candidate);
        if result.is_err() {
            self.retire_attempt(&proof.candidate, proof.attempt)?;
            tx.commit()?;
        }
        result
    }
    pub(crate) fn check_attempt(&self, id: &str, expected: i64) -> Result<()> {
        // Older versions did not reliably track failures. Keep their evidence
        // readable and adopted requests replayable, but demand a fresh proof
        // for any new publication, even if no attempt row exists yet.
        ensure!(expected > 0, "legacy verification; verify again");
        let current: i64 = self.db.query_row(
            "SELECT COALESCE((SELECT attempt FROM check_attempts WHERE candidate=?),0)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(current == expected, "superseded verification; verify again");
        Ok(())
    }
    /// Run a trusted local command, never commands received through synchronization.
    /// This isolates inputs, not processes. Only input files named here are supplied.
    pub fn verify(&self, id: &str, paths: &[String], command: &[String]) -> Result<Id> {
        self.verify_inputs(id, paths, &[], command)
    }
    /// Missing local objects do not prove absence. Zero declared inputs are
    /// allowed only for the empty tree; never validate a nonempty tree that way.
    pub fn verify_inputs(
        &self,
        id: &str,
        paths: &[String],
        absent: &[String],
        command: &[String],
    ) -> Result<Id> {
        let program = command.first().context("missing command")?;
        let (attempt, candidate) = self.begin_verification(id, None)?;
        let snapshot = self.commit(&candidate.head)?.snapshot;
        if paths.is_empty() && absent.is_empty() {
            let root = self.node(&snapshot)?;
            ensure!(
                root.file.is_none() && root.children.is_empty(),
                "explicit inputs required for nonempty tree"
            );
        }
        for path in absent {
            ensure!(
                self.lookup(&snapshot, path)?.is_none(),
                "expected absent: {path}"
            );
        }
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("in");
        let out = dir.path().join("out");
        std::fs::create_dir(&out)?;
        let view = View {
            task: candidate.target.clone(),
            pinned: Tip {
                head: candidate.head.clone(),
                generation: 0,
            },
        };
        view.expand(self, &root, paths)?;
        let result = Command::new(program)
            .args(&command[1..])
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TABULA_OUT", &out)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(std::io::stderr()))
            .status()?;
        if !result.success() {
            if !candidate.submissions.is_empty() {
                self.note_failure(id, attempt, paths, absent)?;
            }
            bail!("verification failed: {result}");
        }
        for p in paths {
            ensure!(
                work::read(&root, p)? == view.read(self, p)?,
                "verification changed {p}"
            );
        }
        if paths.is_empty() && absent.is_empty() {
            ensure!(
                std::fs::read_dir(&root)?.next().is_none(),
                "verification changed empty tree"
            );
        }
        for p in absent {
            work::check_absent(&root, p)?;
        }
        let tx = self.write()?;
        self.check_attempt(id, attempt)?;
        self.require_intact_attempt(id, attempt)?;
        let proof = self.save_verification(&Verification {
            candidate: id.into(),
            attempt,
            snapshot,
            inputs: paths.to_vec(),
            absent: absent.to_vec(),
            command: command.to_vec(),
        })?;
        tx.commit()?;
        Ok(proof)
    }
    /// Only a local successful verification can move its exact target.
    pub fn adopt(&self, proof: &str, request: &str) -> Result<Tip> {
        self.adopt_impl(proof, request, None, false, || {})
    }
    /// Benchmark the same admission path, separating validation from the
    /// conditional write. A full run bypasses all completeness certificates.
    /// Consumes connection counters. Replays do not have two phases.
    pub fn measure_adoption(
        &self,
        proof: &str,
        request: &str,
        full: bool,
    ) -> Result<(Tip, PhaseStats, PhaseStats)> {
        self.take_stats();
        let mut start = std::time::Instant::now();
        let mut check = None;
        let tip = self.adopt_impl(proof, request, None, full, || {
            check = Some(PhaseStats {
                us: start.elapsed().as_micros(),
                stats: self.take_stats(),
            });
            start = std::time::Instant::now();
        })?;
        let publish = PhaseStats {
            us: start.elapsed().as_micros(),
            stats: self.take_stats(),
        };
        Ok((tip, check.context("already adopted")?, publish))
    }
    // Separate authenticated publication requests from the local operation
    // ledger. Local actors are hex IDs; no legacy client can own this row.
    pub(crate) fn publication_actor(&self) -> &str {
        if self.hub_guard.get().is_some() {
            "hub:publication:v1"
        } else {
            &self.actor
        }
    }
    pub(crate) fn adopt_impl(
        &self,
        proof: &str,
        request: &str,
        session: Option<&crate::hub::Session>,
        full: bool,
        checked: impl FnOnce(),
    ) -> Result<Tip> {
        let payload = format!("adopt:{proof}");
        let actor = self.publication_actor();
        if let Some(t) = self.replay(actor, request, &payload)? {
            if session.is_none() {
                self.verification(proof)?;
            }
            return Ok(t);
        }
        let (c, verification) = self.proof_evidence(session, "publish", proof)?;
        // Work can be partial. A published main may not depend on a missing object.
        let epoch = if c.target == "main" || !c.submissions.is_empty() {
            Some(if full {
                let epoch = self.epoch()?;
                self.audit_full(&c.head)?;
                epoch
            } else {
                self.require_complete(&c.head)?
            })
        } else {
            None
        };
        checked();
        #[cfg(feature = "hub-trials")]
        if self.hub_guard.get().is_some() {
            crate::hub::trials::gate("before-publish");
        }
        let tx = self.write()?;
        if let Some(epoch) = epoch {
            self.check_epoch(epoch)?;
        }
        if let Some(t) = self.replay(actor, request, &payload)? {
            return Ok(t);
        }
        self.check_attempt(&verification.candidate, verification.attempt)?;
        self.require_intact_attempt(&verification.candidate, verification.attempt)?;
        ensure!(
            self.commit(&c.head)?.snapshot == verification.snapshot,
            "different inputs"
        );
        let result = self.advance(&c.target, &c.expected, &c.head)?;
        self.finish_batch(&c, &result)?;
        self.remember(actor, request, &payload, &result)?;
        #[cfg(feature = "hub-trials")]
        if self.hub_guard.get().is_some() {
            crate::hub::trials::gate("in-publish");
        }
        #[cfg(test)]
        crate::queue::stop("before-adopt");
        tx.commit()?;
        #[cfg(test)]
        crate::queue::stop("after-adopt");
        Ok(result)
    }
}
