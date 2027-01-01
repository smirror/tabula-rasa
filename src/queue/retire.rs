use super::{Submission, SubmissionStatus};
use crate::{ErrorCode, Repo, error::failure};
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Retirement {
    Withdrawn,
    Replaced { request: String },
}

#[derive(Copy, Clone)]
pub(crate) enum Authority<'a> {
    Local,
    Managed(&'a str),
    Pinned(&'a str),
}

impl Repo {
    pub fn enable_cancellation(&self) -> Result<()> {
        if self.hub_guard.get().is_some() {
            return Err(failure(ErrorCode::Refused, "local administration only"));
        }
        let tx = self.write()?;
        tx.put("meta", &["cancellation_v1"], &true)?;
        tx.commit()
    }

    pub(crate) fn require_cancellation(&self) -> Result<()> {
        if self.db.get::<bool>("meta", &["cancellation_v1"])? != Some(true) {
            return Err(failure(ErrorCode::Refused, "cancellation not enabled"));
        }
        Ok(())
    }

    pub(super) fn check_namespace(
        &self,
        actor: Authority<'_>,
        target: &str,
        item: &Submission,
    ) -> Result<()> {
        let allowed = match actor {
            Authority::Local => self.hub_guard.get().is_none(),
            Authority::Managed(principal) => {
                self.hub_principal
                    .get()
                    .is_some_and(|(name, _)| name == principal)
                    && target == "main"
                    && item
                        .request
                        .strip_prefix("hub/")
                        .and_then(|s| s.split_once('/'))
                        .is_some_and(|(owner, _)| owner == principal)
            }
            Authority::Pinned(sender) => {
                self.hub_guard.get().is_none()
                    && item
                        .request
                        .strip_prefix(sender)
                        .is_some_and(|s| s.starts_with('/'))
            }
        };
        if !allowed {
            return Err(failure(ErrorCode::Refused, "wrong receipt namespace"));
        }
        Ok(())
    }

    pub(crate) fn authorize_receipt(
        &self,
        actor: Authority<'_>,
        target: &str,
        item: &Submission,
    ) -> Result<()> {
        self.check_namespace(actor, target, item)?;
        let owned = match actor {
            Authority::Local => true,
            Authority::Managed(principal) => self.managed_owner(item)? == principal,
            Authority::Pinned(sender) => {
                self.db
                    .get::<(String, String)>("pinned_owners", &[target, &item.request])?
                    == Some((sender.into(), serde_json::to_string(item)?))
            }
        };
        if !owned {
            return Err(failure(ErrorCode::Refused, "not the receipt owner"));
        }
        Ok(())
    }

    // Called only for a new primary row, never to claim a replayed name.
    pub(super) fn bind_receipt(
        &self,
        actor: Authority<'_>,
        target: &str,
        item: &Submission,
    ) -> Result<()> {
        self.check_namespace(actor, target, item)?;
        match actor {
            Authority::Local => Ok(()),
            Authority::Managed(_) => self.bind_owner(target, item),
            Authority::Pinned(sender) => self.db.insert(
                "pinned_owners",
                &[target, &item.request],
                &(sender, serde_json::to_string(item)?),
            ),
        }
    }

    pub fn withdraw(&self, target: &str, request: &str) -> Result<SubmissionStatus> {
        self.retire(Authority::Local, target, request, None)
    }

    pub fn replace(
        &self,
        target: &str,
        request: &str,
        replacement: &Submission,
    ) -> Result<SubmissionStatus> {
        self.retire(Authority::Local, target, request, Some(replacement))
    }

    pub(crate) fn retire(
        &self,
        actor: Authority<'_>,
        target: &str,
        request: &str,
        replacement: Option<&Submission>,
    ) -> Result<SubmissionStatus> {
        self.require_cancellation()?;
        let replacement = replacement
            .map(|s| Submission::new(&s.source, &s.request, &s.after))
            .transpose()?;
        let state = match &replacement {
            None => Retirement::Withdrawn,
            Some(next) => Retirement::Replaced {
                request: next.request.clone(),
            },
        };
        let check = || -> Result<SubmissionStatus> {
            let old = self
                .status(target, request)?
                .ok_or_else(|| failure(ErrorCode::NotFound, "unknown submission"))?;
            self.authorize_receipt(actor, target, &old.submission)?;
            if !old.is_pending() && old.retired.as_ref() != Some(&state) {
                return Err(failure(ErrorCode::Conflict, "submission already finalized"));
            }
            if let Some(next) = &replacement {
                self.check_namespace(actor, target, next)?;
                match self.status(target, &next.request)? {
                    None if old.is_pending() => (),
                    Some(found) if !old.is_pending() && found.submission == *next => {
                        self.authorize_receipt(actor, target, next)?;
                    }
                    _ => return Err(failure(ErrorCode::Conflict, "replacement receipt mismatch")),
                }
            }
            Ok(old)
        };

        // Admission can walk object history. Do it outside the writer, and
        // never require availability again for a committed replacement.
        let admission = if let Some(next) = &replacement {
            let snapshot = self.db.unchecked_transaction()?;
            let old = check()?;
            snapshot.commit()?;
            if old.is_pending() {
                Some((old.submission, self.require_complete(&next.source)?))
            } else {
                None
            }
        } else {
            None
        };
        let tx = self.write()?;
        self.require_cancellation()?;
        let mut old = check()?;
        if !old.is_pending() {
            tx.commit()?;
            return Ok(old);
        }
        if replacement.is_some() {
            let Some((original, epoch)) = admission else {
                return Err(failure(
                    ErrorCode::Conflict,
                    "missing replacement admission",
                ));
            };
            if original != old.submission {
                return Err(failure(ErrorCode::Conflict, "stale submission"));
            }
            self.check_epoch(epoch)?;
        }
        let (payload, sequence) = self.pending_receipt(target, &old.submission)?;
        let key = [target, request];
        let marker = serde_json::to_string(&serde_json::json!({"retired": state}))?;
        tx.put("submissions", &key, &(payload, Some(marker), sequence))?;
        if !tx.delete("pending_submissions", &key)? {
            return Err(failure(
                ErrorCode::InvalidData,
                "missing pending submission",
            ));
        }
        if let Some(next) = &replacement {
            self.insert_submission(&tx, target, next, actor)?;
        }
        #[cfg(test)]
        super::stop("before-retire");
        tx.commit()?;
        #[cfg(test)]
        super::stop("after-retire");
        old.retired = Some(state);
        Ok(old)
    }
}
