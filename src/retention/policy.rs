//! Terminal protection policy. All times are caller-supplied Unix seconds.
use super::Scope;
use crate::{Id, check_path, hub::short, store::valid_id};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pin {
    pub head: Id,
    pub scope: Scope,
    pub created: u64,
    pub release: Option<Release>,
    pub leases: BTreeMap<String, u64>,
    pub objects: BTreeSet<Id>,
    pub collected: BTreeSet<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Release {
    pub at: u64,
    pub keep_seconds: Option<u64>,
}

impl Release {
    fn deadline(&self) -> Result<Option<u64>> {
        let Some(seconds) = self.keep_seconds else {
            return Ok(None);
        };
        ensure!(seconds > 0, "retention interval must be positive");
        Ok(Some(
            self.at
                .checked_add(seconds)
                .context("retention deadline overflow")?,
        ))
    }
}

impl Pin {
    pub(super) fn validate(&self, now: u64) -> Result<()> {
        ensure!(self.created <= now, "time precedes pin creation");
        if let Some(release) = &self.release {
            ensure!(
                (self.created..=now).contains(&release.at),
                "invalid release time"
            );
        }
        if let Scope::File(path) | Scope::Directory(path) = &self.scope {
            check_path(path)?;
        }
        ensure!(self.objects.contains(&self.head), "pin missing head");
        ensure!(
            self.objects.iter().all(|id| valid_id(id)),
            "invalid pin object id"
        );
        for (name, until) in &self.leases {
            short(name)?;
            ensure!(*until > self.created, "invalid lease deadline");
        }
        let deadline = self.until()?;
        ensure!(
            self.collected.is_subset(&self.objects),
            "unknown collected object"
        );
        ensure!(
            self.collected.is_empty() || deadline.is_some_and(|end| now > end),
            "premature collection"
        );
        Ok(())
    }

    /// Inclusive last protected second, or indefinite protection.
    pub(super) fn until(&self) -> Result<Option<u64>> {
        let Some(release) = &self.release else {
            return Ok(None);
        };
        Ok(release
            .deadline()?
            .map(|end| self.leases.values().copied().fold(end, u64::max)))
    }

    pub(super) fn release(&mut self, now: u64, keep_seconds: Option<u64>) -> Result<()> {
        self.validate(now)?;
        if let Some(release) = &self.release {
            ensure!(release.keep_seconds == keep_seconds, "release is immutable");
            return Ok(());
        }
        let release = Release {
            at: now,
            keep_seconds,
        };
        release.deadline()?;
        self.release = Some(release);
        Ok(())
    }

    pub(super) fn lease(&mut self, name: &str, now: u64, until: u64) -> Result<()> {
        self.validate(now)?;
        ensure!(self.release.is_none(), "pin already released");
        short(name)?;
        ensure!(until > now, "lease deadline must be in the future");
        ensure!(
            self.leases.get(name).is_none_or(|old| until >= *old),
            "cannot shorten lease"
        );
        self.leases.insert(name.into(), until);
        Ok(())
    }
}

pub(super) fn deadlines(
    pins: &BTreeMap<String, Pin>,
    now: u64,
) -> Result<BTreeMap<Id, Option<u64>>> {
    let mut held = BTreeMap::<Id, Option<u64>>::new();
    let mut collected_after = BTreeMap::<&Id, u64>::new();
    for (name, pin) in pins {
        short(name)?;
        pin.validate(now)?;
        let end = pin.until()?;
        for id in &pin.collected {
            let end = end.context("collected indefinitely protected object")?;
            let previous = collected_after.entry(id).or_default();
            *previous = (*previous).max(end);
        }
        for id in pin.objects.difference(&pin.collected) {
            held.entry(id.clone())
                .and_modify(|old| {
                    *old = old.zip(end).map(|(a, b)| a.max(b));
                })
                .or_insert(end);
        }
    }
    // A later pin can fetch a fresh copy, but an overlapping holder would
    // have prevented collection or been marked collected in the same pass.
    for pin in pins.values() {
        for id in pin.objects.difference(&pin.collected) {
            if let Some(end) = collected_after.get(id) {
                ensure!(
                    pin.created > *end,
                    "inconsistent collection of shared object"
                );
            }
        }
    }
    Ok(held)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(created: u64) -> Pin {
        let head = "a".repeat(64);
        Pin {
            objects: BTreeSet::from([head.clone()]),
            head,
            created,
            scope: Scope::Snapshot,
            release: None,
            leases: BTreeMap::new(),
            collected: BTreeSet::new(),
        }
    }

    #[test]
    fn inclusive_lease_and_immutable_release() -> Result<()> {
        let mut p = pin(10);
        p.lease("reader", 10, 20)?;
        assert!(p.lease("reader", 11, 19).is_err());
        p.release(12, Some(5))?;
        p.release(18, Some(5))?;
        assert_eq!(p.until()?, Some(20));
        assert!(p.release(11, Some(5)).is_err());
        assert!(p.release(18, None).is_err());
        assert!(p.lease("reader", 18, 30).is_err());
        p.collected.insert(p.head.clone());
        assert!(p.validate(20).is_err());
        p.validate(21)
    }

    #[test]
    fn invalid_release_does_not_change_protection() -> Result<()> {
        let mut p = pin(1);
        assert!(p.release(0, Some(1)).is_err());
        assert!(p.release(1, Some(0)).is_err());
        assert!(p.release(u64::MAX, Some(1)).is_err());
        p.release(2, None)?;
        assert_eq!(p.until()?, None);
        p.collected.insert(p.head.clone());
        assert!(p.validate(u64::MAX).is_err());
        Ok(())
    }

    #[test]
    fn shared_objects_require_consistent_collection_until_refetched() -> Result<()> {
        let mut first = pin(1);
        first.release(2, Some(3))?;
        let id = first.head.clone();
        let mut pins = BTreeMap::from([("first".into(), first), ("second".into(), pin(2))]);
        assert_eq!(deadlines(&pins, 10)?[&id], None);
        pins.get_mut("second").unwrap().release(3, Some(4))?;
        assert_eq!(deadlines(&pins, 10)?[&id], Some(7));
        pins.get_mut("first").unwrap().collected.insert(id.clone());
        assert!(deadlines(&pins, 10).is_err());
        pins.get_mut("second").unwrap().collected.insert(id.clone());
        assert!(deadlines(&pins, 10)?.is_empty());
        pins.insert("fresh".into(), pin(9));
        assert_eq!(deadlines(&pins, 10)?[&id], None);
        Ok(())
    }
}
