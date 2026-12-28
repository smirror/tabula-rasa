//! Full snapshots supplied by the test, never derived from the repository.
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use tabula_rasa::{Edit, File, Id, Origin, Repo};

pub type Model = BTreeMap<String, File<Vec<u8>>>;

#[derive(Clone, Debug)]
pub struct Expected {
    pub files: Model,
    pub parents: Vec<Id>,
    pub operation: String,
    pub renames: Option<Vec<(String, String)>>,
}

/// Transfer only the adopted ID into a newly initialized store. Supply every
/// reachable version (including rewrite inputs and drafts); init is optional.
pub fn check(
    hub: &Repo,
    fresh: &Repo,
    head: &str,
    versions: &BTreeMap<Id, Expected>,
) -> Result<()> {
    let init = fresh.tip("main")?;
    ensure!(
        init.generation == 0 && fresh.tip("work")? == init,
        "expected a fresh store"
    );
    let mut bundle = Vec::new();
    hub.send(head, &mut bundle)?;
    ensure!(
        fresh.receive(bundle.as_slice(), "p9-check")? == head,
        "wrong received ID"
    );
    fresh.audit_full(head)?;

    // P8 exposes rewrite edges from the old side only. A rewrite output
    // without a matching edge means the model omitted its entire input set.
    let mut inputs = BTreeMap::new();
    for id in versions.keys() {
        for event in fresh.successors(id)? {
            let mut old = event.old;
            if let Edit::Amend { draft, .. } = event.edit {
                old.extend(draft);
            }
            for output in event.new {
                inputs.insert(output, old.clone());
            }
        }
    }

    let root = Expected {
        files: Model::new(),
        parents: vec![],
        operation: "init".into(),
        renames: None,
    };
    let mut pending = vec![head.to_owned()];
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let expected = versions
            .get(&id)
            .or_else(|| (id == init.head).then_some(&root))
            .with_context(|| format!("unexpected reachable commit: {id}"))?;
        let commit = fresh.commit(&id)?;
        ensure!(
            commit.parents == expected.parents,
            "parent order mismatch: {id}"
        );
        ensure!(
            commit.operation == expected.operation,
            "operation mismatch: {id}"
        );
        ensure!(
            commit.renames == expected.renames,
            "rename metadata mismatch: {id}"
        );
        pending.extend(commit.parents);
        if matches!(commit.origin, Origin::Rewrite(_)) {
            pending.extend(
                inputs
                    .remove(&id)
                    .with_context(|| format!("missing rewrite inputs: {id}"))?,
            );
        }

        let index = fresh.index(&id)?;
        ensure!(
            index.len() == expected.files.len(),
            "file count mismatch: {id}"
        );
        for (path, entry) in index {
            let file = expected
                .files
                .get(&path)
                .with_context(|| format!("unexpected path: {id}:{path}"))?;
            let actual = fresh.read(&id, &path)?;
            ensure!(actual.data == file.data, "content mismatch: {id}:{path}");
            ensure!(
                actual.executable == file.executable && entry.executable == file.executable,
                "executable mismatch: {id}:{path}"
            );
        }
    }
    ensure!(seen.contains(&init.head), "init not reachable");
    for id in versions.keys() {
        ensure!(seen.contains(id), "expected commit not reachable: {id}");
    }
    Ok(())
}
