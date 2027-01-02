//! Positive evidence from one explicitly supplied workspace. This does not
//! assert that all workspaces belonging to an actor have been discovered.
use super::{Repo, Workspace, load, lock};
use crate::{Tip, check_path, store::valid_id};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, Serialize)]
pub struct WorkspaceEvidence {
    pub workspace: Workspace,
    pub pending: Option<Tip>,
    pub receipts: BTreeMap<String, [Tip; 2]>,
}

fn validate(tip: &Tip) -> Result<()> {
    ensure!(
        valid_id(&tip.head) && tip.generation >= 0,
        "invalid workspace version"
    );
    Ok(())
}

impl Repo {
    /// Read local recovery metadata only; never scan or copy working files.
    pub fn workspace_evidence(&self, root: &Path) -> Result<WorkspaceEvidence> {
        let _lock = lock(root)?;
        let local = load(self, root)?;
        let workspace = local.workspace;
        validate(&workspace.base)?;
        let mut receipts = BTreeMap::new();
        for (name, receipt) in local.receipts {
            check_path(&name)?;
            let before = receipt.plan.workspace;
            let mut expected = workspace.clone();
            expected.base = before.base.clone();
            ensure!(before == expected, "workspace receipt binding mismatch");
            expected.base = receipt.plan.target;
            ensure!(
                receipt.result == expected,
                "workspace receipt result mismatch"
            );
            validate(&before.base)?;
            validate(&expected.base)?;
            receipts.insert(name, [before.base, expected.base]);
        }
        let pending = if let Some(pending) = local.pending {
            check_path(&pending.request)?;
            ensure!(
                pending.plan.workspace == workspace
                    && !receipts.contains_key(&pending.request)
                    && pending.done <= pending.plan.changes.len(),
                "invalid pending workspace update"
            );
            validate(&pending.plan.target)?;
            Some(pending.plan.target)
        } else {
            None
        };
        Ok(WorkspaceEvidence {
            workspace,
            pending,
            receipts,
        })
    }
}
