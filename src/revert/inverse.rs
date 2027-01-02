//! Plan against immutable heads only. Never infer a move from matching bytes.
mod lines;
mod side;
#[cfg(test)]
use crate::ErrorCode;
use crate::{Change, File, Id, Origin, Repo, store::BLOB};
use anyhow::Result;
use lines::distinct_lines;
use std::collections::BTreeSet;

pub(super) fn plan(
    repo: &Repo,
    before: &str,
    after: &str,
    current: &str,
) -> Result<Vec<Change<Vec<u8>>>> {
    let conflict = |reason: &str, path: &str| {
        anyhow::Error::new(super::Conflict {
            reason: Some(reason.to_owned()),
            path: path.to_owned(),
            before: before.to_owned(),
            after: after.to_owned(),
            current: current.to_owned(),
        })
    };
    let start = repo.commit(after)?;
    let [old, new] = repo.changed_indexes(&repo.commit(before)?.snapshot, &start.snapshot)?;
    let paths: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    if paths.is_empty() {
        return Err(conflict("empty integration delta", "no changed paths"));
    }

    // Comparing snapshots alone misses a move followed by recreation at
    // the old name with identical bytes. Inspect the actual stage edges.
    let stage = repo
        .merge_base(before, after, true)?
        .map_err(|e| conflict(e.reason(), after))?;
    if stage.base != before {
        return Err(conflict("not an integration descendant", after));
    }
    for (from, to) in stage.right_moves {
        for path in [&from, &to] {
            if paths.contains(path) {
                return Err(conflict("cannot invert rename", path));
            }
        }
    }
    let mut identities = std::collections::BTreeMap::new();
    for path in new.keys() {
        let id = repo.trace_identity(after, path)?.file_id;
        if old.contains_key(path) && repo.trace_identity(before, path)?.file_id != id {
            return Err(conflict("integration replaced file identity", path));
        }
        identities.insert(path, id);
    }

    let entry = |snapshot: &str, path: &str| {
        repo.lookup_with(snapshot, path, false, |id, prefix| {
            let node = repo.node(id)?;
            if (prefix == path && node.children.contains_key(&b'/'))
                || (node.file.is_some() && path[prefix.len()..].starts_with('/'))
            {
                return Err(conflict("namespace conflict", path));
            }
            Ok(node)
        })
    };

    // Check *each* intervening state against the integration result. An
    // endpoint comparison alone would miss a later edit followed by a reset.
    let mut patch = Vec::new();
    let mut head = current.to_owned();
    loop {
        let commit = repo.commit(&head)?;
        if head != after
            && let [left, right] = commit.parents.as_slice()
        {
            // Even different parent blobs may carry the same edit. Require
            // an unambiguous three-way result, not just matching endpoints.
            let common = repo
                .merge_base(left, right, true)?
                .map_err(|e| conflict(e.reason(), &head))?;
            side::check(
                repo,
                &common,
                right,
                [(before, &old), (after, &new)],
                &paths,
                entry,
                conflict,
            )?;
            let base = repo.commit(&common.base)?.snapshot;
            let left = repo.commit(left)?.snapshot;
            let right = repo.commit(right)?.snapshot;
            for &path in &paths {
                if !independent_merge(repo, path, [&base, &left, &right, &commit.snapshot])? {
                    return Err(conflict("ambiguous contribution at merge", path));
                }
            }
        }
        for &path in &paths {
            let file = entry(&commit.snapshot, path)?;
            // A merge can replace identity without changing the entry.
            if head != after
                && commit.parents.len() == 2
                && file.is_some()
                && let Some(id) = identities.get(path)
                && repo.trace_identity(&head, path)?.file_id != *id
            {
                return Err(conflict("later file replacement", path));
            }
            if head != current && file.as_ref() == new.get(path) {
                continue;
            }
            let change = inverse(repo, path, old.get(path), new.get(path), file.as_ref())?
                .ok_or_else(|| conflict("overlapping later change", path))?;
            if head == current {
                patch.push(change);
            }
        }
        if head == after {
            return Ok(patch);
        }
        head = match commit.parents.as_slice() {
            [parent] | [parent, _] if commit.origin == Origin::Ordinary => parent.clone(),
            _ => return Err(conflict("not a verified first-parent descendant", &head)),
        };
        if head == after {
            return Ok(patch);
        }
    }
}

