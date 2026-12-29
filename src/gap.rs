//! Distinguish proven absence of an input from malformed evidence and denial.
//! Only an authorized operation can turn a local Missing into a wire Need.
use crate::Id;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug)]
pub(crate) struct Missing {
    kind: String,
    id: Id,
    at: Option<Id>,
    prefix: Option<String>,
}

impl Missing {
    pub(crate) fn new(kind: &str, id: &str) -> Self {
        Self {
            kind: kind.into(),
            id: id.into(),
            at: None,
            prefix: None,
        }
    }

    /// A saved answer belongs to a decision, not to either input version.
    pub(crate) fn decision(mut error: anyhow::Error, path: Option<&str>) -> anyhow::Error {
        if let Some(m) = error.downcast_mut::<Self>() {
            if let Some(path) = path {
                m.prefix = Some(path.into());
            } else {
                m.kind = "decision".into();
            }
        }
        error
    }

    pub(crate) fn locate(
        mut error: anyhow::Error,
        at: Option<&str>,
        prefix: &str,
    ) -> anyhow::Error {
        if let Some(m) = error.downcast_mut::<Self>() {
            m.at = at.map(str::to_owned);
            m.prefix = at.map(|_| prefix.to_owned());
        }
        error
    }
}
impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "missing {}: {}", self.kind, self.id)?;
        if let (Some(version), Some(prefix)) = (&self.at, &self.prefix) {
            write!(f, " at {version} prefix {prefix:?}")?;
        }
        Ok(())
    }
}
impl std::error::Error for Missing {}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Need {
    pub boundary: Id,
    operation: String,
    kind: String,
    object: Id,
    version: Option<Id>,
    prefix: Option<String>,
}
fn valid(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl Need {
    pub(crate) fn matches_read(&self, op: &str, head: &str, paths: &[String]) -> bool {
        if self.operation != op || self.boundary != head || !self.valid_scope() {
            return false;
        }
        let version = self.version.as_deref();
        let path = self.prefix.as_deref();
        match (op, self.kind.as_str()) {
            ("fetch", "commit") => self.object == head && version.is_none() && path.is_none(),
            ("fetch", "node") => {
                version == Some(head)
                    && path.is_some_and(|prefix| paths.iter().any(|p| p.starts_with(prefix)))
            }
            ("fetch", "blob") => {
                version == Some(head) && path.is_some_and(|file| paths.iter().any(|p| p == file))
            }
            ("identity" | "pull", "commit") => version.is_none() && path.is_none(),
            // Identity walks can cross a rename or a comparison parent. Its
            // actual ancestral path need not start with today's file name.
            ("identity", "node") => version.is_some() && path.is_some(),
            ("identity", "rewrite-intent") => {
                // The head's intent is looked up before following a rename
                // or comparison parent. Only later cursors can change names.
                matches!(paths, [requested] if version.is_some() && path.is_some_and(|actual| {
                    if version==Some(head) { actual==requested } else { actual.is_empty() || crate::check_path(actual).is_ok() }
                }))
            }
            ("pull", "node") => version.is_some() && path.is_some(),
            ("pull", "blob") => {
                version.is_some() && path.is_some_and(|p| crate::check_path(p).is_ok())
            }
            ("pull", "rewrite-intent") => version.is_none() && path.is_none(),
            _ => false,
        }
    }
    fn valid_scope(&self) -> bool {
        valid(&self.boundary)
            && valid(&self.object)
            && self.version.as_deref().is_none_or(valid)
            && (matches!(
                self.kind.as_str(),
                "commit" | "node" | "blob" | "rewrite-intent"
            ) || (self.operation == "reuse-answer" && self.kind == "decision")
                || (self.version.is_none()
                    && self.prefix.is_none()
                    && match (self.operation.as_str(), self.kind.as_str()) {
                        ("check", "candidate") | ("retry" | "publish", "verified") => {
                            self.object == self.boundary
                        }
                        // The requested proof names the missing candidate.
                        ("retry" | "publish", "candidate") => true,
                        _ => false,
                    }))
            && self.prefix.as_ref().is_none_or(|p| {
                p.len() <= 240 && p.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            })
    }
    pub(crate) fn decision_input(
        mut error: anyhow::Error,
        op: &str,
        ticket: &str,
        source: &str,
        automatic: &[String],
    ) -> anyhow::Error {
        // A disjoint-line merge can produce a blob in neither parent.
        // Re-inspection regenerates it; no source push can repair it.
        if let Some(m) = error.downcast_mut::<Missing>()
            && m.kind == "blob"
            && m.at.as_deref() == Some(source)
            && m.prefix
                .as_ref()
                .is_some_and(|path| automatic.contains(path))
        {
            m.at = None;
            return Self::for_operation(error, "reinspect", ticket);
        }
        Self::for_operation(error, op, ticket)
    }
    pub(crate) fn for_operation(
        error: anyhow::Error,
        operation: &str,
        boundary: &str,
    ) -> anyhow::Error {
        if let Some(m) = error.downcast_ref::<Missing>() {
            let need = Self {
                operation: operation.into(),
                boundary: boundary.into(),
                kind: m.kind.clone(),
                object: m.id.clone(),
                version: m.at.clone(),
                prefix: m.prefix.clone(),
            };
            if need.valid_scope() {
                return need.into();
            }
        }
        error
    }
}
impl fmt::Display for Need {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "hub needs {}",
            serde_json::to_string(self).map_err(|_| fmt::Error)?
        )
    }
}
impl std::error::Error for Need {}

