use crate::{
    Commit, Id, Repo, Tip, View,
    history::Producers,
    store::COMMIT,
    tree::{Index, Patch},
    work,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    process::Command,
};

const CANDIDATE: &str = "candidate";
const VERIFIED: &str = "verified";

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verification {
    pub candidate: Id,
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

type Moves = BTreeSet<(String, String)>;

// A deletion of x in both snapshots does not prove agreement: one side
// might have moved x. Compare explicit edges before merging path values.
fn check_moves(
    moves: &Moves,
    peers: &Moves,
    base: &Index,
    ours: &Index,
    theirs: &Index,
) -> Result<()> {
    let touched: BTreeSet<_> = peers.iter().flat_map(|(from, to)| [from, to]).collect();
    for edge in moves {
        let (from, to) = edge;
        let same = peers.contains(edge);
        for path in [from, to] {
            let intersects = touched.contains(path);
            if same {
                ensure!(
                    ours.get(path) == theirs.get(path),
                    "conflict after rename {from} -> {to}: {path}"
                );
            } else {
                ensure!(
                    !intersects && base.get(path) == theirs.get(path),
                    "conflict with rename {from} -> {to}: {path}"
                );
            }
        }
    }
    Ok(())
}

/// A bounded, connection-local read cache, never a completeness proof.
#[derive(Default)]
pub(crate) struct Ancestry {
    epoch: i64,
    entries: HashMap<Id, std::sync::Arc<Commit>>,
}
impl Repo {
    fn history_commit(&self, id: &str) -> Result<std::sync::Arc<Commit>> {
        let mut cache = self.ancestry.borrow_mut();
        if let Some(c) = cache.entries.get(id) {
            return Ok(c.clone());
        }
        let c = std::sync::Arc::new(self.commit(id)?);
        if cache.entries.len() >= 4096 {
            cache.entries.clear();
        }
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
    fn merge_base(&self, left: &str, right: &str) -> Result<(Id, Moves, Moves)> {
        let events = self.relations()?;
        let producers = Producers::new(&events)?;
        let a = self.ancestors(left, Some(&producers))?;
        let b = self.ancestors(right, Some(&producers))?;
        let mut common: BTreeSet<_> = a.keys().filter(|id| b.contains_key(*id)).collect();
        for (id, parents) in &a {
            if b.contains_key(id) {
                for parent in parents {
                    common.remove(parent);
                }
            }
        }
        ensure!(common.len() == 1, "ambiguous or missing merge base");
        let base = common.pop_first().unwrap().clone();
        Ok((base, self.moves_since(&a, &b)?, self.moves_since(&b, &a)?))
    }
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
        let (base, head) = self.combine_mode(target, &expected.head, source, full)?;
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
    pub(crate) fn combine(&self, target: &str, left_tip: &str, source: &str) -> Result<(Id, Id)> {
        self.combine_mode(target, left_tip, source, false)
    }
    fn combine_mode(
        &self,
        target: &str,
        left_tip: &str,
        source: &str,
        full: bool,
    ) -> Result<(Id, Id)> {
        let epoch = self.epoch()?;
        {
            let mut cache = self.ancestry.borrow_mut();
            if full || cache.epoch != epoch {
                cache.entries.clear();
                cache.epoch = epoch;
            }
        }
        // Logical ancestry is not permission to discard a physical parent.
        // Only a real fast-forward needs no comparison of the two histories.
        let (base, head) = if self.ancestors(source, None)?.contains_key(left_tip) {
            (left_tip.into(), source.into())
        } else if self.ancestors(left_tip, None)?.contains_key(source) {
            (source.into(), left_tip.into())
        } else {
            let (base, left_moves, right_moves) = self.merge_base(left_tip, source)?;
            let [ancestor, left, right] = if full {
                [
                    self.index(&base)?,
                    self.index(left_tip)?,
                    self.index(source)?,
                ]
            } else {
                self.comparison_indexes([&base, left_tip, source], epoch)?
            };
            let validate = || -> Result<()> {
                check_moves(&left_moves, &right_moves, &ancestor, &left, &right)?;
                check_moves(&right_moves, &left_moves, &ancestor, &right, &left)
            };
            validate().with_context(|| {
                format!("rename conflict: base={base}, left={left_tip}, right={source}")
            })?;
            let mut patch = Patch::new();
            for p in ancestor.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
                let (a, l, r) = (ancestor.get(p), left.get(p), right.get(p));
                if a == r || l == r {
                    continue;
                }
                if a != l {
                    bail!("conflict: {p}; base={base}, left={left_tip}, right={source}");
                }
                patch.insert(p.clone(), r.cloned());
            }
            let tx = self.write()?;
            self.check_epoch(epoch)?;
            let snapshot = self.patch(&self.commit(left_tip)?.snapshot, &patch)?;
            let merged = self.put_json(
                COMMIT,
                &Commit {
                    snapshot,
                    parents: vec![left_tip.into(), source.into()],
                    author: self.actor.clone(),
                    message: format!("merge into {target}"),
                    operation: "merge".into(),
                    origin: crate::Origin::Ordinary,
                    renames: None,
                },
            )?;
            tx.commit()?;
            (base, merged)
        };
        self.check_epoch(epoch)?;
        Ok((base, head))
    }
    pub fn candidate(&self, id: &str) -> Result<Candidate> {
        Ok(serde_json::from_slice(&self.get(CANDIDATE, id)?)?)
    }
    pub fn verification(&self, id: &str) -> Result<Verification> {
        Ok(serde_json::from_slice(&self.get(VERIFIED, id)?)?)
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
        let candidate = self.candidate(id)?;
        let program = command.first().context("missing command")?;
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
        ensure!(result.success(), "verification failed: {result}");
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
        self.put_json(
            VERIFIED,
            &Verification {
                candidate: id.into(),
                snapshot,
                inputs: paths.to_vec(),
                absent: absent.to_vec(),
                command: command.to_vec(),
            },
        )
    }
    /// Only a local successful verification can move its exact target.
    pub fn adopt(&self, proof: &str, request: &str) -> Result<Tip> {
        self.adopt_impl(proof, request, false, || {})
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
        let tip = self.adopt_impl(proof, request, full, || {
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
    fn adopt_impl(
        &self,
        proof: &str,
        request: &str,
        full: bool,
        checked: impl FnOnce(),
    ) -> Result<Tip> {
        let verification = self.verification(proof)?;
        let c = self.candidate(&verification.candidate)?;
        let payload = format!("adopt:{proof}");
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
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
        let tx = self.write()?;
        if let Some(epoch) = epoch {
            self.check_epoch(epoch)?;
        }
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
        ensure!(
            self.commit(&c.head)?.snapshot == verification.snapshot,
            "different inputs"
        );
        let result = self.advance(&c.target, &c.expected, &c.head)?;
        self.finish_batch(&c, &result)?;
        self.remember(&self.actor, request, &payload, &result)?;
        #[cfg(test)]
        crate::queue::stop("before-adopt");
        tx.commit()?;
        #[cfg(test)]
        crate::queue::stop("after-adopt");
        Ok(result)
    }
}
