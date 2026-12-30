//! Build correctly addressed objects without going through the path-checked
//! editor. A valid digest is not evidence that a snapshot can be restored.
use super::*;
use crate::{Commit, Origin, store::COMMIT};

fn chain(r: &Repo, suffix: &[u8], mut child: Id) -> Result<Id> {
    for &edge in suffix.iter().rev() {
        child = r.put_json(
            NODE,
            &Node {
                file: None,
                children: BTreeMap::from([(edge, child)]),
            },
        )?;
    }
    Ok(child)
}
fn version(r: &Repo, parent: &str, snapshot: Id, key: &str) -> Result<Id> {
    r.put_json(
        COMMIT,
        &Commit {
            snapshot,
            parents: vec![parent.into()],
            author: r.actor.clone(),
            message: key.into(),
            operation: key.into(),
            origin: Origin::Ordinary,
            renames: Some(vec![]),
        },
    )
}
fn compare(r: &Repo, base: &str, ok: bool) -> Result<()> {
    let root = r.commit(base)?.snapshot;
    let side = |name: &str| -> Result<Id> {
        let patch = Patch::from([(
            name.into(),
            Some(File::plain(r.put(BLOB, name.as_bytes())?)),
        )]);
        version(r, base, r.patch(&root, &patch)?, name)
    };
    let left = side("left")?;
    let right = side("right")?;
    r.branch("left", &left)?;
    let full = r.propose_full("left", &right);
    let incremental = r.propose("left", &right);
    assert_eq!(full.is_ok(), ok, "full comparison: {full:?}");
    assert_eq!(
        incremental.is_ok(),
        ok,
        "incremental comparison: {incremental:?}"
    );
    if ok {
        assert_eq!(full?, incremental?);
    }
    assert_eq!(r.tip("left")?.head, left);
    Ok(())
}

#[test]
fn invalid_shared_radix_paths_cannot_be_certified_or_published() -> Result<()> {
    for (suffix, ok) in [
        (b"normal".to_vec(), true),
        (vec![b'a'; 238], true),
        (vec![b'a'; 239], false),
        (vec![0x80], false),
        (b".git".to_vec(), false),
        (b"..".to_vec(), false),
        (b"bad//file".to_vec(), false),
        (b"Upper".to_vec(), false),
    ] {
        let dir = tempfile::tempdir()?;
        let r = Repo::init(dir.path().join("db"))?;
        let initial = r.tip("main")?;
        let leaf = r.put_json(
            NODE,
            &Node {
                file: Some(File::plain(r.put(BLOB, b"value")?)),
                ..Default::default()
            },
        )?;
        let shared = chain(&r, &suffix, leaf.clone())?;
        let root = r.put_json(
            NODE,
            &Node {
                file: None,
                children: BTreeMap::from([(b'v', leaf), (b'x', chain(&r, b"/", shared)?)]),
            },
        )?;
        let base = version(&r, &initial.head, root, "base")?;
        // A scoped verifier can legitimately read v even when x is invalid.
        let c = r.propose("main", &base)?;
        let proof = r.verify(&c, &["v".into()], &["/usr/bin/true".into()])?;
        let received = r.submit("main", &base, "receive", &[]);
        compare(&r, &base, ok)?;
        assert_eq!(r.index(&base).is_ok(), ok);
        assert_eq!(r.audit_full(&base).is_ok(), ok);
        assert_eq!(r.send(&base, std::io::sink()).is_ok(), ok);
        assert_eq!(received.is_ok(), ok);
        assert_eq!(r.status("main", "receive")?.is_some(), ok);
        assert_eq!(r.adopt(&proof, "admit").is_ok(), ok);
        if ok {
            assert_eq!(r.tip("main")?.head, base);
        } else {
            assert_eq!(r.tip("main")?, initial);
        }
    }
    Ok(())
}

#[test]
fn identical_subtree_at_another_prefix_requires_a_new_path_proof() -> Result<()> {
    for cache in ["metadata", "complete", "none", "legacy"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let r = Repo::init(&path)?;
        let genesis = r.tip("main")?;
        let leaf = r.put_json(
            NODE,
            &Node {
                file: Some(File::plain(r.put(BLOB, b"same")?)),
                ..Default::default()
            },
        )?;
        let shared = chain(&r, b".git", leaf)?;
        // z.git is legal. a/.git is not. Both paths use the same suffix ID;
        // the valid alias is visited first even in one uncached closure.
        let mut root = Node {
            file: None,
            children: BTreeMap::from([(b'z', shared.clone())]),
        };
        let valid = version(&r, &genesis.head, r.put_json(NODE, &root)?, "valid")?;
        match cache {
            "metadata" => {
                r.comparison_indexes([&valid, &valid, &valid], r.epoch()?)?;
            }
            "complete" => {
                r.submit("main", &valid, "good", &[])?;
            }
            _ => {}
        }
        root.children.insert(b'a', chain(&r, b"/", shared)?);
        let invalid = version(&r, &genesis.head, r.put_json(NODE, &root)?, "invalid")?;
        if cache == "legacy" {
            // Simulate the previous schema including a stale commit proof.
            let tx = r.write()?;
            for id in tx.object_ids(None)? {
                let (kind, _) = tx.object(&id)?.unwrap();
                tx.put("certified", &[&id], &(kind, r.epoch()?, None::<String>))?;
            }
            tx.commit()?;
        }
        drop(r);
        let r = Repo::open(&path)?;
        compare(&r, &invalid, false)?;
        assert!(r.index(&invalid).is_err());
        assert!(r.audit_full(&invalid).is_err());
        assert!(r.submit("main", &invalid, "bad", &[]).is_err());
        assert!(r.status("main", "bad")?.is_none());
        let c = r.propose("main", &invalid)?;
        let v = r.verify(&c, &["z.git".into()], &["/usr/bin/true".into()])?;
        assert!(r.adopt(&v, "publish").is_err());
        assert_eq!(r.tip("main")?, genesis);
        r.audit_full(&valid)?;
        r.submit("main", &valid, "after", &[])?;
    }
    Ok(())
}

#[test]
fn conflicting_or_unknown_subtree_does_not_acquire_a_path_proof() -> Result<()> {
    for state in ["missing", "namespace", "empty"] {
        let dir = tempfile::tempdir()?;
        let r = Repo::init(dir.path().join("db"))?;
        let initial = r.tip("main")?;
        let file = File::plain(r.put(BLOB, b"value")?);
        let leaf = r.put_json(
            NODE,
            &Node {
                file: Some(file.clone()),
                ..Default::default()
            },
        )?;
        let child = match state {
            "missing" => "0".repeat(64),
            "namespace" => r.put_json(
                NODE,
                &Node {
                    file: Some(file),
                    children: BTreeMap::from([(b'/', chain(&r, b"child", leaf.clone())?)]),
                },
            )?,
            _ => r.put_json(NODE, &Node::default())?,
        };
        let root = r.put_json(
            NODE,
            &Node {
                file: None,
                children: BTreeMap::from([(b'v', leaf), (b'x', child.clone())]),
            },
        )?;
        let base = version(&r, &initial.head, root, "input")?;
        assert!(r.submit("main", &base, "entry", &[]).is_err());
        compare(&r, &base, false)?;
        assert!(!r.certified(r.epoch()?, &child, "index", "x")?);
        assert!(r.audit_full(&base).is_err());
        let c = r.propose("main", &base)?;
        let proof = r.verify(&c, &["v".into()], &["/usr/bin/true".into()])?;
        assert!(r.adopt(&proof, "publish").is_err());
        assert_eq!(r.tip("main")?, initial);
    }
    Ok(())
}
