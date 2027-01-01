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
        // A side forked before integration may still carry the old line.
        // Test applying the delta there, and undoing it on a post-target
        // fork. Keep this direction fixed even if a later edit resets it.
        let (source, target, identity) = if file.as_ref() == old.get(path) {
            (old.get(path), new.get(path), before)
        } else {
            (new.get(path), old.get(path), after)
        };
        if file.as_ref() != source && inverse(repo, path, target, source, file.as_ref())?.is_none()
        {
            return Err(conflict("ambiguous merge base", path));
        }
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
                && repo.file_identity(right, path)?.file_id
                    != repo.file_identity(identity, path)?.file_id
            {
                return Err(conflict("file replacement on merge side", path));
            }
        }
        head = parent.clone();
    }
    Ok(())
}
