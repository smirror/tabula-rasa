use super::inverse;
use crate::{File, Id, Origin, Repo, resolve::MergeBase, tree::Index};
use anyhow::Result;
use std::collections::BTreeSet;

pub(super) fn check(
    repo: &Repo,
    common: &MergeBase,
    right: &str,
    [(before, old), (after, new)]: [(&str, &Index); 2],
    paths: &BTreeSet<&String>,
    entry: impl Fn(&str, &str) -> Result<Option<File<Id>>>,
    conflict: impl Fn(&str, &str) -> anyhow::Error,
) -> Result<()> {
    for (from, to) in common.left_moves.union(&common.right_moves) {
        for path in [from, to] {
            if paths.contains(path) {
                return Err(conflict("ambiguous rename at merge", path));
            }
        }
    }

    let base = repo.commit(&common.base)?.snapshot;
    let mut checks = Vec::new();
    for &path in paths {
        let file = entry(&base, path)?;
        // Unrelated lines may differ from both endpoints. Require exactly
        // one direction at the fork and keep it fixed across later resets.
        let (old, new) = (old.get(path), new.get(path));
        let forward = inverse(repo, path, new, old, file.as_ref())?.is_some();
        let backward = inverse(repo, path, old, new, file.as_ref())?.is_some();
        let (source, target, identity) = match (forward, backward) {
            (true, false) => (old, new, before),
            (false, true) => (new, old, after),
            _ => return Err(conflict("ambiguous merge base", path)),
        };
        checks.push((path, source, target, identity));
    }

    // Only a linear ordinary side proves continuous identity from this
    // base. Fail closed at rewrites or nested joins rather than following
    // paths outside that interval or revisiting shared histories.
    let mut head = right.to_owned();
    while head != common.base {
        let commit = repo.commit(&head)?;
        let [parent] = commit.parents.as_slice() else {
            return Err(conflict("unverified merge side", &head));
        };
        if commit.origin != Origin::Ordinary {
            return Err(conflict("unverified merge side", &head));
        }
        for &(path, source, target, identity) in &checks {
            let file = entry(&commit.snapshot, path)?;
            if file.as_ref() != source
                && inverse(repo, path, target, source, file.as_ref())?.is_none()
            {
                return Err(conflict("overlapping change on merge side", path));
            }
            if head == right
                && file.is_some()
                && repo.trace_identity(right, path)?.file_id
                    != repo.trace_identity(identity, path)?.file_id
            {
                return Err(conflict("file replacement on merge side", path));
            }
        }
        head = parent.clone();
    }
    Ok(())
}
