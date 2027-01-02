//! Isolated snapshot store. The ordinary lookup path never consults this
//! namespace; even identical content acquired by an ordinary write is retained.
use super::{
    Inventory, Scope,
    materialize::materialize,
    ordinary::validate_object,
    policy::{Pin, deadlines},
};
use crate::{
    Id, Repo,
    hub::short,
    store::{BLOB, COMMIT, NODE, digest},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
    pub actor: Id,
    pub generation: u64,
    pub watermark: u64,
    pub pins: BTreeMap<String, Pin>,
    pub receipts: BTreeMap<Id, super::reclaim::Collection>,
}

#[derive(Debug, Serialize)]
pub struct Holdings {
    pub generation: u64,
    pub watermark: u64,
    pins: BTreeMap<String, Pin>,
    /// Last protected Unix second for every present offline object. None
    /// means indefinite. A passed deadline alone never authorizes deletion.
    pub deadlines: BTreeMap<Id, Option<u64>>,
    pub ordinary_overlap: BTreeSet<Id>,
}

pub(super) fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

impl Repo {
    pub(crate) fn initialize_ledger(&self) -> Result<()> {
        self.store_ledger(&Ledger {
            actor: self.actor.clone(),
            generation: 0,
            watermark: now()?,
            pins: BTreeMap::new(),
            receipts: BTreeMap::new(),
        })
    }

    fn store_ledger(&self, ledger: &Ledger) -> Result<()> {
        let bytes = serde_json::to_vec(ledger)?;
        ensure!(bytes.len() <= 16 * 1024 * 1024, "offline ledger too large");
        self.db.put(
            "offline_state",
            &["ledger"],
            &(digest("offline-ledger-v1", &bytes), ledger),
        )
    }

    pub(super) fn advance_ledger(&self, ledger: &mut Ledger, at: u64) -> Result<()> {
        ensure!(at >= ledger.watermark, "clock moved backwards");
        ledger.watermark = at;
        ledger.generation = ledger
            .generation
            .checked_add(1)
            .context("offline generation exhausted")?;
        self.store_ledger(ledger)
    }

    pub(super) fn terminal(&self) -> Result<()> {
        ensure!(
            self.db.offline() && self.hub_guard.get().is_none(),
            "requires an explicitly enabled local offline terminal"
        );
        self.db.check_format(true)
    }

    fn offline_read(&self, kind: &str, id: &str) -> Result<Vec<u8>> {
        let (actual, bytes) = self
            .db
            .offline_object(id)?
            .context("missing offline dependency")?;
        ensure!(kind == actual, "wrong offline dependency kind");
        validate_object(kind, id, &bytes)?;
        Ok(bytes)
    }

    fn inventory_pin(&self, pin: &Pin) -> Result<Inventory> {
        ensure!(pin.collected.is_empty(), "pin already reclaimed");
        let inv = self.inspect_with(&pin.head, &pin.scope, |kind, id| {
            self.offline_read(kind, id)
        })?;
        ensure!(
            inv.ready() && inv.objects == pin.objects,
            "pin dependency mismatch"
        );
        super::materialize::check_expansion(&inv, |id| {
            Ok(self.offline_read(BLOB, id)?.len() as u64)
        })?;
        Ok(inv)
    }

    // Also used on a private staging DB, before any marker is published.
    pub(super) fn checked_ledger(&self) -> Result<Ledger> {
        let (tag, ledger): (Id, Ledger) = self.db.required("offline_state", &["ledger"])?;
        ensure!(
            tag == digest("offline-ledger-v1", &serde_json::to_vec(&ledger)?)
                && ledger.actor == self.actor,
            "invalid offline ledger"
        );
        ensure!(
            self.db
                .scan::<serde::de::IgnoredAny>("offline_state", &[])?
                .len()
                == 1,
            "unknown offline state"
        );
        let at = now()?;
        ensure!(at >= ledger.watermark, "clock moved backwards");
        ledger.check_receipts()?;
        let held = deadlines(&ledger.pins, ledger.watermark)?;
        let ids = self.db.offline_ids()?;
        ensure!(held.len() == ids.len(), "unaccounted offline dependencies");
        for id in ids {
            ensure!(held.contains_key(&id), "unknown offline object");
            let (kind, data) = self
                .db
                .offline_object(&id)?
                .context("missing offline object")?;
            ensure!(
                matches!(kind.as_str(), BLOB | COMMIT | NODE),
                "unexpected offline kind"
            );
            validate_object(&kind, &id, &data)?;
            if self.db.contains("objects", &[&id])? {
                ensure!(
                    self.db.required::<bool>("offline_promoted", &[&id])?
                        && self.get(&kind, &id)? == data,
                    "missing ordinary protection"
                );
            }
        }
        for pin in ledger.pins.values().filter(|p| p.collected.is_empty()) {
            self.inventory_pin(pin)?;
        }
        for (k, v) in self.db.scan::<bool>("offline_promoted", &[])? {
            ensure!(
                k.len() == 1 && v && held.contains_key(&k[0]),
                "invalid permanent protection"
            );
        }
        Ok(ledger)
    }

