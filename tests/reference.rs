use tabula_rasa::{reference::*, Change::*, File};

#[test]
fn selected_only_and_atomic_rename() {
    let base = fixture(4);
    let a = "docs/000000".to_owned();
    let b = "docs/000001".to_owned();
    let x = File::plain(vec![1]);
    let y = File::plain(vec![2]);
    let one = apply(
        &base,
        &[Put(a.clone(), x.clone())],
        Some(&[a.clone()].into()),
    )
    .unwrap();
    assert_eq!(one[&b], base[&b]);
    let two = apply(&one, &[Put(b.clone(), y.clone())], None).unwrap();
    assert_eq!((&two[&a], &two[&b]), (&x, &y));
    let edit = [Rename(a.clone(), "new".into()), Delete(b.clone())];
    assert!(apply(&two, &edit, Some(&[a.clone(), b.clone()].into())).is_err());
    let three = apply(
        &two,
        &edit,
        Some(&[a.clone(), b.clone(), "new".into()].into()),
    )
    .unwrap();
    assert_eq!(three["new"], x);
    assert_eq!(three.len(), 3);
    assert!(!three.contains_key(&a) && !three.contains_key(&b));
    assert_eq!(three["docs/000003"], base["docs/000003"]);
}

#[test]
fn rejection_leaves_parent_unchanged() {
    let base = fixture(2);
    let a = "docs/000000".to_string();
    for bad in [
        "../x",
        "a//x",
        "a/./b",
        "/x",
        ".git/config",
        "A",
        "docs",
        "docs/000000/x",
        "docs/000001",
    ] {
        assert!(
            apply(&base, &[Rename(a.clone(), bad.into())], None).is_err(),
            "{bad}"
        );
    }
    assert!(apply(&base, &[Delete(a.clone()), Delete("absent".into())], None).is_err());
    assert!(apply(&base, &[Delete(a.clone()), Delete(a)], None).is_err());
    assert_eq!(base, fixture(2));
}
