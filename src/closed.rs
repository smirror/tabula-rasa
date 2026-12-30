//! A closed check reads only immutable repository inputs. Reuse its result,
//! never its authority to publish: every success issues its own local proof.
#[cfg(test)]
use crate::integrate::VERIFIED;
use crate::{
    File, Id, Repo, Verification, check_path,
    store::{BLOB, digest},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// No successful Command can have a NUL in its executable name. Bump this
// marker whenever the engine's input or evaluation semantics change.
const ENGINE: &str = "\0tabula:closed:v1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// All required, enumerated and pair inputs must exist and be nonempty.
    pub required: Vec<String>,
    #[serde(default)]
    pub absent: Vec<String>,
    /// Include every file whose path starts with a prefix (e.g. "config/").
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// Both files are inputs. Reject simultaneous exact UTF-8 byte matches.
    pub forbid_pair: Option<[(String, String); 2]>,
    /// Policy and environment labels, not host environment variables.
    pub version: String,
    pub environment: String,
}

#[derive(Debug, Serialize)]
pub struct Checked {
    pub proof: Id,
    pub reused: bool,
}

// None means proven absence, never an unreadable node or missing blob.
type Evidence = BTreeMap<String, Option<(File<Id>, Id)>>;

impl Rule {
    pub fn nonempty(path: &str) -> Self {
        Self {
            required: vec![path.into()],
            absent: vec![],
            prefixes: vec![],
            forbid_pair: None,
            version: "1".into(),
            environment: "default".into(),
        }
    }

    pub(crate) fn matches(&self, proof: &Verification) -> Result<bool> {
        let [engine, policy, _] = proof.command.as_slice() else {
            return Ok(false);
        };
        Ok(engine == ENGINE && *policy == self.policy()?)
    }

    fn policy(&self) -> Result<Id> {
        Ok(digest("closed-rule", &serde_json::to_vec(self)?))
    }

    // Compare authenticated blob addresses, so even a wide listing doesn't
    // require holding all file bodies in memory at once.
    fn evaluate(&self, inputs: &[String], evidence: &Evidence) -> Result<()> {
        let empty = digest(BLOB, b"");
        for path in inputs {
            let (file, _) = evidence[path]
                .as_ref()
                .with_context(|| format!("absent file: {path}"))?;
            ensure!(file.data != empty, "empty file: {path}");
        }
        for path in &self.absent {
            ensure!(evidence[path].is_none(), "expected absent: {path}");
        }
        if let Some(pair) = &self.forbid_pair {
            ensure!(
                !pair.iter().all(|(path, value)| {
                    evidence[path]
                        .as_ref()
                        .is_some_and(|(file, _)| file.data == digest(BLOB, value.as_bytes()))
                }),
                "forbidden combination"
            );
        }
        Ok(())
    }
}

impl Repo {
    // Walk just the named radix subtree, including edges that didn't exist
    // at the previous check. Missing edges and unavailable nodes differ.
    fn list_inputs(
        &self,
        head: &str,
        snapshot: &str,
        prefix: &str,
        paths: &mut BTreeSet<String>,
    ) -> Result<()> {
        check_path(prefix.strip_suffix('/').unwrap_or(prefix))?;
        let mut root = snapshot.to_owned();
        for (offset, edge) in prefix.bytes().enumerate() {
            let node = self
                .node(&root)
                .map_err(|e| crate::gap::Missing::locate(e, Some(head), &prefix[..offset]))?;
            node.validate_at(&prefix[..offset])?;
            let Some(child) = node.children.get(&edge) else {
                return Ok(());
            };
            root = child.clone();
        }
        let mut pending = vec![(prefix.to_owned(), root)];
        while let Some((name, id)) = pending.pop() {
            let node = self
                .node(&id)
                .map_err(|e| crate::gap::Missing::locate(e, Some(head), &name))?;
            node.validate_at(&name)?;
            if node.file.is_some() {
                self.count(|s| s.paths_enumerated += 1);
                paths.insert(name.clone());
            }
            for (edge, child) in node.children {
                let mut next = name.clone();
                next.push(edge.into());
                pending.push((next, child));
            }
        }
        Ok(())
    }

    /// Policy match only. Adoption checks currency under its write lock and
    /// can still replay an already completed request after a later attempt.
    pub fn proof_matches_rule(&self, proof: &str, rule: &Rule) -> Result<bool> {
        rule.matches(&self.verification(proof)?)
    }

    // Only the optional cache may be unavailable. The current candidate and
    // every one of its inputs must already have been read successfully.
    fn reuse_source(
        &self,
        prior: &str,
        next: &Verification,
        session: Option<&crate::hub::Session>,
    ) -> Option<Verification> {
        let (candidate, old) = if session.is_some() {
            let (c, v) = self.proof_evidence(session, "reuse", prior).ok()?;
            (Some(c), v)
        } else {
            (None, self.verification(prior).ok()?)
        };
        if old.candidate == next.candidate
            || old.command != next.command
            || old.inputs != next.inputs
            || old.absent != next.absent
        {
            return None;
        }
        let candidate = candidate.or_else(|| self.proof_candidate(&old).ok())?;
        (self.commit(&candidate.head).ok()?.snapshot == old.snapshot).then_some(old)
    }