impl crate::Repo {
    /// Use the failing read's own version, or the root of the walk that
    /// reached it. A full audit can stop at an entirely unrelated gap first.
    pub(crate) fn comparison_failure(
        &self,
        error: anyhow::Error,
        walk_root: Option<&str>,
    ) -> anyhow::Error {
        if self.hub_guard.get().is_some()
            && let Some(missing) = error.downcast_ref::<Missing>()
            && let Some(boundary) = missing.at.clone().or_else(|| walk_root.map(str::to_owned))
        {
            return Need::for_operation(error, "compare", &boundary);
        }
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Repo,
        resolve::{BaseIssue, Combination},
        store::COMMIT,
    };

    #[test]
    fn complete_dags_and_incomplete_inputs_are_distinct() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::init(dir.path().join("dag"))?;
        let root = repo.tip("main")?.head;
        let add = |message: &str, parents: Vec<Id>| {
            let mut c = repo.commit(&root)?;
            c.message = message.into();
            c.renames = (parents.len() == 1).then(Vec::new);
            c.parents = parents;
            repo.put_json(COMMIT, &c)
        };
        let a = add("a", vec![root.clone()])?;
        let b = add("b", vec![root.clone()])?;
        let left = add("left", vec![a.clone(), b.clone()])?;
        let right = add("right", vec![b.clone(), a.clone()])?;
        let separate = add("other", vec![])?;
        for full in [false, true] {
            for (l, r, expected) in [
                (&a, &b, None),
                (&left, &right, Some(BaseIssue::Multiple)),
                (&left, &separate, Some(BaseIssue::Disjoint)),
            ] {
                match repo.combine("main", l, r, full)? {
                    Combination::Ready(base, _) => {
                        assert_eq!(expected, None);
                        assert_eq!(base, root);
                    }
                    Combination::NoBase(issue) => assert_eq!(Some(issue), expected),
                    _ => panic!("unexpected content conflict"),
                }
            }
            let unknown = "a".repeat(64);
            let Err(err) = repo.combine("main", &left, &unknown, full) else {
                panic!("missing version treated as history")
            };
            let missing = err.downcast_ref::<Missing>().unwrap();
            assert_eq!(missing.id, unknown);
            assert_eq!(missing.kind, "commit");
        }
        assert_eq!(repo.tip("main")?.head, root);
        Ok(())
    }
}
