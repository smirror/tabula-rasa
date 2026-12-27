use crate::{store::COMMIT, tree::Patch, work, Commit, Id, Repo, Tip, View};
use anyhow::{bail, ensure, Context, Result};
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

impl Repo {
    /// Missing history is not an empty merge base. Reject criss-cross ambiguity.
    fn ancestors(&self, head: &str) -> Result<HashMap<Id, Vec<Id>>> {
        let mut seen = HashMap::new();
        let mut stack = vec![head.to_string()];
        while let Some(id) = stack.pop() {
            if seen.contains_key(&id) {
                continue;
            }
            let parents = self.commit(&id)?.parents;
            stack.extend(parents.iter().cloned());
            seen.insert(id, parents);
        }
        Ok(seen)
    }
    fn merge_base(&self, left: &str, right: &str) -> Result<Id> {
        let a = self.ancestors(left)?;
        let b = self.ancestors(right)?;
        let mut common: BTreeSet<_> = a.keys().filter(|id| b.contains_key(*id)).collect();
        for (id, parents) in &a {
            if b.contains_key(id) {
                for parent in parents {
                    common.remove(parent);
                }
            }
        }
        ensure!(common.len() == 1, "ambiguous or missing merge base");
        Ok(common.pop_first().unwrap().clone())
    }
    /// Prepare an integration without moving either ref. Inputs are immutable IDs.
    pub fn propose(&self, target: &str, source: &str) -> Result<Id> {
        let expected = self.tip(target)?;
        let base = self.merge_base(&expected.head, source)?;
        let head = if base == expected.head {
            source.into()
        } else if base == source {
            expected.head.clone()
        } else {
            let ancestor = self.index(&base)?;
            let left = self.index(&expected.head)?;
            let right = self.index(source)?;
            let mut patch = Patch::new();
            for p in ancestor.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
                let (a, l, r) = (ancestor.get(p), left.get(p), right.get(p));
                if a == r || l == r {
                    continue;
                }
                if a != l {
                    bail!(
                        "conflict: {p}; base={base}, left={}, right={source}",
                        expected.head
                    );
                }
                patch.insert(p.clone(), r.cloned());
            }
            let tx = self.write()?;
            let snapshot = self.patch(&self.commit(&expected.head)?.snapshot, &patch)?;
            let merged = self.put_json(
                COMMIT,
                &Commit {
                    snapshot,
                    parents: vec![expected.head.clone(), source.into()],
                    author: self.actor.clone(),
                    message: format!("merge into {target}"),
                    operation: "merge".into(),
                    renames: None,
                },
            )?;
            tx.commit()?;
            merged
        };
        self.put_json(
            CANDIDATE,
            &Candidate {
                target: target.into(),
                expected,
                source: source.into(),
                base,
                head,
            },
        )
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
        let verification = self.verification(proof)?;
        let c = self.candidate(&verification.candidate)?;
        let payload = format!("adopt:{proof}");
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
        // Work can be partial. A published main may not depend on a missing object.
        if c.target == "main" {
            self.require_complete(&c.head)?;
        }
        let tx = self.write()?;
        if let Some(t) = self.replay(&self.actor, request, &payload)? {
            return Ok(t);
        }
        ensure!(
            self.commit(&c.head)?.snapshot == verification.snapshot,
            "different inputs"
        );
        let result = self.advance(&c.target, &c.expected, &c.head)?;
        self.remember(&self.actor, request, &payload, &result)?;
        tx.commit()?;
        Ok(result)
    }
}
