//! Local evidence, not a transferable capability. Never extend the serialized
//! candidate: its old content address is part of verification and retry.
use crate::{Candidate, Id, Repo, Submission, Tip, kv::Transaction, store::digest};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stages {
    candidate: Id,
    heads: Vec<Id>,
}

impl Stages {
    fn id(&self) -> Result<Id> {
        Ok(digest("integration-stages", &serde_json::to_vec(self)?))
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Stage {
    pub original: Submission,
    pub publication: Tip,
    pub before: Id,
    pub after: Id,
}

impl Repo {
    pub(crate) fn cancellation_enabled(&self) -> Result<bool> {
        Ok(self.db.get::<bool>("meta", &["cancellation_v1"])? == Some(true))
    }

    pub(crate) fn save_stages(&self, id: &str, heads: &[Id]) -> Result<()> {
        if !self.cancellation_enabled()? {
            return Ok(());
        }
        let tx = self.write()?;
        Self::save_stages_in(&tx, id, heads)?;
        tx.commit()
    }

    pub(crate) fn save_stages_in(tx: &Transaction<'_>, id: &str, heads: &[Id]) -> Result<()> {
        let evidence = Stages {
            candidate: id.into(),
            heads: heads.to_vec(),
        };
        if let Some((stamp, saved)) = tx.get::<(Id, Stages)>("batch_stages", &[id])? {
            ensure!(
                stamp == evidence.id()? && stamp == saved.id()?,
                "ambiguous integration stages"
            );
        } else {
            tx.insert("batch_stages", &[id], &(evidence.id()?, evidence))?;
        }
        Ok(())
    }

    // Only adoption of the exact verified candidate promotes staged evidence.
    // Missing stages are normal for legacy, manually resolved or corrected work.
    pub(crate) fn publish_stages(&self, c: &Candidate, verified: &str, tip: &Tip) -> Result<()> {
        if c.submissions.is_empty() {
            return Ok(());
        }
        let Some((stamp, stages)) = self.db.get::<(Id, Stages)>("batch_stages", &[verified])?
        else {
            return Ok(());
        };
        ensure!(
            stages.candidate == verified
                && stamp == stages.id()?
                && Self::candidate_id(c)? == verified
                && stages.heads.len() == c.submissions.len()
                && stages.heads.last() == Some(&tip.head),
            "invalid integration stages"
        );
        for item in &c.submissions {
            self.db.insert(
                "adopted_stages",
                &[&c.target, &item.request],
                &(verified, &stamp, tip),
            )?;
        }
        Ok(())
    }

    pub(super) fn published_stage(
        &self,
        target: &str,
        original: &Submission,
        publication: &Tip,
    ) -> Result<Stage> {
        let (id, stamp, saved) = self
            .db
            .get::<(Id, Id, Tip)>("adopted_stages", &[target, &original.request])?
            .context("no automatic integration evidence for this publication")?;
        let c = self.candidate(&id)?;
        let (stored, stages) = self.db.required::<(Id, Stages)>("batch_stages", &[&id])?;
        ensure!(
            saved == *publication
                && c.target == target
                && c.head == saved.head
                && c.expected.generation.checked_add(1) == Some(saved.generation)
                && id == stages.candidate
                && stamp == stored
                && stamp == stages.id()?
                && stages.heads.len() == c.submissions.len()
                && stages.heads.last() == Some(&c.head),
            "inconsistent publication evidence"
        );
        let i = c
            .submissions
            .iter()
            .position(|s| s == original)
            .context("submission not in published batch")?;
        let before = if i == 0 {
            &c.expected.head
        } else {
            &stages.heads[i - 1]
        };
        Ok(Stage {
            original: original.clone(),
            publication: saved,
            before: before.clone(),
            after: stages.heads[i].clone(),
        })
    }
}
