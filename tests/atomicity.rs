use anyhow::Result;
use std::process::Command;
use tabula_rasa::{Change, Edit, File, Repo, Tip};

fn put(name: &str, value: &str) -> Change<Vec<u8>> {
    Change::Put(name.into(), File::plain(value.as_bytes().to_vec()))
}
fn record(r: &Repo, task: &str, id: &str, edits: &[Change<Vec<u8>>]) -> Result<Tip> {
    let plan = r.confirm(task, edits.to_vec())?;
    r.record(&plan, &[], id, "", |path| {
        Ok(edits
            .iter()
            .find_map(|op| match op {
                Change::Put(name, f) if name == path => Some(f.clone()),
                _ => None,
            })
            .unwrap())
    })
}
fn split(r: &Repo, t: &Tip, request: &str, first: &[&str]) -> Result<Tip> {
    r.rewrite(
        "work",
        t,
        request,
        Edit::Split {
            first: first.iter().map(|s| s.to_string()).collect(),
        },
    )
}
#[test]
fn split_cannot_separate_rename_endpoints_even_after_sync() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Repo::init(tmp.path().join("a"))?;
    let b = Repo::init(tmp.path().join("b"))?;
    record(&a, "work", "base", &[put("x", "one")])?;
    let t = record(
        &a,
        "work",
        "move",
        &[Change::Rename("x".into(), "y".into()), put("other", "two")],
    )?;
    let mut bytes = vec![];
    a.send(&t.head, &mut bytes)?;
    b.receive(&bytes[..], "import")?;
    let local = b.branch("peer", &t.head)?;
    for p in ["x", "y"] {
        assert!(
            split(&a, &t, "bad", &[p]).is_err(),
            "split allowed {p} alone"
        );
        assert!(
            b.rewrite(
                "peer",
                &local,
                "bad",
                Edit::Split {
                    first: vec![p.into()]
                }
            )
            .is_err()
        );
    }
    assert_eq!(a.tip("work")?, t);
    assert!(a.successors(&t.head)?.is_empty());
    let result = split(&a, &t, "both", &["x", "y"])?;
    let first = &a.commit(&result.head)?.parents[0];
    assert!(a.read(first, "x").is_err());
    assert_eq!(a.read(first, "y")?.data, b"one");
    assert!(a.read(first, "other").is_err());
    assert_eq!(a.read(&result.head, "other")?.data, b"two");
    Ok(())
}

#[test]
fn rename_chain_survives_squash_and_amend() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("db"))?;
    record(&r, "work", "base", &[put("x", "one")])?;
    record(
        &r,
        "work",
        "move1",
        &[Change::Rename("x".into(), "y".into())],
    )?;
    let t = record(
        &r,
        "work",
        "move2",
        &[Change::Rename("y".into(), "z".into()), put("other", "ok")],
    )?;
    let joined = r.rewrite(
        "work",
        &t,
        "join",
        Edit::Squash {
            message: "joined".into(),
        },
    )?;
    let fixed = r.rewrite(
        "work",
        &joined,
        "fix",
        Edit::Amend {
            message: "amended".into(),
            draft: None,
        },
    )?;
    assert!(split(&r, &fixed, "bad", &["x"]).is_err());
    let t = split(&r, &fixed, "ok", &["other"])?;
    assert!(split(&r, &t, "bad-again", &["z"]).is_err());
    assert_eq!(r.read(&t.head, "z")?.data, b"one");
    Ok(())
}

