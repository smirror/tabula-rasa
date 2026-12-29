//! One synchronous prepare RPC per connection. Charge only the innermost
//! scope, including on early return. No clock or map lookup per object.
use serde::Serialize;
use serde_json::Value;
use std::{cell::RefCell, time::Instant};

#[derive(Default, Serialize)]
pub(crate) struct Counts {
    calls: u64,
    ns: u64,
    commit_reads: u64,
    node_reads: u64,
    blob_reads: u64,
    rewrite_reads: u64,
    decision_reads: u64,
    candidate_reads: u64,
    other_reads: u64,
    pub rows: usize,
    pub authorized: usize,
    pub dependencies: usize,
    pub waiting: usize,
    pub deferred: usize,
    pub included: usize,
    pub fast_forward: usize,
    pub already_included: usize,
    pub no_base: usize,
    pub ancestry_hits: usize,
    pub capacity_clears: usize,
    pub epoch_clears: usize,
    pub visited: usize,
    pub graph_walks: usize,
    pub graph_visited: usize,
    pub intent_hits: usize,
    pub intent_misses: usize,
    pub metadata_hits: usize,
    pub index_hits: usize,
    pub index_misses: usize,
    pub group_hits: usize,
    pub group_misses: usize,
    pub missing_object: usize,
    pub reuse_denied: usize,
    pub reused: usize,
    pub pending: usize,
}

struct Run {
    phases: Vec<(&'static str, Counts)>,
    active: usize,
    since: Instant,
}

impl Run {
    fn switch(&mut self, next: usize, now: Instant) {
        self.phases[self.active].1.ns += (now - self.since).as_nanos() as u64;
        self.since = now;
        self.active = next;
    }
}

#[derive(Default)]
pub(crate) struct Detail(RefCell<Option<Run>>);

pub(crate) struct Scope<'a> {
    detail: &'a Detail,
    previous: usize,
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        if let Some(run) = self.detail.0.borrow_mut().as_mut() {
            run.switch(self.previous, Instant::now());
        }
    }
}

impl Detail {
    pub(super) fn start(&self, since: Instant) {
        let other = Counts {
            calls: 1,
            ..Counts::default()
        };
        self.0.replace(Some(Run {
            phases: vec![("other", other)],
            active: 0,
            since,
        }));
    }

    pub(crate) fn phase(&self, name: &'static str) -> Option<Scope<'_>> {
        let mut state = self.0.borrow_mut();
        let run = state.as_mut()?;
        let previous = run.active;
        let next = run
            .phases
            .iter()
            .position(|p| p.0 == name)
            .unwrap_or_else(|| {
                run.phases.push((name, Counts::default()));
                run.phases.len() - 1
            });
        run.switch(next, Instant::now());
        run.phases[next].1.calls += 1;
        Some(Scope {
            detail: self,
            previous,
        })
    }

    #[inline]
    pub(crate) fn count(&self, update: impl FnOnce(&mut Counts)) {
        if let Some(run) = self.0.borrow_mut().as_mut() {
            update(&mut run.phases[run.active].1);
        }
    }

    #[inline]
    pub(crate) fn read(&self, kind: &str) {
        self.count(|c| match kind {
            crate::store::COMMIT => c.commit_reads += 1,
            crate::store::NODE => c.node_reads += 1,
            crate::store::BLOB => c.blob_reads += 1,
            crate::history::REWRITE => c.rewrite_reads += 1,
            "decision" | "hub-decision-v1" => c.decision_reads += 1,
            "candidate" => c.candidate_reads += 1,
            _ => c.other_reads += 1,
        });
    }

    pub(super) fn finish(&self, end: Instant) -> Option<Value> {
        let mut run = self.0.take()?;
        run.switch(0, end);
        let mut out = serde_json::Map::new();
        for (name, counts) in run.phases {
            let mut fields = serde_json::json!(counts);
            if let Value::Object(map) = &mut fields {
                map.retain(|k, v| k == "ns" || v.as_u64() != Some(0));
            }
            out.insert(name.into(), fields);
        }
        Some(Value::Object(out))
    }
}
