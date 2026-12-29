use anyhow::{Result, bail, ensure};
use std::collections::BTreeSet;
use tabula_rasa::model_lab::{Delta, Entry, Lab, State};

pub struct Fixture {
    pub seed: Delta,
    pub history: Vec<Delta>,
    pub left: Delta,
    pub right: Delta,
    pub sparse: [String; 3],
    pub compare: [String; 4],
    merged: Delta,
    touched: Vec<String>,
}

// Keep just the measured replies, not a snapshot per commit.
pub struct Replies<'a> {
    pub reads: Vec<(u64, &'a [String], Delta)>,
    pub merged: Delta,
    pub restored: State,
}

fn path(i: usize) -> String {
    format!("docs/{:03}/{:03}", i / 1000, i % 1000)
}

fn edit(i: usize, step: usize) -> (String, Option<Entry>) {
    let p = path(i);
    let entry = Entry {
        file_id: i as u64 + 1,
        body: format!("{p}:revision-{step:03}\n"),
        executable: false,
    };
    (p, Some(entry))
}

fn apply(state: &mut State, delta: &Delta) {
    for (p, entry) in delta {
        if let Some(f) = entry {
            state.insert(p.clone(), f.clone());
        } else {
            state.remove(p);
        }
    }
}

impl Fixture {
    pub fn new(n: usize, history: usize) -> Self {
        let seed = (0..n).map(|i| edit(i, 0)).collect();
        let mut base = State::new();
        apply(&mut base, &seed);
        let mut touched = BTreeSet::new();
        let history = (1..=history)
            .map(|step| {
                // One hot file and a rotating second file per commit.
                let delta = Delta::from([edit(0, step), edit(1 + (step - 1) % (n - 1), step)]);
                apply(&mut base, &delta);
                touched.extend(delta.keys().cloned());
                delta
            })
            .collect();
        let compare = [path(0), path(1), path(2), "docs/moved".into()];
        let [src, script, removed, dst] = &compare;
        touched.extend(compare.iter().cloned());
        let edited = Entry {
            body: "#!/bin/sh\necho ready\n".into(),
            ..base[script].clone()
        };
        let left = Delta::from([(script.clone(), Some(edited.clone()))]);
        let right = Delta::from([
            (src.clone(), None),
            (dst.clone(), Some(base[src].clone())),
            (removed.clone(), None),
            (
                script.clone(),
                Some(Entry {
                    executable: true,
                    ..base[script].clone()
                }),
            ),
        ]);
        // Exact first-parent after-images, independent of the measured merge.
        let merged = Delta::from([
            (src.clone(), None),
            (dst.clone(), Some(base[src].clone())),
            (removed.clone(), None),
            (
                script.clone(),
                Some(Entry {
                    executable: true,
                    ..edited
                }),
            ),
        ]);
        Self {
            seed,
            history,
            left,
            right,
            merged,
            compare,
            sparse: [path(0), path(n - 1), "docs/absent".into()],
            touched: touched.into_iter().collect(),
        }
    }

    pub fn tip(&self) -> u64 {
        self.history.len() as u64 + 1
    }

    // Run only after every worker has finished timing. Keep the fork base and
    // first parent live just long enough to check the divergent histories.
    pub fn verify(&self, lab: &mut Lab, replies: Replies<'_>) -> Result<usize> {
        let tip = self.tip();
        let mut full = 0;
        let mut check = |rev, parents: &[u64], state: &State| -> Result<()> {
            ensure!(lab.parents(rev)? == parents, "wrong parents at {rev}");
            let expected = |paths: &[String]| -> Delta {
                paths
                    .iter()
                    .map(|p| (p.clone(), state.get(p).cloned()))
                    .collect()
            };
            for (r, paths, actual) in &replies.reads {
                if *r == rev {
                    ensure!(
                        *actual == expected(paths),
                        "incorrect measured read at {rev}"
                    );
                }
            }
            if self.seed.len() * self.history.len() <= 32_768
                || rev == 1
                || rev >= tip
                || rev.is_multiple_of(32)
            {
                ensure!(lab.snapshot(rev)? == *state, "wrong snapshot at {rev}");
                full += 1;
            } else {
                ensure!(
                    lab.select(rev, &self.touched)? == expected(&self.touched),
                    "wrong touched paths at {rev}"
                );
            }
            Ok(())
        };
        let mut base = State::new();
        apply(&mut base, &self.seed);
        check(1, &[], &base)?;
        for (i, delta) in self.history.iter().enumerate() {
            let parent = i as u64 + 1;
            apply(&mut base, delta);
            check(parent + 1, &[parent], &base)?;
        }
        let mut left = base.clone();
        apply(&mut left, &self.left);
        check(tip + 1, &[tip], &left)?;
        apply(&mut base, &self.right);
        check(tip + 2, &[tip], &base)?;
        ensure!(replies.merged == self.merged, "wrong merge changes");
        apply(&mut left, &self.merged);
        check(tip + 3, &[tip + 1, tip + 2], &left)?;
        ensure!(replies.restored == left, "wrong full restore");
        Ok(full)
    }
}

fn resolve<'a, T: Eq>(base: &T, left: &'a T, right: &'a T) -> Result<&'a T> {
    if left == base {
        Ok(right)
    } else if right == base || left == right {
        Ok(left)
    } else {
        bail!("conflicting changes")
    }
}

// Only the four known affected paths are needed. A move on one side is a
// paired removal/insertion. Concurrent edits to one identity merge by field.
pub fn merge(paths: &[String], base: &Delta, left: &Delta, right: &Delta) -> Result<Delta> {
    let mut out = Delta::new();
    for p in paths {
        let (Some(b), Some(l), Some(r)) = (base.get(p), left.get(p), right.get(p)) else {
            bail!("missing comparison input for {p}");
        };
        let value = match (b, l, r) {
            (Some(b), Some(l), Some(r)) if b.file_id == l.file_id && l.file_id == r.file_id => {
                Some(Entry {
                    file_id: b.file_id,
                    body: resolve(&b.body, &l.body, &r.body)?.clone(),
                    executable: *resolve(&b.executable, &l.executable, &r.executable)?,
                })
            }
            _ => resolve(b, l, r)?.clone(),
        };
        if &value != l {
            out.insert(p.clone(), value);
        }
    }
    Ok(out)
}
