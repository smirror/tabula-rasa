//! Exact reachability for small, ordinary commit DAGs. Rows are published in
//! postorder, so each includes its own bit and the complete rows of its parents.
//! At the commit cache limit (4096) the triangular bitsets cost about 1 MiB.
use super::{Ancestry, BaseIssue, HISTORY_CAPACITY, MergeBase, Moves, parallel_amend};
use crate::{Commit, Id, Origin, Repo, Rewrite};
use anyhow::{Context, Result};
use std::{collections::HashMap, sync::Arc};

#[derive(Default)]
pub(super) struct Index {
    positions: HashMap<Id, usize>,
    rows: Vec<Row>,
    // Include missing provenance: it is an error only on an exclusive side.
    moves: Vec<usize>,
}

struct Row {
    id: Id,
    bits: Vec<u64>,
}

impl Row {
    fn has(&self, pos: usize) -> bool {
        self.bits
            .get(pos / 64)
            .is_some_and(|word| word & (1 << (pos % 64)) != 0)
    }
}

impl Index {
    fn row(&self, id: &str) -> Option<&Row> {
        self.positions.get(id).map(|&pos| &self.rows[pos])
    }

    fn insert(&mut self, id: Id, commit: &Commit) {
        let pos = self.rows.len();
        let mut bits = vec![0; pos / 64 + 1];
        bits[pos / 64] = 1 << (pos % 64);
        for parent in &commit.parents {
            let row = &self.rows[self.positions[parent]];
            for (word, inherited) in bits.iter_mut().zip(&row.bits) {
                *word |= inherited;
            }
        }
        if commit.parents.len() == 1 && !commit.renames.as_ref().is_some_and(Vec::is_empty) {
            self.moves.push(pos);
        }
        self.positions.insert(id.clone(), pos);
        self.rows.push(Row { id, bits });
    }

    // All index rows are backed by entries and are cleared with them.
    // Only a current *local* closure certificate covers a commit's ancestors.
    // An uncertified intermediate must hash correctly and does not excuse a
    // single parent check. Reverse postorder visits descendants first.
    pub(super) fn covered(&self, repo: &Repo, epoch: i64, entries: usize) -> Result<bool> {
        use crate::store::COMMIT;
        if self.rows.len() != entries {
            return Ok(false);
        }
        let mut covered = vec![0u64; entries.div_ceil(64)];
        let mut misses = 0;
        for (pos, row) in self.rows.iter().enumerate().rev() {
            if covered[pos / 64] & (1 << (pos % 64)) != 0 {
                continue;
            }
            if repo.certified(epoch, &row.id, COMMIT, "")? {
                for (word, inherited) in covered.iter_mut().zip(&row.bits) {
                    *word |= inherited;
                }
            } else {
                misses += 1;
                if misses > 64 {
                    return Ok(false);
                }
                repo.get(COMMIT, &row.id)?;
            }
        }
        Ok(true)
    }

    fn base(&self, a: &Row, b: &Row) -> Result<&Row, BaseIssue> {
        // The last common bit is maximal, not necessarily unique. It is the
        // sole maximal element iff it reaches *every* other common bit.
        let mut common = a.bits.iter().zip(&b.bits).map(|(x, y)| x & y).enumerate();
        let (i, word) = common
            .rfind(|&(_, word)| word != 0)
            .ok_or(BaseIssue::Disjoint)?;
        let candidate = &self.rows[i * 64 + 63 - word.leading_zeros() as usize];
        if word & !candidate.bits[i] != 0 || common.any(|(j, bits)| bits & !candidate.bits[j] != 0)
        {
            return Err(BaseIssue::Multiple);
        }
        Ok(candidate)
    }
}

impl Repo {
    pub(super) fn physical_contains(&self, head: &str, other: &str, full: bool) -> Result<bool> {
        if !full {
            #[cfg(feature = "hub-trials")]
            let _phase = self.prepare.phase("physical");
            if let Some(found) = self
                .index_ordinary(head, other)
                .map_err(|e| self.comparison_failure(e, Some(head)))?
            {
                return Ok(found);
            }
        }
        Ok(self.ancestors(head, None)?.contains_key(other))
    }

    fn index_ordinary(&self, head: &str, other: &str) -> Result<Option<bool>> {
        // Match the full walk's last-parent-first error order. Never stop at
        // `other`: even a fast-forward must read every uncached ancestor.
        let mut stack: Vec<(Id, Option<Arc<Commit>>)> = vec![(head.into(), None)];
        while let Some((id, finish)) = stack.pop() {
            if let Some(commit) = finish {
                self.ancestry.borrow_mut().ordinary.insert(id, &commit);
                continue;
            }
            {
                let cache = self.ancestry.borrow();
                if cache.ordinary.positions.contains_key(&id) {
                    #[cfg(feature = "hub-trials")]
                    self.prepare.count(|c| c.ancestry_hits += 1);
                    continue;
                }
                // Eviction would invalidate in-flight parent positions. Let
                // the original walk handle overflow and unusual fan-out.
                if cache.entries.len() >= HISTORY_CAPACITY || stack.len() >= HISTORY_CAPACITY * 2 {
                    return Ok(None);
                }
            }
            let commit = self.history_commit(&id)?;
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.visited += 1);
            if commit.origin != Origin::Ordinary || commit.parents.len() > 2 {
                return Ok(None);
            }
            stack.push((id, Some(commit.clone())));
            stack.extend(commit.parents.iter().map(|parent| (parent.clone(), None)));
        }
        let cache = self.ancestry.borrow();
        let index = &cache.ordinary;
        Ok(Some(index.positions.get(other).is_some_and(|&pos| {
            index.rows[index.positions[head]].has(pos)
        })))
    }
}

impl Ancestry {
    pub(super) fn ordinary_base(
        &self,
        left: &str,
        right: &str,
        events: &[(Id, Rewrite)],
    ) -> Result<Option<Result<MergeBase, BaseIssue>>> {
        let index = &self.ordinary;
        let (Some(a), Some(b)) = (index.row(left), index.row(right)) else {
            return Ok(None);
        };
        // Producers::get returns None for every ordinary commit. Only these
        // transitive rows can stand in for the two logical walks.
        let base = match index.base(a, b) {
            Ok(row) => &row.id,
            Err(issue) => return Ok(Some(Err(issue))),
        };
        let mut left_moves = Moves::new();
        let mut right_moves = Moves::new();
        for &pos in &index.moves {
            let moves = match (a.has(pos), b.has(pos)) {
                (true, false) => &mut left_moves,
                (false, true) => &mut right_moves,
                _ => continue,
            };
            let commit = &self.entries[&index.rows[pos].id];
            let edges = commit
                .renames
                .as_ref()
                .context("missing rename provenance")?;
            moves.extend(edges.iter().cloned());
        }
        Ok(Some(Ok(MergeBase {
            base: base.clone(),
            left_moves,
            right_moves,
            parallel_amend: parallel_amend(events, base, |id| {
                index
                    .positions
                    .get(id)
                    .map_or([false; 2], |&pos| [a.has(pos), b.has(pos)])
            }),
        })))
    }
}
