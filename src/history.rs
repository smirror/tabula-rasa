//! Immutable rewrites of one explicit task tip. No propagation to descendants.
use crate::{
    Commit, Id, Repo, Tip,
    store::{COMMIT, digest},
    tree::Patch,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

type Edges = Vec<(String, String)>;

fn combine(previous: Option<Edges>, later: Option<Edges>) -> Option<Edges> {
    let mut edges = previous?;
    edges.extend(later?);
    Some(edges)
}

// Squashing x→y and y→z can leave y unchanged. Follow the entire connected
// component, not just the endpoints that still appear in the net diff.
fn partition_renames(
    edges: &Edges,
    patch: &Patch,
    before: &crate::tree::Index,
    after: &crate::tree::Index,
) -> Result<(Edges, Edges)> {
    let mut graph = BTreeMap::<&str, Vec<&str>>::new();
    for (p, q) in edges {
        graph.entry(p).or_default().push(q);
        graph.entry(q).or_default().push(p);
    }
    let mut pending: Vec<_> = patch.keys().map(String::as_str).collect();
    let mut selected = BTreeSet::new();
    while let Some(p) = pending.pop() {
        if !selected.insert(p) {
            continue;
        }
        ensure!(
            patch.contains_key(p) || before.get(p) == after.get(p),
            "cannot split rename: also select {p}"
        );
        if let Some(adjacent) = graph.get(p) {
            pending.extend(adjacent.iter().copied());
        }
    }
    Ok(edges
        .iter()
        .cloned()
        .partition(|(p, _)| selected.contains(p.as_str())))
}

pub(crate) const REWRITE: &str = "rewrite";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Edit {
    /// For a content correction, supply a draft recorded directly on top of the old tip.
    Amend {
        message: String,
        draft: Option<Id>,
    },
    Split {
        first: Vec<String>,
    },
    Squash {
        message: String,
    },
    Undo {
        request: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rewrite {
    pub actor: Id,
    pub request: String,
    pub task: String,
    pub edit: Edit,
    pub old: Vec<Id>,
    pub new: Vec<Id>,
    pub expected: Tip,
    pub result: Tip,
}

impl Rewrite {
    pub(crate) fn intent(&self) -> Result<Id> {
        intent(&self.task, &self.expected, &self.edit)
    }

    /// The input with the same snapshot as this output. A content amend
    /// inherits the draft's edits; following the draft also reaches the old tip.
    /// The first half of a split has no equivalent input: treating it as the
    /// old tip would turn the deferred changes into apparent reversions.
    pub(crate) fn comparison_input(&self, output: &str) -> Result<&Id> {
        ensure!(
            self.result.head == output,
            "cannot merge an incomplete split"
        );
        Ok(match &self.edit {
            Edit::Amend {
                draft: Some(id), ..
            } => id,
            Edit::Amend { draft: None, .. } | Edit::Split { .. } | Edit::Squash { .. } => {
                &self.expected.head
            }
            Edit::Undo { .. } => anyhow::bail!("undo is not a commit producer"),
        })
    }
}

/// Integration and transfer must agree on the exact operation that produced
/// a version. Undo merely re-points a ref and must not introduce a dependency.
pub(crate) struct Producers<'a> {
    by_request: HashMap<(&'a str, &'a str), (&'a Id, &'a Rewrite)>,
}

impl<'a> Producers<'a> {
    pub(crate) fn new(events: &'a [(Id, Rewrite)]) -> Result<Self> {
        let mut by_request = HashMap::new();
        for (id, event) in events {
            if !matches!(event.edit, Edit::Undo { .. }) {
                let key = (event.actor.as_str(), event.request.as_str());
                ensure!(
                    by_request.insert(key, (id, event)).is_none(),
                    "ambiguous rewrite origin"
                );
            }
        }
        Ok(Self { by_request })
    }

    pub(crate) fn get(&self, id: &str, c: &Commit) -> Result<Option<(&'a Id, &'a Rewrite)>> {
        let intent = match &c.origin {
            crate::Origin::Ordinary => return Ok(None),
            crate::Origin::Unknown => anyhow::bail!("unknown history provenance: {id}"),
            crate::Origin::Rewrite(intent) => intent,
        };
        let &(rid, event) = self
            .by_request
            .get(&(c.author.as_str(), c.operation.as_str()))
            .ok_or_else(|| crate::gap::Missing::new("rewrite-intent", intent))
            .context("missing rewrite dependency; supply the event for this output")?;
        ensure!(
            event.intent()? == *intent && event.new.iter().any(|out| out == id),
            "conflicting rewrite dependency: {id}"
        );
        Ok(Some((rid, event)))
    }
}
fn intent(task: &str, expected: &Tip, edit: &Edit) -> Result<Id> {
    Ok(digest(
        REWRITE,
        &serde_json::to_vec(&(task, expected, edit))?,
    ))
}

impl Repo {
    pub(crate) fn relations(&self) -> Result<Vec<(Id, Rewrite)>> {
        #[cfg(feature = "hub-trials")]
        let _phase = self.prepare.phase("rewrites");
        let mut q = self
            .db
            // The literal predicate also selects the partial index on new stores.
            .prepare("SELECT id FROM objects WHERE kind='rewrite' ORDER BY id")?;
        let ids = q.query_map([], |row| row.get::<_, Id>(0))?;
        let mut out = vec![];
        for id in ids {
            let id = id?;
            let event = serde_json::from_slice(&self.get(REWRITE, &id)?)?;
            out.push((id, event));
        }
        Ok(out)
    }
    /// One row per operation (two concurrent amends are not one split).
    pub fn successors(&self, old: &str) -> Result<Vec<Rewrite>> {
        Ok(self
            .relations()?
            .into_iter()
            .map(|(_, r)| r)
            .filter(|r| r.old.iter().any(|v| v == old))
            .collect())
    }
    // Derive the complete split from immutable inputs. The receiver must not
    // rely on the sender to pick a valid intermediate snapshot or move graph.
    fn split_plan(&self, c: &Commit, first: &[String]) -> Result<(Patch, (Edges, Edges))> {
        let [parent] = c.parents.as_slice() else {
            anyhow::bail!("invalid split parent")
        };
        let [before, after] = self.changed_indexes(&self.commit(parent)?.snapshot, &c.snapshot)?;
        let mut patch = Patch::new();
        for p in first {
            crate::check_path(p)?;
            ensure!(before.get(p) != after.get(p), "not changed: {p}");
            ensure!(
                patch.insert(p.clone(), after.get(p).cloned()).is_none(),
                "duplicate split path"
            );
        }
        ensure!(!patch.is_empty(), "empty first part");
        let edges = c
            .renames
            .as_ref()
            .context("cannot split a legacy commit without rename provenance")?;
        let groups = partition_renames(edges, &patch, &before, &after)?;
        Ok((patch, groups))
    }

    /// In addition to closure's dependency and parent checks, check the
    /// transformation itself, including every move edge, against local data.
    pub(crate) fn validate_transformation(&self, r: &Rewrite) -> Result<()> {
        ensure!(r.task != "main", "cannot rewrite main");
        let input = self.commit(&r.expected.head)?;
        let output = self.commit(&r.result.head)?;
        let [parent] = input.parents.as_slice() else {
            anyhow::bail!("invalid rewrite parent")
        };
        let (message, moves) = match &r.edit {
            Edit::Split { first } => {
                let (patch, (selected, remaining)) = self.split_plan(&input, first)?;
                let part = self.commit(r.new.first().context("missing first part")?)?;
                // A full audit must not write even provisional index nodes.
                let [before, after] =
                    self.changed_indexes(&self.commit(parent)?.snapshot, &part.snapshot)?;
                let actual: Patch = before
                    .keys()
                    .chain(after.keys())
                    .map(|p| (p.clone(), after.get(p).cloned()))
                    .collect();
                ensure!(
                    part.snapshot != input.snapshot
                        && actual == patch
                        && part.renames == Some(selected)
                        && part.message == format!("{} (1/2)", input.message),
                    "incorrect split contents"
                );
                (format!("{} (2/2)", input.message), Some(remaining))
            }
            Edit::Squash { message } => (
                message.clone(),
                combine(self.commit(parent)?.renames, input.renames),
            ),
            Edit::Amend { message, draft } => {
                let moves = if let Some(draft) = draft {
                    combine(input.renames, self.commit(draft)?.renames)
                } else {
                    input.renames
                };
                (message.clone(), moves)
            }
            Edit::Undo { .. } => anyhow::bail!("undo is local only"),
        };
        ensure!(
            output.message == message && output.renames == moves,
            "incorrect rewrite message or moves"
        );
        Ok(())
    }

    pub fn rewrite(&self, task: &str, expected: &Tip, request: &str, edit: Edit) -> Result<Tip> {
        ensure!(task != "main", "rewrite a task, never main");
        let payload = intent(task, expected, &edit)?;
        if let Some(result) = self.replay(&self.actor, request, &payload)? {
            return Ok(result);
        }
        let head = &expected.head;
        let c = self.commit(head)?;
        ensure!(c.parents.len() == 1, "expected a single-parent tip");
        ensure!(
            c.origin != crate::Origin::Unknown,
            "unknown commit provenance"
        );
        let parent = &c.parents[0];
        let mut old = vec![head.clone()];
        let mut new = vec![];
        let make = |parents, snapshot, message, renames| {
            self.put_json(
                COMMIT,
                &Commit {
                    parents,
                    snapshot,
                    message,
                    author: self.actor.clone(),
                    operation: request.into(),
                    origin: crate::Origin::Rewrite(payload.clone()),
                    renames,
                },
            )
        };
        // Compute the split before taking the writer lock; all inputs are immutable.
        let split = match &edit {
            Edit::Split { first } => Some(self.split_plan(&c, first)?),
            _ => None,
        };
        let tx = self.write()?;
        if let Some(result) = self.replay(&self.actor, request, &payload)? {
            return Ok(result);
        }
        ensure!(self.tip(task)? == *expected, "stale rewrite");
        match &edit {
            Edit::Amend { message, draft } => {
                let (snapshot, renames) = if let Some(id) = draft {
                    let d = self.commit(id)?;
                    ensure!(d.parents == [head.clone()], "draft must be a direct child");
                    (d.snapshot, combine(c.renames, d.renames))
                } else {
                    (c.snapshot, c.renames)
                };
                new.push(make(c.parents, snapshot, message.clone(), renames)?);
            }
            Edit::Split { .. } => {
                let (patch, (selected, remaining)) = split.context("missing split plan")?;
                let middle = self.patch(&self.commit(parent)?.snapshot, &patch)?;
                ensure!(middle != c.snapshot, "empty second part");
                let first = make(
                    c.parents,
                    middle,
                    format!("{} (1/2)", c.message),
                    Some(selected),
                )?;
                new.push(first.clone());
                new.push(make(
                    vec![first],
                    c.snapshot,
                    format!("{} (2/2)", c.message),
                    Some(remaining),
                )?);
            }
            Edit::Squash { message } => {
                let prior = self.commit(parent)?;
                ensure!(prior.parents.len() == 1, "cannot squash root or merge");
                old.insert(0, parent.clone());
                new.push(make(
                    prior.parents,
                    c.snapshot,
                    message.clone(),
                    combine(prior.renames, c.renames),
                )?);
            }
            Edit::Undo { request: original } => {
                let prior = self
                    .relations()?
                    .into_iter()
                    .map(|(_, r)| r)
                    .find(|r| {
                        r.actor == self.actor
                            && r.request == *original
                            && r.task == task
                            && r.result == *expected
                    })
                    .context("not the current local rewrite")?;
                let original_payload = prior.intent()?;
                ensure!(
                    self.replay(&self.actor, original, &original_payload)?
                        .as_ref()
                        == Some(expected),
                    "missing local receipt"
                );
                self.commit(&prior.expected.head)?;
                new.push(prior.expected.head);
            }
        }
        let result = self.advance(task, expected, new.last().unwrap())?;
        let event = Rewrite {
            actor: self.actor.clone(),
            request: request.into(),
            task: task.into(),
            edit,
            old,
            new,
            expected: expected.clone(),
            result: result.clone(),
        };
        self.put_json(REWRITE, &event)?;
        self.remember(&self.actor, request, &payload, &result)?;
        tx.commit()?;
        Ok(result)
    }
}
