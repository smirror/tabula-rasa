use super::*;

fn entry(id: u64, body: &str) -> Entry {
    Entry {
        file_id: id,
        body: body.into(),
        executable: false,
    }
}

#[test]
fn versions_survive_restart_and_rebuild() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for mode in ["tree", "cp8", "cp32", "lazy", "patch", "append"] {
        let path = dir.path().join(mode);
        let mut s = Lab::create(&path, mode)?;
        let mut model = vec![State::new()];
        let mut links = vec![vec![]];
        for n in 1..=39 {
            let parents = match n {
                1 => vec![],
                36 => vec![33],
                37 => vec![35, 36],
                _ => vec![n - 1],
            };
            let mut expected = model[parents.first().copied().unwrap_or_default() as usize].clone();
            let changes: Delta = match n {
                1 => [
                    ("a".into(), Some(entry(1, "same"))),
                    ("x".into(), Some(entry(2, "same"))),
                ]
                .into(),
                34 => [("a".into(), None), ("b".into(), Some(entry(1, "same")))].into(),
                35 => [("x".into(), None)].into(),
                36 | 37 => [(
                    "c".into(),
                    Some(Entry {
                        executable: true,
                        ..entry(4, "run")
                    }),
                )]
                .into(),
                38 => [("x".into(), Some(entry(5, "same")))].into(),
                _ => [("seq".into(), Some(entry(3, &n.to_string())))].into(),
            };
            for (p, f) in &changes {
                if let Some(f) = f {
                    expected.insert(p.clone(), f.clone());
                } else {
                    expected.remove(p);
                }
            }
            assert_eq!(s.record(&parents, &changes)?, n);
            links.push(parents);
            model.push(expected);
        }
        drop(s);
        let mut s = Lab::open(&path, mode)?;
        assert_eq!(s.snapshot(39)?, model[39]);
        s.rebuild(39)?;
        drop(s);
        let mut s = Lab::open(&path, mode)?;
        for n in 1..=39 {
            assert_eq!(s.snapshot(n)?, model[n as usize], "{mode}:{n}");
            assert_eq!(s.parents(n)?, links[n as usize]);
            let paths = ["a", "missing", "x", "b", "c", "seq"].map(str::to_owned);
            let got = s.select(n, &paths)?;
            for p in paths {
                assert_eq!(got[&p].as_ref(), model[n as usize].get(&p));
            }
        }
        assert!(s.select(40, &["a".into()]).is_err());
        assert!(s.record(&[40], &Delta::new()).is_err());
    }
    Ok(())
}

#[test]
fn causal_order_not_physical_parent_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut s = Lab::create(&dir.path().join("patch"), "patch")?;
    s.record(
        &[],
        &[
            ("x".into(), Some(entry(1, "x"))),
            ("y".into(), Some(entry(2, "y"))),
        ]
        .into(),
    )?;
    s.record(&[1], &[("x".into(), Some(entry(1, "new")))].into())?;
    s.record(&[2], &[("y".into(), Some(entry(2, "new")))].into())?;
    s.record(
        &[3],
        &[("x".into(), None), ("z".into(), Some(entry(1, "new")))].into(),
    )?;
    s.record(&[3], &[("x".into(), None)].into())?;
    let g = &mut s.graph;
    assert_eq!(g.project([1, 2, 3, 4])?, g.project([1, 3, 2, 4])?);
    assert!(g.project([1, 3, 4]).is_err());
    assert!(g.project([1, 2, 3, 5, 4]).is_err());
    let mut bad = Revision {
        seq: 6,
        parents: vec![5],
        ..Default::default()
    };
    bad.needs.insert("x".into(), 6);
    assert!(bad.check(6).is_err());
    g.patches.remove(&2);
    assert!(g.closure(4).is_err());
    Ok(())
}

#[test]
fn failed_checkpoint_rolls_back_the_whole_record() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cp");
    let mut s = Lab::create(&path, "cp8")?;
    let changes: Delta = [("x".into(), Some(entry(1, "x")))].into();
    s.record(&[], &changes)?;
    for n in 1..8 {
        s.record(&[n], &changes)?;
    }
    // Make folding fail after revision 9 has been staged in the write batch.
    let Storage::Rocks(r) = &s.store else {
        unreachable!()
    };
    let root = anchor(r, 1)?.unwrap();
    r.db.put("lab_derived", &["1"], &"missing")?;
    let before = r.db.state_digest()?;
    let edit = [("x".into(), Some(entry(1, "changed")))].into();
    assert!(s.record(&[8], &edit).is_err());
    drop(s);
    let mut s = Lab::open(&path, "cp8")?;
    assert_eq!(s.last, 8);
    let Storage::Rocks(r) = &s.store else {
        unreachable!()
    };
    assert_eq!(r.db.state_digest()?, before);
    r.db.put("lab_derived", &["1"], &root)?;
    assert_eq!(s.record(&[8], &changes)?, 9);
    let Storage::Rocks(r) = &s.store else {
        unreachable!()
    };
    assert!(r.db.delete("lab_revisions", &["7"])?);
    assert!(s.snapshot(8).is_err());
    assert!(s.rebuild(9).is_err());
    Ok(())
}
