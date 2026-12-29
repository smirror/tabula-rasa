//! In-memory decode + query + drop. The wide record is synthetic, not a production tree.
use crate::wire::{Changeset, ChangesetLazyView, ChangesetView, Detail, Edit};
use anyhow::{Result, ensure};
use buffa::{LazyMessageView, Message, MessageView};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    hint::black_box,
    time::Instant,
};

#[derive(Clone, Copy, Debug)]
enum Query {
    Parents,
    Selective,
    All,
}

impl Query {
    fn selects(self, path: &str, kind: u32) -> bool {
        matches!(self, Self::All) || (path.starts_with("src/pkg07/") && kind == 1)
    }
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Owned,
    View,
    LazyView,
}

fn scan(mode: Mode, query: Query, records: &[Vec<u8>]) -> Result<u64> {
    let mut sum = DefaultHasher::new();
    for bytes in records {
        match mode {
            Mode::Owned => {
                let c = Changeset::decode_from_slice(bytes)?;
                if matches!(query, Query::Parents) {
                    c.parents.hash(&mut sum);
                    continue;
                }
                for e in &c.edits {
                    if query.selects(&e.path, e.kind) {
                        let d = &e.detail;
                        (&e.path, e.kind, &d.before, &d.after, d.executable).hash(&mut sum);
                    }
                }
            }
            Mode::View => {
                let c = ChangesetView::decode_view(bytes)?;
                if matches!(query, Query::Parents) {
                    c.parents.hash(&mut sum);
                    continue;
                }
                for e in &c.edits {
                    if query.selects(e.path, e.kind) {
                        let d = &e.detail;
                        (e.path, e.kind, d.before, d.after, d.executable).hash(&mut sum);
                    }
                }
            }
            Mode::LazyView => {
                let c = ChangesetLazyView::decode_lazy(bytes)?;
                if matches!(query, Query::Parents) {
                    c.parents.hash(&mut sum);
                    continue;
                }
                for e in &c.edits {
                    let e = e?;
                    if query.selects(e.path, e.kind) {
                        let d = e.detail.get_or_default()?;
                        (e.path, e.kind, d.before, d.after, d.executable).hash(&mut sum);
                    }
                }
            }
        }
    }
    Ok(sum.finish())
}

fn id(n: usize) -> String {
    format!("{:x}", Sha256::digest((n as u64).to_le_bytes()))
}

pub fn run() -> Result<()> {
    const SAMPLES: usize = 9;
    for (shape, count, k, reps) in [("history", 4096, 2, 4), ("snapshot_like", 1, 40_000, 1)] {
        // Derive the three expected projections before encoding, without any decoder.
        let [mut parents, mut selective, mut all]: [DefaultHasher; 3] = Default::default();
        let mut hits = 0;
        let mut records = Vec::with_capacity(count);
        let mut parent = id(count * k * 2);
        for step in 0..count {
            let mut c = Changeset {
                parents: vec![parent],
                ..Default::default()
            };
            c.parents.hash(&mut parents);
            for i in step * k..(step + 1) * k {
                let package = i % 64;
                let path = format!("src/pkg{package:02}/file{i:05}.rs");
                let kind = 1 + (i / 64 % 3) as u32;
                let (before, after, executable) = (id(2 * i), id(2 * i + 1), i % 11 == 0);
                let row = (&path, kind, &before, &after, executable);
                row.hash(&mut all);
                if package == 7 && kind == 1 {
                    row.hash(&mut selective);
                    hits += 1;
                }
                let detail = Detail {
                    before,
                    after,
                    executable,
                    ..Default::default()
                };
                c.edits.push(Edit {
                    path,
                    kind,
                    detail: detail.into(),
                    ..Default::default()
                });
            }
            let bytes = c.encode_to_vec();
            parent = format!("{:x}", Sha256::digest(&bytes));
            records.push(bytes);
        }
        let bytes: usize = records.iter().map(Vec::len).sum();
        for (query, expected, details) in [
            (Query::Parents, parents.finish(), 0),
            (Query::Selective, selective.finish(), hits),
            (Query::All, all.finish(), count * k),
        ] {
            let modes = [Mode::Owned, Mode::View, Mode::LazyView];
            let mut times = [const { Vec::new() }; 3];
            for mode in modes {
                ensure!(
                    scan(mode, query, &records)? == expected,
                    "{shape} {mode:?} {query:?}"
                );
            }
            for round in 0..SAMPLES {
                for offset in 0..3 {
                    let m = (round + offset) % 3;
                    let start = Instant::now();
                    for _ in 0..reps {
                        let actual = scan(modes[m], query, black_box(&records))?;
                        ensure!(black_box(actual) == expected);
                    }
                    times[m].push(start.elapsed().as_nanos() / reps);
                }
            }
            for (mode, mut ns) in modes.into_iter().zip(times) {
                ns.sort_unstable();
                println!(
                    "{}",
                    json!({"shape":shape, "records":count, "k":k, "bytes":bytes,
                    "mode":format!("{mode:?}"), "query":format!("{query:?}"), "details":details,
                    "samples":SAMPLES, "scans_per_sample":reps, "median_ns_per_scan":ns[SAMPLES/2],
                    "min_ns_per_scan":ns[0], "max_ns_per_scan":ns[SAMPLES-1], "verified":true})
                );
            }
        }
    }
    Ok(())
}

#[test]
fn malformed_detail_is_deferred_until_access() {
    // Valid Edit and Detail framing, but Detail.before contains invalid UTF-8.
    let bytes = [0x12, 5, 0x1a, 3, 0x0a, 1, 0xff];
    assert!(Changeset::decode_from_slice(&bytes).is_err());
    assert!(ChangesetView::decode_view(&bytes).is_err());
    let c = ChangesetLazyView::decode_lazy(&bytes).unwrap();
    let edit = c.edits.get(0).unwrap().unwrap();
    assert!(edit.detail.get().is_err());
}