#[test]
fn sync_excludes_cancelled_private_amend_on_shared_base() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let r = Repo::init(tmp.path().join("a"))?;
    let peer = Repo::init(tmp.path().join("b"))?;
    let base = record(&r, "work", "seed", &[put("x", "shared")])?;
    let private = r.branch("private", &base.head)?;
    r.branch("draft", &base.head)?;
    let marker = "private-draft-must-not-travel";
    let draft = record(&r, "draft", "sensitive", &[put("x", marker)])?;
    let amended = r.rewrite(
        "private",
        &private,
        "fix",
        Edit::Amend {
            message: "amend".into(),
            draft: Some(draft.head.clone()),
        },
    )?;
    r.rewrite(
        "private",
        &amended,
        "undo",
        Edit::Undo {
            request: "fix".into(),
        },
    )?;
    let public = record(&r, "work", "public", &[put("y", "public")])?;
    let mut bytes = vec![];
    r.send(&public.head, &mut bytes)?;
    peer.receive(&bytes[..], "receive")?;
    assert_eq!(peer.read(&public.head, "y")?.data, b"public");
    assert!(peer.commit(&amended.head).is_err(), "private amend leaked");
    assert!(peer.commit(&draft.head).is_err());
    assert!(peer.successors(&base.head)?.is_empty());
    assert!(!bytes.windows(marker.len()).any(|w| w == marker.as_bytes()));
    assert_eq!(r.read(&amended.head, "x")?.data, marker.as_bytes());
    Ok(())
}

#[test]
fn absence_must_be_proven_and_remain_absent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let r = Repo::init(dir.path().join("a"))?;
    let sparse = Repo::init(dir.path().join("b"))?;
    let head = record(
        &r,
        "work",
        "start",
        &[put("x", "here"), put("other", "unfetched")],
    )?;
    sparse.fetch_paths(&r, &head.head, &["x".into()])?;
    let c = sparse.propose("main", &head.head)?;
    let cmd = |script: &str| vec!["/bin/sh".into(), "-ec".into(), script.into()];
    for bad in ["x", "other", "../x"] {
        assert!(
            sparse
                .verify_inputs(&c, &[], &[bad.into()], &cmd(":"))
                .is_err()
        );
    }
    let absent = ["missing".into()];
    let proof = sparse.verify_inputs(
        &c,
        &["x".into()],
        &absent,
        &cmd("test -s x && test ! -e missing"),
    )?;
    assert_eq!(sparse.verification(&proof)?.absent, absent);
    assert!(
        sparse
            .verify_inputs(&c, &[], &absent, &cmd("touch missing"))
            .is_err()
    );
    assert!(
        sparse
            .verify_inputs(&c, &[], &absent, &cmd("ln -s nothing missing"))
            .is_err()
    );
    Ok(())
}

#[test]
fn verify_and_publish_last_deletion_cli() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("db");
    let r = Repo::init(&db)?;
    let first = record(&r, "work", "seed", &[put("x", "x")])?;
    r.branch("feature", &first.head)?;
    let initial = r.propose("main", &first.head)?;
    let check = vec!["/bin/sh".into(), "-ec".into(), "test -f x".into()];
    assert!(r.verify(&initial, &[], &["/usr/bin/true".into()]).is_err());
    r.adopt(&r.verify(&initial, &["x".into()], &check)?, "base")?;
    let empty = record(&r, "work", "remove", &[Change::Delete("x".into())])?;
    let feature = r.propose("feature", &empty.head)?;
    let absent = ["/bin/sh".into(), "-ec".into(), "test ! -e x".into()];
    let proof = r.verify(&feature, &[], &absent)?;
    assert_eq!(r.adopt(&proof, "feature-empty")?.head, empty.head);
    let candidate = r.propose("main", &empty.head)?;
    drop(r);
    let explicit = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .arg("--db")
        .arg(&db)
        .args([
            "verify",
            &candidate,
            "--absent",
            "x",
            "--",
            "/bin/sh",
            "-ec",
            "test ! -e x",
        ])
        .output()?;
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    let evidence: String = serde_json::from_slice(&explicit.stdout)?;
    assert_eq!(Repo::open(&db)?.verification(&evidence)?.absent, ["x"]);
    let output = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"))
        .arg("--db")
        .arg(&db)
        .args(["verify", &candidate, "--", "/bin/sh", "-ec", "test ! -e x"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let proof: String = serde_json::from_slice(&output.stdout)?;
    let r = Repo::open(&db)?;
    assert_eq!(r.adopt(&proof, "main-empty")?.head, empty.head);
    assert!(r.index(&r.tip("main")?.head)?.is_empty());
    assert_eq!(r.read(&first.head, "x")?.data, b"x");
    Ok(())
}
