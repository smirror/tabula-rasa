//! Positive retention evidence only. Absence from this view is NOT permission to delete.
use super::index;
use crate::{Id, Repo, Tip, store::valid_id};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Root {
    Task {
        name: String,
        tip: Tip,
    },
    Replay {
        actor: String,
        request: String,
        result: Tip,
    },
    Submission {
        target: String,
        request: String,
        source: Id,
        pending: bool,
        adopted: Option<Tip>,
    },
    RemotePin {
        task: String,
        tip: Tip,
    },
    Resolution {
        managed: bool,
        decision: Id,
    },
}

#[derive(Debug, Serialize)]
pub struct Transfer {
    pub sender: String,
    pub request: String,
    pub complete: bool,
    pub series: Option<(Id, Id)>,
    /// A failed series may have bound a request before checking its endpoints.
    /// Never infer that an invalid or incomplete transfer can be discarded.
    pub invalid_endpoints: bool,
}

/// An observation of positive reasons, not a complete list of live objects.
#[derive(Debug, Serialize)]
pub struct Evidence {
    pub roots: Vec<Root>,
    pub transfers: Vec<Transfer>,
    pub staged_edits: Vec<Id>,
}

fn check_tip(tip: &Tip) -> Result<()> {
    ensure!(
        valid_id(&tip.head) && tip.generation >= 0,
        "invalid retained tip"
    );
    Ok(())
}

fn parts<const N: usize>(key: Vec<String>) -> Result<[String; N]> {
    key.try_into()
        .map_err(|_| anyhow::anyhow!("invalid retention evidence key"))
}

impl Repo {
    /// Read persisted roots under the same writer gate as the authoritative receipts.
    pub fn retention_evidence(&self) -> Result<Evidence> {
        ensure!(
            self.hub_guard.get().is_none(),
            "local repository handle required"
        );
        let _gate = self.db.unchecked_transaction()?;
        self.retention_evidence_locked()
    }

    pub(super) fn retention_evidence_locked(&self) -> Result<Evidence> {
        let mut roots = Vec::new();
        for (key, tip) in self.db.scan::<Tip>("refs", &[])? {
            let [name] = parts(key)?;
            check_tip(&tip)?;
            roots.push(Root::Task { name, tip });
        }
        for (key, (_, result)) in self.db.scan::<(String, String)>("operations", &[])? {
            let [actor, request] = parts(key)?;
            let result = serde_json::from_str(&result)?;
            check_tip(&result)?;
            roots.push(Root::Replay {
                actor,
                request,
                result,
            });
        }
        let pending = index::pending(self)?;
        let mut stored = BTreeMap::new();
        for (key, order) in self.db.scan::<i64>("pending_submissions", &[])? {
            stored.insert(parts::<2>(key)?, order);
        }
        ensure!(pending == stored, "inconsistent pending index");
        for (key, _) in self
            .db
            .scan::<(String, Option<String>, i64)>("submissions", &[])?
        {
            let [target, request] = parts(key)?;
            let s = self.status(&target, &request)?.context("missing receipt")?;
            roots.push(Root::Submission {
                target,
                request,
                pending: s.is_pending(),
                source: s.submission.source,
                adopted: s.adopted,
            });
        }
        for (key, (_, _, head, generation)) in self
            .db
            .scan::<(String, String, Id, i64)>("remote_pins", &[])?
        {
            let [task] = parts(key)?;
            let tip = Tip { head, generation };
            check_tip(&tip)?;
            roots.push(Root::RemotePin { task, tip });
        }
        for (table, managed) in [("resolutions", false), ("hub_decisions", true)] {
            for (key, decision) in self.db.scan::<Id>(table, &[])? {
                let [_] = parts(key)?;
                ensure!(valid_id(&decision), "invalid resolution id");
                roots.push(Root::Resolution { managed, decision });
            }
        }
        let mut transfers = Vec::new();
        for (key, (_, complete)) in self.db.scan::<(String, bool)>("deliveries", &[])? {
            let [sender, request] = parts(key)?;
            transfers.push(Transfer {
                sender,
                request,
                complete,
                series: None,
                invalid_endpoints: false,
            });
        }
        for (key, (base, head, complete)) in
            self.db.scan::<(Id, Id, bool)>("series_requests", &[])?
        {
            let [sender, request] = parts(key)?;
            let invalid_endpoints = !valid_id(&base) || !valid_id(&head) || base == head;
            transfers.push(Transfer {
                sender,
                request,
                complete,
                invalid_endpoints,
                series: Some((base, head)),
            });
        }
        let mut staged_edits = Vec::new();
        for (key, bytes) in self.db.scan::<Vec<u8>>("incoming_edits", &[])? {
            let [id] = parts(key)?;
            ensure!(
                crate::store::digest("rewrite", &bytes) == id,
                "invalid staged rewrite"
            );
            staged_edits.push(id);
        }
        Ok(Evidence {
            roots,
            transfers,
            staged_edits,
        })
    }
}
