//! Local policy for main. Current membership and permanent leaf ownership
//! are distinct: removing a leaf revokes access, not its reservation.
use crate::{Repo, Rule, check_path};
use anyhow::{Result, ensure};
use rusqlite::params;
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
    fn validate(&self) -> Result<()> {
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
        ensure!(self.hub_guard.get().is_none(), "local administration only");
        policy.validate()?;
        let data = serde_json::to_string(policy)?;
        let tx = self.write()?;
        // Legacy hubs must still be able to rotate and revoke credentials.
        // An empty schema is not evidence of an existing managed repository.
        if !self.tracks_delivery()? {
            let existing = tx.table_exists(None, "hub_policy")?
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM hub_policy WHERE target='main' AND revision>0)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?;
            ensure!(existing, "cannot promote a store without a delivery ledger");
        }
        self.hub_schema()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS hub_policy(
                target TEXT PRIMARY KEY CHECK(target='main'), revision INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS hub_leaves(
                leaf TEXT PRIMARY KEY, principal TEXT NOT NULL);",
        )?;
        for (principal, member) in &policy.members {
            for leaf in &member.leaves {
                let inserted = tx.execute(
                    "INSERT INTO hub_leaves VALUES(?,?) ON CONFLICT(leaf) DO NOTHING",
                    params![leaf, principal],
                )?;
                if inserted == 0 {
                    let owner: String = tx.query_row(
                        "SELECT principal FROM hub_leaves WHERE leaf=?",
                        [leaf],
                        |r| r.get(0),
                    )?;
                    ensure!(owner == *principal, "peer fingerprint already reserved");
                }
            }
        }
        let revision: i64 = tx.query_row(
            "INSERT INTO hub_policy VALUES('main',1,?)
             ON CONFLICT(target) DO UPDATE SET revision=revision+1, data=excluded.data
             WHERE revision < 9223372036854775807 RETURNING revision",
            [data],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(revision)
    }
}

/// Called after acquiring the write lock. The mapping and all grants are
/// immutable for this revision, even if the policy later reverts byte for byte.
pub(crate) fn check_revision(repo: &Repo, revision: i64) -> Result<()> {
    let current: i64 = repo.db.query_row(
        "SELECT revision FROM hub_policy WHERE target='main'",
        [],
        |r| r.get(0),
    )?;
    ensure!(current == revision, "hub policy changed");
    Ok(())
}

pub struct Session {
    pub principal: String,
    pub revision: i64,
    pub policy: Policy,
    connection: Vec<u8>,
}

impl Session {
    pub fn open(repo: &Repo, leaf: &str) -> Result<Self> {
        ensure!(
            repo.hub_guard.get().is_none(),
            "hub connection already bound"
        );
        let (principal, revision, data): (String, i64, String) = repo.db.query_row(
            "SELECT principal,revision,data FROM hub_policy JOIN hub_leaves ON leaf=?
             WHERE target='main'",
            [leaf],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let policy: Policy = serde_json::from_str(&data)?;
        ensure!(
            policy
                .members
                .get(&principal)
                .is_some_and(|m| m.leaves.iter().any(|l| l == leaf)),
            "inactive peer fingerprint"
        );
        // Two different connections can have the same revision. Bind the
        // session to this connection only, without persisting a session ID.
        repo.db
            .execute_batch("CREATE TEMP TABLE hub_session AS SELECT randomblob(16) AS token")?;
        let connection = repo
            .db
            .query_row("SELECT token FROM temp.hub_session", [], |r| r.get(0))?;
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
        let bound: bool = repo.db.query_row(
            "SELECT token=? FROM temp.hub_session",
            [&self.connection],
            |r| r.get(0),
        )?;
        ensure!(bound, "wrong hub connection");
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
