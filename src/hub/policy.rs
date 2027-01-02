//! Local policy for main. Current membership and permanent leaf ownership
//! are distinct: removing a leaf revokes access, not its reservation.
use crate::{Repo, Rule, check_path};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub rule: Rule,
    pub members: BTreeMap<String, Member>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub leaves: Vec<String>,
    pub grants: Vec<String>,
}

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
        ensure!(self.hub_guard.get().is_none(), "local administration only");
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

/// Called after acquiring the write lock. The mapping and all grants are
/// immutable for this revision, even if the policy later reverts byte for byte.
pub(crate) fn check_revision(repo: &Repo, revision: i64) -> Result<()> {
    let (current, _): (i64, String) = repo.db.required("hub_policy", &["main"])?;
    ensure!(current == revision, "hub policy changed");
    Ok(())
}

pub struct Session {
    pub principal: String,
    pub revision: i64,
    pub policy: Policy,
    connection: [u8; 16],
}

impl Session {
    pub fn open(repo: &Repo, leaf: &str) -> Result<Self> {
        repo.require_source()?;
        ensure!(
            repo.hub_guard.get().is_none(),
            "hub connection already bound"
        );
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
        // Two different connections can have the same revision. Bind the
        // session to this connection only, without persisting a session ID.
        let mut connection = [0; 16];
        getrandom::fill(&mut connection).map_err(|e| anyhow::anyhow!("session token: {e}"))?;
        let can_submit = policy.members[&principal]
            .grants
            .iter()
            .any(|g| g == "submit");
        ensure!(
            repo.hub_principal
                .set((principal.clone(), can_submit))
                .is_ok(),
            "principal already bound"
        );
        repo.db.session.set(Some((connection, revision)));
        repo.hub_guard.set(Some(revision));
        Ok(Self {
            principal,
            revision,
            policy,
            connection,
        })
    }

    pub fn current(&self, repo: &Repo) -> Result<()> {
        ensure!(
            repo.hub_guard.get() == Some(self.revision),
            "wrong hub connection"
        );
        ensure!(
            repo.db.session.get() == Some((self.connection, self.revision)),
            "wrong hub connection"
        );
        check_revision(repo, self.revision)
    }

    pub fn require(&self, grant: &str) -> Result<()> {
        ensure!(self.allows(&self.principal, grant), "hub grant denied");
        Ok(())
    }

    pub fn allows(&self, principal: &str, grant: &str) -> bool {
        self.policy.members.get(principal).is_some_and(|member| {
            !member.leaves.is_empty() && member.grants.iter().any(|g| g == grant)
        })
    }

    pub fn key(&self, request: &str) -> Result<String> {
        short(&self.principal)?;
        short(request)?;
        Ok(format!("hub/{}/{request}", self.principal))
    }
}

#[cfg(test)]
mod tests;