    fn observe_rule(
        &self,
        head: &str,
        rule: &Rule,
        file_id: impl Fn(&str) -> Result<Id>,
    ) -> Result<(Id, Vec<String>, Evidence)> {
        let snapshot = self.commit(head)?.snapshot;
        let mut paths: BTreeSet<_> = rule.required.iter().cloned().collect();
        if let Some(pair) = &rule.forbid_pair {
            paths.extend(pair.iter().map(|(path, _)| path.clone()));
        }
        ensure!(
            !paths.is_empty() || !rule.absent.is_empty() || !rule.prefixes.is_empty(),
            "explicit inputs required"
        );
        for prefix in &rule.prefixes {
            self.list_inputs(head, &snapshot, prefix, &mut paths)?;
        }
        let inputs: Vec<_> = paths.into_iter().collect();
        let mut evidence = Evidence::new();
        for path in inputs.iter().chain(&rule.absent) {
            let observed = match self.lookup_with(&snapshot, path, true, |key, prefix| {
                self.node(key)
                    .map_err(|e| crate::gap::Missing::locate(e, Some(head), prefix))
            })? {
                Some(file) => {
                    // get checks both kind and digest even on a reuse hit.
                    self.get(BLOB, &file.data)
                        .map_err(|e| crate::gap::Missing::locate(e, Some(head), path))?;
                    Some((file, file_id(path)?))
                }
                None => None,
            };
            evidence.insert(path.clone(), observed);
        }
        Ok((snapshot, inputs, evidence))
    }

    pub(crate) fn decision_inputs(&self, head: &str, rule: &Rule) -> Result<Id> {
        let (_, _, evidence) =
            self.observe_rule(head, rule, |path| self.decision_file_id(head, path))?;
        Ok(digest(
            "decision-inputs",
            &serde_json::to_vec(&(ENGINE, rule, evidence))?,
        ))
    }

    /// A prior proof is a hint, never a substitute for reading this snapshot.
    /// Only the first attempt on another candidate can skip pure evaluation.
    pub fn verify_rule(&self, id: &str, rule: &Rule, prior: Option<&str>) -> Result<Checked> {
        self.verify_rule_with(id, rule, prior, None)
    }

    pub(crate) fn verify_rule_with(
        &self,
        id: &str,
        rule: &Rule,
        prior: Option<&str>,
        session: Option<&crate::hub::Session>,
    ) -> Result<Checked> {
        let epoch = self.epoch()?;
        let (attempt, candidate) = self.begin_verification(id, session)?;
        #[cfg(feature = "hub-trials")]
        if self.hub_guard.get().is_some() {
            crate::hub::trials::gate("during-check");
        }
        let (snapshot, inputs, evidence) = self.observe_rule(&candidate.head, rule, |path| {
            Ok(self.file_identity(&candidate.head, path)?.file_id)
        })?;
        let check = Verification {
            candidate: id.into(),
            attempt,
            snapshot,
            inputs,
            absent: rule.absent.clone(),
            command: vec![
                ENGINE.into(),
                rule.policy()?,
                digest("closed-evidence", &serde_json::to_vec(&evidence)?),
            ],
        };

        let save = |tx: crate::kv::Transaction<'_>, reused| -> Result<Checked> {
            self.check_epoch(epoch)?;
            self.check_attempt(id, attempt)?;
            self.require_intact_attempt(id, attempt)?;
            let proof = self.save_verification(&check)?;
            tx.commit()?;
            Ok(Checked { proof, reused })
        };
        // A previous attempt here may have failed or crashed. Always evaluate
        // retries, even if another candidate has exactly matching evidence.
        if attempt == 1
            && let Some(old) = prior.and_then(|p| self.reuse_source(p, &check, session))
        {
            let tx = self.write()?;
            if self.check_attempt(&old.candidate, old.attempt).is_ok()
                && self
                    .require_intact_attempt(&old.candidate, old.attempt)
                    .is_ok()
            {
                return save(tx, true);
            }
        }
        if let Err(error) = rule.evaluate(&check.inputs, &evidence) {
            if !candidate.submissions.is_empty() {
                self.note_failure(id, attempt, &check.inputs, &check.absent)?;
                if self.hub_guard.get().is_some() {
                    self.remember_rejection(id, attempt, &candidate, &check)?;
                }
            }
            return Err(error.context("verification failed"));
        }
        save(self.write()?, false)
    }
}

#[cfg(test)]
mod tests;
