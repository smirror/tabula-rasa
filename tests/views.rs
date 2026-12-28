use anyhow::Result;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    sync::{Arc, Barrier},
};
use tabula_rasa::{Change, File, Repo, Tip, work};

fn setup(root: &Path) -> Result<(Repo, Tip)> {
    let r = Repo::init(root.join("db"))?;
    let files = ["x", "y", "dep", "unrelated"]
        .map(|p| Change::Put(p.into(), File::plain(p.as_bytes().to_vec())));
    let p = r.confirm("work", files.to_vec())?;
    let base = r.record(&p, &[], "init", "seed", |p| {
        Ok(File::plain(p.as_bytes().to_vec()))
    })?;
    for name in ["a", "b", "feature"] {
        r.branch(name, &base.head)?;
    }
    Ok((r, base))
}
fn change(repo: &Repo, task: &str, p: &str, data: &str, id: &str) -> Result<Tip> {
    let file = File::plain(data.as_bytes().to_vec());
    let plan = repo.confirm(task, vec![Change::Put(p.into(), file.clone())])?;
    repo.record(&plan, &[], id, "edit", |_| Ok(file.clone()))
}
fn shell(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-ec".into(), script.into()]
}

#[test]
fn a03_parallel_records_and_a11_fixed_inputs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, base) = setup(tmp.path())?;
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = vec![];
    for (task, p) in [("a", "x"), ("b", "y")] {
        let root = tmp.path().join(task);
        repo.view(task)?.expand(&repo, &root, &[p.into()])?;
        let db = tmp.path().join("db");
        let sync = barrier.clone();
        handles.push(std::thread::spawn(move || -> Result<()> {
            let r = Repo::open(db)?;
            for i in 1..=4 {
                fs::write(root.join(p), format!("{p}{i}"))?;
                let plan = r.confirm(task, vec![Change::Put(p.into(), work::read(&root, p)?)])?;
                let t = r.record(&plan, &[], &format!("{task}{i}"), "", |path| {
                    if i == 1 {
                        sync.wait();
                    }
                    work::read(&root, path)
                })?;
                assert_eq!(t.generation, i);
            }
            Ok(())
        }));
    }
    for h in handles {
        h.join().unwrap()?;
    }
    let a = repo.tip("a")?;
    let b = repo.tip("b")?;
    assert_eq!(repo.tip("feature")?.head, base.head);
    assert_eq!(repo.read(&a.head, "y")?.data, b"y");
    assert_eq!(repo.read(&b.head, "x")?.data, b"x");
    let first = repo.propose("feature", &a.head)?;
    let check_inputs = shell(
        r#"test "$(cat x y dep)" = x4ydep; test ! -e unrelated; echo ok > "$TABULA_OUT/result""#,
    );
    let proof = repo.verify(
        &first,
        &["x".into(), "y".into(), "dep".into()],
        &check_inputs,
    )?;
    let check = repo.verification(&proof)?;
    assert_eq!(check.snapshot, repo.commit(&a.head)?.snapshot);
    assert_eq!(check.inputs.len(), 3);
    repo.adopt(&proof, "first")?;
    assert_eq!(repo.tip("b")?, b);
    let second = repo.propose("feature", &b.head)?;
    let merged = repo.candidate(&second)?.head;
    assert_eq!(repo.commit(&merged)?.parents, vec![a.head, b.head]);
    let both = repo.verify(
        &second,
        &["x".into(), "y".into()],
        &shell("test \"$(cat x y)\" = x4y4"),
    )?;
    repo.adopt(&both, "both")?;
    assert_eq!(repo.tip("feature")?.head, merged);
    Ok(())
}

#[test]
fn a04_a05_private_copies_editor_saves_and_links() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, base) = setup(tmp.path())?;
    let root = tmp.path();
    let a = root.join("a");
    let b = root.join("b");
    for (task, dir) in [("a", &a), ("b", &b)] {
        repo.view(task)?.expand(&repo, dir, &["x".into()])?;
        assert_eq!(fs::read_dir(dir)?.count(), 1);
    }
    fs::write(a.join("x"), b"in-place")?;
    fs::write(b.join("tmp"), b"atomic")?;
    fs::rename(b.join("tmp"), b.join("x"))?;
    fs::set_permissions(a.join("x"), fs::Permissions::from_mode(0o700))?;
    assert!(work::read(&a, "x")?.executable);
    assert!(!work::read(&b, "x")?.executable);
    assert_eq!(fs::read(b.join("x"))?, b"atomic");
    assert_eq!(fs::read(a.join("x"))?, b"in-place");
    assert_eq!(repo.read(&base.head, "x")?, File::plain(b"x".to_vec()));
    symlink(&a, b.join("escape"))?;
    symlink(a.join("x"), b.join("link"))?;
    for p in ["link", "escape/x", "../a/x"] {
        assert!(work::read(&b, p).is_err());
        assert!(work::restore(&b, p, &File::plain(vec![])).is_err());
    }
    assert_eq!(fs::read(a.join("x"))?, b"in-place");
    let partial = root.join("partial");
    assert!(
        repo.view("a")?
            .expand(&repo, &partial, &["x".into(), "absent".into()])
            .is_err()
    );
    assert!(!partial.exists());
    Ok(())
}

#[test]
fn a06_conflicting_followup_and_stale_main_proof() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (r, base) = setup(tmp.path())?;
    let fixed = r.view("b")?;
    let a = change(&r, "a", "x", "a", "a1")?;
    let b = change(&r, "b", "x", "b", "b1")?;
    let paths = ["x".into()];
    let pass = shell("test -s x");
    let c = r.propose("feature", &a.head)?;
    assert!(r.verify(&c, &paths, &shell("exit 1")).is_err());
    assert!(r.verify(&c, &paths, &shell("echo mutate > x")).is_err());
    r.adopt(&r.verify(&c, &paths, &pass)?, "feature-a")?;
    assert_eq!(fixed.read(&r, "x")?.data, b"x");
    assert_eq!(r.tip("b")?, b);
    assert!(r.propose("b", &a.head).is_err());
    assert!(r.propose("feature", &b.head).is_err());
    let c = r.propose("main", &a.head)?;
    let old = r.verify(&c, &paths, &pass)?;
    let advance = r.propose("main", &base.head)?;
    r.adopt(&r.verify(&advance, &paths, &pass)?, "main-base")?;
    assert!(r.adopt(&old, "stale").is_err());
    assert_eq!(r.tip("main")?.head, base.head);
    let fresh = r.propose("main", &a.head)?;
    let proof = r.verify(&fresh, &paths, &pass)?;
    let final_tip = r.adopt(&proof, "main-a")?;
    assert_eq!(r.adopt(&proof, "main-a")?, final_tip);
    assert_eq!(final_tip.head, a.head);
    Ok(())
}