    pub(super) fn describe_holds(&self, ledger: Ledger) -> Result<Holdings> {
        let mut deadlines = deadlines(&ledger.pins, ledger.watermark)?;
        let mut ordinary_overlap = BTreeSet::new();
        for (key, _) in self.db.scan::<bool>("offline_promoted", &[])? {
            let [id]: [Id; 1] = key
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid overlap key"))?;
            deadlines.insert(id.clone(), None);
            ordinary_overlap.insert(id);
        }
        Ok(Holdings {
            generation: ledger.generation,
            watermark: ledger.watermark,
            pins: ledger.pins,
            deadlines,
            ordinary_overlap,
        })
    }

    pub fn holdings(&self) -> Result<Holdings> {
        let _tx = self.db.transaction()?;
        self.terminal()?;
        self.describe_holds(self.checked_ledger()?)
    }

    /// Fill a new protected snapshot in one durable batch. Source failure or
    /// an absent path leaves neither an incomplete pin nor an orphan object.
    pub fn pin_offline(
        &self,
        source: &Repo,
        name: &str,
        head: &str,
        scope: &Scope,
    ) -> Result<Inventory> {
        short(name)?;
        source.require_source()?;
        ensure!(
            source.actor != self.actor && source.hub_guard.get().is_none(),
            "independent local source required"
        );
        let tx = self.write()?;
        self.terminal()?;
        let mut ledger = self.checked_ledger()?;
        if let Some(old) = ledger.pins.get(name) {
            ensure!(
                old.head == head && &old.scope == scope && old.release.is_none(),
                "pin name already used"
            );
            return self.inventory_pin(old);
        }
        let mut budget = 64 * 1024 * 1024usize;
        let inv = self.inspect_with(head, scope, |kind, id| {
            if self.db.contains("offline_objects", &[id])? {
                return self.offline_read(kind, id);
            }
            let data = if self.db.contains("objects", &[id])? {
                self.get(kind, id)?
            } else {
                source.get(kind, id)?
            };
            validate_object(kind, id, &data)?;
            budget = budget
                .checked_sub(data.len() + 128)
                .context("offline acquisition too large")?;
            self.db.add_offline(kind, id, &data)?;
            Ok(data)
        })?;
        ensure!(inv.ready(), "missing pin inputs; inspect source scope");
        let at = now()?;
        ledger.pins.insert(
            name.into(),
            Pin {
                head: head.into(),
                scope: scope.clone(),
                created: at,
                release: None,
                leases: BTreeMap::new(),
                objects: inv.objects.clone(),
                collected: BTreeSet::new(),
            },
        );
        self.advance_ledger(&mut ledger, at)?;
        self.checked_ledger()?;
        tx.commit()?;
        Ok(inv)
    }

    pub fn restore_pin(&self, name: &str, dest: &Path) -> Result<Inventory> {
        let _tx = self.db.transaction()?;
        self.terminal()?;
        let ledger = self.checked_ledger()?;
        let pin = ledger.pins.get(name).context("unknown pin")?;
        let inv = self.inventory_pin(pin)?;
        materialize(&inv, dest, |id| self.offline_read(BLOB, id))?;
        Ok(inv)
    }

    fn change_pin(
        &self,
        name: &str,
        change: impl FnOnce(&mut Pin, u64) -> Result<()>,
    ) -> Result<Holdings> {
        let tx = self.write()?;
        self.terminal()?;
        let mut ledger = self.checked_ledger()?;
        let at = now()?;
        let pin = ledger.pins.get_mut(name).context("unknown pin")?;
        let before = serde_json::to_vec(pin)?;
        change(pin, at)?;
        if before != serde_json::to_vec(pin)? {
            self.advance_ledger(&mut ledger, at)?;
        }
        let result = self.describe_holds(ledger)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn pin_lease(&self, name: &str, lease: &str, until_unix: u64) -> Result<Holdings> {
        self.change_pin(name, |pin, at| pin.lease(lease, at, until_unix))
    }

    pub fn release_pin(&self, name: &str, keep_seconds: Option<u64>) -> Result<Holdings> {
        self.change_pin(name, |pin, at| pin.release(at, keep_seconds))
    }
}
