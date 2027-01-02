//! Read-only snapshot proofs. Missing edges stop only their own branch.
use crate::{
    Commit, File, Id, Repo, check_path,
    gap::Missing,
    store::{BLOB, COMMIT, NODE, decode_record, valid_id},
    tree::Node,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    Snapshot,
    File(String),
    Directory(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingInput {
    pub kind: String,
    pub id: Id,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub head: Id,
    pub scope: Scope,
    pub objects: BTreeSet<Id>,
    /// Proven entries, including those whose bodies are not yet available.
    pub files: BTreeMap<String, File<Id>>,
    pub missing: Vec<MissingInput>,
}

impl Inventory {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }

    fn load(
        &mut self,
        kind: &str,
        id: &str,
        path: &str,
        read: &mut impl FnMut(&str, &str) -> Result<Vec<u8>>,
    ) -> Result<Option<Vec<u8>>> {
        ensure!(valid_id(id), "invalid {kind} id");
        match read(kind, id) {
            Ok(bytes) => {
                self.objects.insert(id.into());
                Ok(Some(bytes))
            }
            Err(e) if e.is::<Missing>() => {
                self.missing.push(MissingInput {
                    kind: kind.into(),
                    id: id.into(),
                    path: path.into(),
                });
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

impl Repo {
    /// Inspect one immutable snapshot on this handle, without following history.
    pub fn offline_inventory(&self, head: &str, scope: &Scope) -> Result<Inventory> {
        let _gate = self.db.unchecked_transaction()?;
        self.inventory_locked(head, scope)
    }

    pub(super) fn inventory_locked(&self, head: &str, scope: &Scope) -> Result<Inventory> {
        self.inspect_with(head, scope, |kind, id| self.get(kind, id))
    }

    pub(super) fn inspect_with(
        &self,
        head: &str,
        scope: &Scope,
        mut read: impl FnMut(&str, &str) -> Result<Vec<u8>>,
    ) -> Result<Inventory> {
        ensure!(
            self.session().is_none(),
            "offline inspection requires a local repository handle"
        );
        // The slash is part of the proof, not part of the caller's path.
        let target = match scope {
            Scope::Snapshot => String::new(),
            Scope::File(path) => {
                check_path(path)?;
                path.clone()
            }
            Scope::Directory(path) => {
                check_path(path)?;
                format!("{path}/")
            }
        };
        let mut inventory = Inventory {
            head: head.into(),
            scope: scope.clone(),
            objects: BTreeSet::new(),
            files: BTreeMap::new(),
            missing: Vec::new(),
        };
        // Charge every read, including missing inputs and repeated node IDs
        // under distinct prefixes. Only verified bodies can skip a read.
        let mut remaining = self.transfer_limit;
        let mut load = |inventory: &mut Inventory, kind: &str, id: &str, path: &str| {
            ensure!(remaining > 0, "offline inventory work limit exceeded");
            remaining -= 1;
            inventory.load(kind, id, path, &mut read)
        };
        let Some(bytes) = load(&mut inventory, COMMIT, head, "")? else {
            return Ok(inventory);
        };
        let commit: Commit = decode_record(&bytes)?;
        let mut pending = vec![(commit.snapshot, String::new())];
        let mut bodies = BTreeSet::new();
        while let Some((id, mut prefix)) = pending.pop() {
            let Some(bytes) = load(&mut inventory, NODE, &id, &prefix)? else {
                continue;
            };
            // Unlike commits, the existing node codec also accepts positional records.
            let node: Node = serde_json::from_slice(&bytes)?;
            node.validate_at(&prefix)?;
            ensure!(
                node.children.values().all(|id| valid_id(id))
                    && node.file.as_ref().is_none_or(|f| valid_id(&f.data)),
                "invalid tree dependency id"
            );
            if let Some(&edge) = target.as_bytes().get(prefix.len()) {
                let child = node.children.get(&edge).context("absent requested path")?;
                prefix.push(edge.into());
                pending.push((child.clone(), prefix));
                continue;
            }
            if let Some(file) = node.file {
                if !bodies.contains(&file.data)
                    && load(&mut inventory, BLOB, &file.data, &prefix)?.is_some()
                {
                    bodies.insert(file.data.clone());
                }
                inventory.files.insert(prefix.clone(), file);
            } else {
                ensure!(!matches!(scope, Scope::File(_)), "absent requested file");
            }
            if !matches!(scope, Scope::File(_)) {
                for (edge, child) in node.children.into_iter().rev() {
                    let mut path = prefix.clone();
                    path.push(edge.into());
                    pending.push((child, path));
                }
            }
        }
        Ok(inventory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Change;

    fn seed(repo: &Repo) -> Result<Id> {
        let files = BTreeMap::from([
            ("d/a", File::plain(vec![1])),
            (
                "d/sub/x",
                File {
                    data: vec![2],
                    executable: true,
                },
            ),
            ("d-alt/x", File::plain(vec![3])),
        ]);
        let edits = files
            .iter()
            .map(|(&p, f)| Change::Put(p.into(), f.clone()))
            .collect();
        Ok(repo
            .record_fast("work", &repo.tip("work")?, edits, "seed", "seed", |p| {
                Ok(files[p].clone())
            })?
            .head)
    }

    #[test]
    fn nested_directory_excludes_siblings_and_history() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = Repo::init(tmp.path().join("source"))?;
        let head = seed(&source)?;
        let local = Repo::init(tmp.path().join("local"))?;
        local.fetch_paths(&source, &head, &["d/a".into(), "d/sub/x".into()])?;
        let before = local.db.total_changes();
        let dir = local.offline_inventory(&head, &Scope::Directory("d".into()))?;
        assert!(dir.ready());
        assert_eq!(
            dir.files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["d/a", "d/sub/x"]
        );
        assert!(dir.files["d/sub/x"].executable);
        assert!(dir.objects.contains(&head));
        assert!(dir.objects.contains(&source.commit(&head)?.snapshot));
        assert!(
            local
                .offline_inventory(&head, &Scope::Snapshot)?
                .missing
                .iter()
                .any(|m| m.path == "d-")
        );
        assert_eq!(before, local.db.total_changes());
        Ok(())
    }

    #[test]
    fn sparse_frontier_is_not_proven_absence() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = Repo::init(tmp.path().join("source"))?;
        let head = seed(&source)?;
        let local = Repo::init(tmp.path().join("local"))?;
        let scope = Scope::File("d/sub/x".into());
        let empty = local.offline_inventory(&head, &scope)?;
        assert!(empty.objects.is_empty());
        assert_eq!(empty.missing[0].kind, COMMIT);
        local.fetch_paths(&source, &head, &["d/a".into()])?;
        assert!(
            local
                .offline_inventory(&head, &Scope::File("d/b".into()))
                .is_err()
        );
        let partial = local.offline_inventory(&head, &scope)?;
        assert_eq!(partial.missing[0].kind, NODE);
        assert_eq!(partial.missing[0].path, "d/s");
        local.fetch_index(&source, &head)?;
        let index = local.offline_inventory(&head, &scope)?;
        let id = &index.files["d/sub/x"].data;
        assert!(!index.ready());
        assert!(!index.objects.contains(id));
        assert_eq!(
            index.missing,
            [MissingInput {
                kind: BLOB.into(),
                id: id.clone(),
                path: "d/sub/x".into()
            }]
        );
        local.fetch_body(&source, &head, "d/sub/x")?;
        assert!(local.offline_inventory(&head, &scope)?.ready());
        Ok(())
    }

    #[test]
    fn matches_existing_positional_node_reader() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("db"))?;
        let mut c = repo.commit(&repo.tip("work")?.head)?;
        c.snapshot = repo.put(NODE, br#"[null,{}]"#)?;
        let head = repo.put_json(COMMIT, &c)?;
        assert!(repo.index(&head)?.is_empty());
        assert!(repo.offline_inventory(&head, &Scope::Snapshot)?.ready());
        Ok(())
    }

    #[test]
    fn invalid_inputs_and_wrong_object_types_fail_closed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("repo"))?;
        let head = seed(&repo)?;
        for scope in [
            Scope::Directory("d/".into()),
            Scope::File("../x".into()),
            Scope::File("d".into()),
            Scope::Directory("d/a".into()),
        ] {
            assert!(repo.offline_inventory(&head, &scope).is_err());
        }
        assert!(repo.offline_inventory("bad", &Scope::Snapshot).is_err());
        let mut commit = repo.commit(&head)?;
        for id in ["bad".into(), head] {
            commit.snapshot = id;
            let bad = repo.put_json(COMMIT, &commit)?;
            assert!(repo.offline_inventory(&bad, &Scope::Snapshot).is_err());
        }
        Ok(())
    }

    #[test]
    fn aliases_are_charged_and_validated_in_each_context() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut repo = Repo::init(tmp.path().join("repo"))?;
        let mut commit = repo.commit(&repo.tip("work")?.head)?;
        let leaf = repo.put_json(
            NODE,
            &Node {
                file: Some(File::plain(repo.put(BLOB, b"shared")?)),
                ..Node::default()
            },
        )?;
        let mut root = Node::default();
        root.children.insert(b'a', leaf.clone());
        root.children.insert(b'b', leaf.clone());
        commit.snapshot = repo.put_json(NODE, &root)?;
        let head = repo.put_json(COMMIT, &commit)?;
        assert_eq!(
            repo.offline_inventory(&head, &Scope::Snapshot)?.files.len(),
            2
        );
        repo.transfer_limit = 4;
        assert!(repo.offline_inventory(&head, &Scope::Snapshot).is_err());
        repo.transfer_limit = crate::sync::MAX_OBJECTS;
        root.children.insert(b'~', leaf);
        commit.snapshot = repo.put_json(NODE, &root)?;
        let bad = repo.put_json(COMMIT, &commit)?;
        assert!(repo.offline_inventory(&bad, &Scope::Snapshot).is_err());
        let leaf = crate::store::digest("peer", b"reader");
        repo.set_policy(&crate::hub::Policy {
            rule: crate::Rule::nonempty("src"),
            members: [(
                "reader".into(),
                crate::hub::Member {
                    leaves: vec![leaf.clone()],
                    grants: vec!["read".into()],
                },
            )]
            .into(),
        })?;
        crate::hub::Session::open(&repo, &leaf)?;
        assert!(repo.offline_inventory(&head, &Scope::Snapshot).is_err());
        Ok(())
    }
}
