//! One synchronous prepare RPC per connection. Charge only the innermost
//! scope, including on early return. No clock or map lookup per object.
use super::Counts;
use serde_json::Value;
use std::{cell::RefCell, time::Instant};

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
    pub(crate) fn start(&self, since: Instant) {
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

    pub(crate) fn finish(&self, end: Instant) -> Option<Value> {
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

#[test]
fn nested_scopes_charge_only_the_innermost_phase() {
    let detail = Detail::default();
    detail.start(Instant::now());
    let tickets = detail.phase("tickets");
    {
        let _auth = detail.phase("authorization");
        detail.read(crate::store::COMMIT);
    }
    detail.count(|c| c.rows += 1);
    drop(tickets);
    detail.read(crate::store::NODE);
    let phases = detail.finish(Instant::now()).unwrap();
    assert_eq!(phases["authorization"]["commit_reads"], 1);
    assert!(phases["tickets"].get("commit_reads").is_none());
    assert_eq!(phases["tickets"]["rows"], 1);
    assert_eq!(phases["other"]["node_reads"], 1);
    assert!(detail.phase("tickets").is_none());
}
