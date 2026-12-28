use crate::{Change, File, Repo, Tip};
use anyhow::Result;

fn save(r: &Repo, key: &str, x: u8) -> Result<Tip> {
    let f = File::plain(vec![x]);
    let plan = r.confirm("work", vec![Change::Put("x".into(), f.clone())])?;
    r.record(&plan, &[], key, key, |_| Ok(f.clone()))
}

#[test]
fn admission_counts_the_whole_history_at_the_limit() -> Result<()> {
    // Scale only the threshold. Use the real publication, export and
    // submission paths, with a previously certified parent in every case.
    for offset in [-1_i64, 0, 1] {
        for mutation in ["valid", "corrupt", "missing"] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("db");
            let mut r = Repo::init(&db)?;
            let first = save(&r, "first", 1)?;
            let old = r.index(&first.head)?["x"].data.clone();
            let c = r.propose("main", &first.head)?;
            let args = ["/usr/bin/true".into()];
            let paths = ["x".into()];
            let expected = r.adopt(&r.verify(&c, &paths, &args)?, "seed")?;
            let next = save(&r, "second", 2)?;
            let count = r.send(&next.head, std::io::sink())?;
            let c = r.propose("main", &next.head)?;
            let proof = r.verify(&c, &paths, &args)?;
            r.closure_limit = (count as i64 + offset) as usize;
            assert!(r.audit_full(&first.head).is_ok());
            let other = rusqlite::Connection::open(&db)?;
            match mutation {
                "missing" => {
                    assert_eq!(other.execute("DELETE FROM objects WHERE id=?", [old])?, 1);
                }
                "corrupt" => {
                    assert_eq!(
                        other.execute(
                            "INSERT OR REPLACE INTO objects VALUES(?,'blob',x'fe')",
                            [old]
                        )?,
                        1
                    );
                }
                _ => {}
            }
            let ok = mutation == "valid" && offset >= 0;
            assert_eq!(r.audit_full(&next.head).is_ok(), ok);
            assert_eq!(r.send(&next.head, std::io::sink()).is_ok(), ok);
            assert_eq!(
                r.submit("main", &next.head, "entry", &[]).is_ok(),
                ok,
                "{mutation} {offset}"
            );
            assert_eq!(r.status("main", "entry")?.is_some(), ok);
            assert_eq!(r.adopt(&proof, "next").is_ok(), ok, "{mutation} {offset}");
            if ok {
                assert_eq!(r.tip("main")?.head, next.head);
                r.audit_full(&next.head)?;
            } else {
                assert_eq!(r.tip("main")?, expected);
            }
        }
    }
    Ok(())
}
