//! Local policy for main. Current membership and permanent leaf ownership
//! are distinct: removing a leaf revokes access, not its reservation.
#[cfg(test)]
use crate::Rule;
use crate::authority::Binding;
pub use crate::authority::{Member, Policy};
use crate::{Repo, check_path};
use anyhow::{Context, Result, ensure};
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

pub fn short(s: &str) -> Result<()> {
    ensure!(s.len() <= 64 && !s.contains('/'), "invalid short name");
    check_path(s)
}

impl Policy {
    pub(crate) fn validate(&self) -> Result<()> {
        let mut leaves = BTreeSet::new();
        for (name, member) in &self.members {
            short(name)?;
            let mut author = false;
            let mut operator = false;
            for grant in &member.grants {
                match grant.as_str() {
                    "read" => (),
                    "submit" | "answer" => author = true,
                    "verify" | "adopt" => operator = true,
                    _ => anyhow::bail!("unknown hub grant"),
                }
            }
            ensure!(!(author && operator), "author cannot be an operator");
            for leaf in &member.leaves {
                ensure!(
                    leaf.len() == 64
                        && leaf
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "invalid peer fingerprint"
                );
                ensure!(leaves.insert(leaf), "duplicate peer fingerprint");
            }
        }
        Ok(())
    }
}

impl Repo {
    /// Local administration only. Even identical policies start new revisions.
    pub fn set_policy(&self, policy: &Policy) -> Result<i64> {
        self.require_source()?;
        ensure!(self.session().is_none(), "local administration only");
        policy.validate()?;
        let data = serde_json::to_string(policy)?;
        let tx = self.write()?;
        // Legacy hubs must still be able to rotate and revoke credentials.
        // An empty schema is not evidence of an existing managed repository.
        let current = tx
            .get::<(i64, String)>("hub_policy", &["main"])?
            .map_or(0, |row| row.0);
        ensure!(
            self.tracks_delivery()? || current > 0,
            "cannot promote a store without a delivery ledger"
        );
        for (principal, member) in &policy.members {
            for leaf in &member.leaves {
                if let Some(owner) = tx.get::<String>("hub_leaves", &[leaf])? {
                    ensure!(owner == *principal, "peer fingerprint already reserved");
                } else {
                    tx.insert("hub_leaves", &[leaf], principal)?;
                }
            }
        }
        let revision = current
            .checked_add(1)
            .context("hub policy revision exhausted")?;
        tx.put("hub_policy", &["main"], &(revision, data))?;
        tx.commit()?;
        Ok(revision)
    }
}

/// Public fields are snapshots for callers, not authorization inputs.
pub struct Session {
    pub principal: String,
    pub revision: i64,
    pub policy: Policy,
    binding: Arc<Binding>,
}

impl Session {
    pub fn open(repo: &Repo, leaf: &str) -> Result<Self> {
        repo.require_source()?;
        ensure!(repo.session().is_none(), "hub connection already bound");
        let tx = repo.db.unchecked_transaction()?;
        let principal: String = tx.required("hub_leaves", &[leaf])?;
        let (revision, data): (i64, String) = tx.required("hub_policy", &["main"])?;
        tx.commit()?;
        let policy: Policy = serde_json::from_str(&data)?;
        policy.validate()?;
        ensure!(
            policy
                .members
                .get(&principal)
                .is_some_and(|m| m.leaves.iter().any(|l| l == leaf)),
            "inactive peer fingerprint"
        );
        // Allocation identity distinguishes even two handles for the same
        // principal and revision. Dropping the facade never unbinds the Db.
        let binding = Arc::new(Binding {
            principal: principal.clone(),
            revision,
            policy: policy.clone(),
        });
        ensure!(
            repo.db.session.set(Arc::clone(&binding)).is_ok(),
            "hub connection already bound"
        );
        Ok(Self {
            principal,
            revision,
            policy,
            binding,
        })
    }

    pub fn current(&self, repo: &Repo) -> Result<()> {
        let binding = repo.managed_session()?;
        ensure!(
            std::ptr::eq(binding, self.binding.as_ref())
                && self.revision == binding.revision
                && self.principal == binding.principal
                && self.policy == binding.policy,
            "wrong hub connection"
        );
        binding.check_revision(repo)
    }

    pub fn require(&self, grant: &str) -> Result<()> {
        self.binding.require(grant)
    }

    pub fn allows(&self, principal: &str, grant: &str) -> bool {
        self.binding.allows(principal, grant)
    }

    pub fn key(&self, request: &str) -> Result<String> {
        self.binding.key(request)
    }
}

impl Binding {
    // Rechecked under the writer even if a policy reverts byte for byte.
    pub(crate) fn check_revision(&self, repo: &Repo) -> Result<()> {
        let (current, _): (i64, String) = repo.db.required("hub_policy", &["main"])?;
        ensure!(current == self.revision, "hub policy changed");
        Ok(())
    }

    pub(crate) fn require(&self, grant: &str) -> Result<()> {
        ensure!(self.allows(&self.principal, grant), "hub grant denied");
        Ok(())
    }

    pub(super) fn key(&self, request: &str) -> Result<String> {
        short(&self.principal)?;
        short(request)?;
        Ok(format!("hub/{}/{request}", self.principal))
    }
}

#[cfg(test)]
mod tests;