// A hand-picked answer must not silently turn another author's overlapping
// change into a reversible one. Check only the paths in the requested delta.
fn independent_merge(repo: &Repo, path: &str, roots: [&str; 4]) -> Result<bool> {
    let [base, left, right, merged] = roots.map(|root| repo.entry_at(root, path));
    let (base, left, right, merged) = (base?, left?, right?, merged?);
    if base == right {
        return Ok(merged == left);
    }
    if base == left {
        return Ok(merged == right);
    }
    let [Some(base), Some(left), Some(right), Some(merged)] = [base, left, right, merged] else {
        return Ok(false);
    };
    if [&left, &right, &merged]
        .iter()
        .any(|f| f.executable != base.executable)
    {
        return Ok(false);
    }
    let Some(expected) = distinct_lines(
        &repo.get(BLOB, &base.data)?,
        &repo.get(BLOB, &left.data)?,
        &repo.get(BLOB, &right.data)?,
    ) else {
        return Ok(false);
    };
    Ok(expected == repo.get(BLOB, &merged.data)?)
}

fn inverse(
    repo: &Repo,
    path: &str,
    before: Option<&File<Id>>,
    after: Option<&File<Id>>,
    current: Option<&File<Id>>,
) -> Result<Option<Change<Vec<u8>>>> {
    let file = match (before, after, current) {
        (None, Some(base), Some(now)) if now == base => {
            return Ok(Some(Change::Delete(path.into())));
        }
        (Some(old), None, None) => File {
            data: repo.get(BLOB, &old.data)?,
            executable: old.executable,
        },
        (Some(old), Some(base), Some(now)) => {
            let executable = if old.executable == base.executable {
                now.executable
            } else if now.executable == base.executable {
                old.executable
            } else {
                return Ok(None);
            };
            let data = if old.data == base.data {
                repo.get(BLOB, &now.data)?
            } else if now.data == base.data {
                repo.get(BLOB, &old.data)?
            } else {
                let Some(bytes) = distinct_lines(
                    &repo.get(BLOB, &base.data)?,
                    &repo.get(BLOB, &old.data)?,
                    &repo.get(BLOB, &now.data)?,
                ) else {
                    return Ok(None);
                };
                bytes
            };
            File { data, executable }
        }
        _ => return Ok(None),
    };
    Ok(Some(Change::Put(path.into(), file)))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Edit = Change<Vec<u8>>;

    fn put(data: &str, executable: bool) -> Edit {
        Change::Put(
            "a".into(),
            File {
                data: data.as_bytes().to_vec(),
                executable,
            },
        )
    }

    fn record(repo: &Repo, edit: Edit) -> Result<Id> {
        let tip = repo.tip("work")?;
        let key = format!("record-{}", tip.generation);
        Ok(repo
            .record_fast("work", &tip, vec![edit.clone()], &key, &key, |_| {
                let Change::Put(_, file) = &edit else {
                    unreachable!()
                };
                Ok(file.clone())
            })?
            .head)
    }

    fn rejected(repo: &Repo, before: &str, after: &str, current: &str) {
        let err = plan(repo, before, after, current).unwrap_err();
        assert_eq!(crate::classify_error(&err), ErrorCode::Conflict);
        for id in [before, after, current] {
            assert!(err.to_string().contains(id), "{err}");
        }
    }

    #[test]
    fn added_file_and_disjoint_later_path() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = repo.tip("work")?.head;
        let after = record(&repo, put("new", false))?;
        let current = record(&repo, Change::Put("b".into(), File::plain(vec![1])))?;
        assert_eq!(
            plan(&repo, &before, &after, &current)?,
            vec![Change::Delete("a".into())]
        );
        Ok(())
    }

    #[test]
    fn aligned_lines_keep_later_mode_and_reject_overlap() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = record(&repo, put("one\ntwo\n", false))?;
        let after = record(&repo, put("first\ntwo\n", false))?;
        let current = record(&repo, put("first\nsecond\n", true))?;
        assert_eq!(
            plan(&repo, &before, &after, &current)?,
            vec![put("one\nsecond\n", true)]
        );
        let overlap = record(&repo, put("another\nsecond\n", true))?;
        rejected(&repo, &before, &after, &overlap);
        let reset = record(&repo, put("first\ntwo\n", false))?;
        rejected(&repo, &before, &after, &reset);
        Ok(())
    }

    #[test]
    fn deletion_restores_mode_but_not_over_directory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = record(&repo, put("old", true))?;
        let after = record(&repo, Change::Delete("a".into()))?;
        assert_eq!(
            plan(&repo, &before, &after, &after)?,
            vec![put("old", true)]
        );
        let current = record(&repo, Change::Put("a/b".into(), File::plain(vec![1])))?;
        rejected(&repo, &before, &after, &current);
        Ok(())
    }

    #[test]
    fn identical_recreation_and_rename_are_not_plain_additions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = repo.tip("work")?.head;
        let after = record(&repo, put("same", false))?;
        record(&repo, Change::Delete("a".into()))?;
        let current = record(&repo, put("same", false))?;
        rejected(&repo, &before, &after, &current);
        let moved = record(&repo, Change::Rename("a".into(), "b".into()))?;
        rejected(&repo, &current, &moved, &moved);
        Ok(())
    }

    #[test]
    fn restored_source_name_does_not_hide_a_rename() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = record(&repo, put("same", false))?;
        record(&repo, Change::Rename("a".into(), "b".into()))?;
        let after = record(&repo, put("same", false))?;
        let original = repo.file_identity(&before, "a")?.file_id;
        assert_eq!(original, repo.file_identity(&after, "b")?.file_id);
        assert_ne!(original, repo.file_identity(&after, "a")?.file_id);
        rejected(&repo, &before, &after, &after);
        Ok(())
    }

    #[test]
    fn same_edit_from_two_independent_branches_is_not_attributable_to_one() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = record(&repo, put("old", false))?;
        repo.branch("other", &before)?;
        let left = record(&repo, put("new", false))?;
        let right = repo
            .record_fast(
                "other",
                &repo.tip("other")?,
                vec![put("new", false)],
                "independent",
                "right",
                |_| Ok(File::plain(b"new".to_vec())),
            )?
            .head;
        assert_ne!(left, right);
        let crate::resolve::Combination::Ready(_, merged) =
            repo.combine("work", &left, &right, false)?
        else {
            anyhow::bail!("expected a clean merge")
        };
        assert_eq!(repo.commit(&merged)?.parents, [left.clone(), right.clone()]);
        rejected(&repo, &before, &left, &merged);
        rejected(&repo, &before, &right, &merged);
        Ok(())
    }

    #[test]
    fn overlapping_resolution_with_different_parent_bytes_is_not_independent() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = record(&repo, put("old\ntwo\n", false))?;
        repo.branch("other", &before)?;
        let left = record(&repo, put("new\ntwo\n", false))?;
        let file = File::plain(b"new\nsecond\n".to_vec());
        let right = repo
            .record_fast(
                "other",
                &repo.tip("other")?,
                vec![Change::Put("a".into(), file.clone())],
                "independent",
                "right",
                |_| Ok(file.clone()),
            )?
            .head;
        repo.submit("main", &left, "left", &[])?;
        repo.submit("main", &right, "right", &[])?;
        let batch = repo.batch("main", 2)?;
        assert_eq!(batch.included, ["left"]);
        let candidate = repo.resolve(
            &batch.details["right"].id,
            &[("a".into(), Some(file.clone()))].into(),
        )?;
        let checked = repo.verify_rule(&candidate, &crate::Rule::nonempty("a"), None)?;
        let merged = repo.adopt(&checked.proof, "resolved")?;
        assert_eq!(repo.commit(&merged.head)?.parents, [left.clone(), right]);
        assert_eq!(repo.read(&merged.head, "a")?, file);
        rejected(&repo, &before, &left, &merged.head);
        Ok(())
    }

    #[test]
    fn restored_target_edit_on_merged_side_conflicts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let publish = |source: &str, key: &str| -> Result<Id> {
            let candidate = repo.propose("main", source)?;
            let checked = repo.verify_rule(&candidate, &crate::Rule::nonempty("a"), None)?;
            Ok(repo.adopt(&checked.proof, key)?.head)
        };
        let before = publish(&record(&repo, put("one\ntwo\n", false))?, "seed")?;
        let after = publish(&record(&repo, put("first\ntwo\n", false))?, "target")?;
        repo.branch("other", &after)?;
        let left = record(&repo, Change::Put("b".into(), File::plain(vec![1])))?;
        for (key, data) in [("change", "another\ntwo\n"), ("restore", "first\ntwo\n")] {
            repo.record_fast(
                "other",
                &repo.tip("other")?,
                vec![put(data, false)],
                key,
                key,
                |_| Ok(File::plain(data.as_bytes().to_vec())),
            )?;
        }
        let right = repo.tip("other")?.head;
        let left = publish(&left, "left")?;
        let merged = publish(&right, "merge")?;
        assert_eq!(repo.commit(&merged)?.parents, [left, right]);
        assert_eq!(repo.read(&merged, "a")?, repo.read(&after, "a")?);
        rejected(&repo, &before, &after, &merged);
        Ok(())
    }

    #[test]
    fn follows_only_left_side_of_later_merge() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = repo.tip("work")?.head;
        repo.branch("other", &before)?;
        let left = record(&repo, put("left", false))?;
        let file = File::plain(vec![1]);
        let right = repo
            .record_fast(
                "other",
                &repo.tip("other")?,
                vec![Change::Put("b".into(), file.clone())],
                "right",
                "right",
                |_| Ok(file.clone()),
            )?
            .head;
        let crate::resolve::Combination::Ready(_, merged) =
            repo.combine("work", &left, &right, false)?
        else {
            anyhow::bail!("expected clean merge")
        };
        assert_eq!(
            plan(&repo, &before, &left, &merged)?,
            vec![Change::Delete("a".into())]
        );
        rejected(&repo, &before, &right, &merged);
        Ok(())
    }

    #[test]
    fn missing_preimage_cannot_be_substituted_by_the_current_contents() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("isolated");
        let repo = Repo::init(&path)?;
        let before = record(&repo, put("original", true))?;
        let blob = repo.index(&before)?["a"].data.clone();
        let after = record(&repo, put("changed", false))?;
        let current = record(&repo, Change::Put("other".into(), File::plain(vec![1])))?;
        let initial = repo.tip("main")?;
        // Simulate a gap in the test fixture; no original or shared DB is used.
        assert!(repo.db.remove_object(&blob)?);
        drop(repo);
        let repo = Repo::open(path)?;
        let err = plan(&repo, &before, &after, &current).unwrap_err();
        assert_eq!(crate::classify_error(&err), ErrorCode::Missing);
        assert!(err.to_string().contains(&blob), "{err}");
        assert_eq!(repo.tip("main")?, initial);
        assert_eq!(repo.tip("work")?.head, current);
        assert!(repo.batch("main", 1)?.candidate.is_none());
        assert_eq!(repo.read(&current, "a")?.data, b"changed");
        assert_eq!(repo.read(&current, "other")?.data, [1]);
        Ok(())
    }

    #[test]
    fn rejects_empty_delta_and_stale_history() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let before = record(&repo, put("old", false))?;
        let after = record(&repo, put("new", false))?;
        rejected(&repo, &after, &after, &after);
        repo.branch("other", &before)?;
        let file = File::plain(b"new".to_vec());
        let stale = repo.record_fast(
            "other",
            &repo.tip("other")?,
            vec![Change::Put("a".into(), file.clone())],
            "other",
            "other",
            |_| Ok(file.clone()),
        )?;
        rejected(&repo, &before, &after, &stale.head);
        Ok(())
    }
}
