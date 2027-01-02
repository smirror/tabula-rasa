//! Logical backup boundary. Never import WAL state, physical receipts, caches
//! or caller-supplied indexes; leave the raw setter private to this module.
use super::{Db, decode, key, lease, recovery};
use anyhow::{Context, Result, bail, ensure};

type Row = (Vec<u8>, Vec<u8>);

fn authoritative(raw: &[u8]) -> Result<bool> {
    let split = raw.iter().position(|&b| b == 0).context("missing table")?;
    let table = std::str::from_utf8(&raw[..split])?;
    let parts = decode(&raw[split + 1..])?;
    let fields: Vec<_> = parts.iter().map(String::as_str).collect();
    ensure!(raw == key(table, &fields), "noncanonical backup key");
    let arity = match table {
        "certified"
        | "pending_submissions"
        | "rewrites"
        | "decision_file_v2"
        | "queue_blocked"
        | "inverse_checked"
        | "recheck_success" => return Ok(false),
        "meta" => {
            ensure!(
                matches!(
                    fields.as_slice(),
                    ["format"
                        | "actor"
                        | "delivery"
                        | "epoch"
                        | "bound"
                        | "submission_seq"
                        | "cancellation_v1"]
                ),
                "unknown backup metadata"
            );
            1
        }
        "offline_state" | "offline_objects" | "offline_promoted" => 1,
        "objects" | "refs" | "resolutions" | "remote_pins" | "check_attempts"
        | "proof_attempts" | "hub_deliveries" | "hub_attempts" | "hub_decisions" | "hub_leaves"
        | "hub_owners" | "hub_policy" | "hub_proofs" | "identity_intents" | "incoming_edits"
        | "inverse_sources" | "batch_stages" | "failed_checks" => 1,
        "adopted_stages" | "deliveries" | "hub_candidates" | "inverse_intents" | "operations"
        | "pinned_owners" | "series_requests" | "submissions" => 2,
        "hub_failures" => 3,
        _ => bail!("unknown backup table: {table}"),
    };
    ensure!(fields.len() == arity, "wrong backup key arity: {table}");
    Ok(true)
}

impl Db {
    pub(crate) fn dump_offline(rows: &[Row]) -> Result<bool> {
        let tag = key("meta", &["format"]);
        let i = rows
            .binary_search_by(|(k, _)| k.cmp(&tag))
            .map_err(|_| anyhow::anyhow!("missing backup format"))?;
        let format = serde_json::from_slice::<u64>(&rows[i].1)?;
        ensure!(
            matches!(format, 3 | super::OFFLINE_VERSION),
            "invalid backup format"
        );
        let offline = format == super::OFFLINE_VERSION;
        ensure!(
            offline || !rows.iter().any(|(k, _)| k.starts_with(b"offline_")),
            "offline data in ordinary backup"
        );
        Ok(offline)
    }

    /// Project only the ordinary terminal namespaces into a NEW v3 database.
    /// Callers must preserve and validate the separate full recovery archive.
    pub(crate) fn ordinary_projection(&self) -> Result<Vec<Row>> {
        ensure!(self.offline(), "offline format required");
        let mut rows = self.logical_rows()?;
        ensure!(Self::dump_offline(&rows)?, "wrong projection source");
        rows.retain(|(k, _)| !k.starts_with(b"offline_"));
        let tag = key("meta", &["format"]);
        let i = rows
            .binary_search_by(|(k, _)| k.cmp(&tag))
            .map_err(|_| anyhow::anyhow!("missing format"))?;
        rows[i].1 = serde_json::to_vec(&3u64)?;
        Ok(rows)
    }

    pub(crate) fn offline_ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let prefix = key("offline_objects", &[]);
        self.visit(&prefix, |k, _| {
            let mut parts = decode(&k[prefix.len()..])?;
            ensure!(parts.len() == 1, "invalid offline key");
            ids.push(parts.pop().unwrap());
            Ok(())
        })?;
        Ok(ids)
    }

    pub(crate) fn offline_object(&self, id: &str) -> Result<Option<(String, Vec<u8>)>> {
        let Some(mut raw) = self.read(&key("offline_objects", &[id]))? else {
            return Ok(None);
        };
        let split = raw
            .iter()
            .position(|&b| b == 0)
            .context("invalid offline object")?;
        let kind = std::str::from_utf8(&raw[..split])?.to_owned();
        raw.drain(..=split);
        Ok(Some((kind, raw)))
    }

    pub(crate) fn add_offline(&self, kind: &str, id: &str, data: &[u8]) -> Result<()> {
        ensure!(
            self.offline() && !self.is_autocommit(),
            "offline transaction required"
        );
        ensure!(
            !self.contains("offline_objects", &[id])?,
            "duplicate offline object"
        );
        if self.contains("objects", &[id])? {
            self.put("offline_promoted", &[id], &true)?;
        }
        self.set(
            key("offline_objects", &[id]),
            Some([kind.as_bytes(), b"\0", data].concat()),
        )
    }

    pub(crate) fn logical_rows(&self) -> Result<Vec<Row>> {
        ensure!(!self.is_autocommit(), "logical export requires a gate");
        let mut rows = Vec::new();
        let mut budget = 256 * 1024 * 1024usize - 12;
        self.visit(&[], |k, v| {
            if k != lease::CLOCK && !recovery::private(k) && authoritative(k)? {
                budget = budget
                    .checked_sub(8 + k.len() + v.len())
                    .context("backup too large")?;
                ensure!(rows.len() < 1_000_000, "too many backup rows");
                // Validate the inputs to retry-index reconstruction on export
                // and on the independent reread before publishing a restore.
                if k.starts_with(b"proof_attempts\0") {
                    let (candidate, attempt): (Option<String>, Option<i64>) =
                        serde_json::from_slice(v).context("invalid proof binding")?;
                    ensure!(
                        candidate.is_some() == attempt.is_some(),
                        "partial proof binding"
                    );
                } else if k.starts_with(b"check_attempts\0") {
                    serde_json::from_slice::<i64>(v).context("invalid attempt")?;
                } else if k.starts_with(b"hub_attempts\0") {
                    serde_json::from_slice::<(Option<String>, Option<i64>, Option<i64>, bool)>(v)
                        .context("invalid managed attempt")?;
                } else if !k.starts_with(b"objects\0") && !k.starts_with(b"offline_objects\0") {
                    serde_json::from_slice::<serde::de::IgnoredAny>(v).context("invalid record")?;
                }
                rows.push((k.to_vec(), v.to_vec()));
            }
            Ok(())
        })?;
        Ok(rows)
    }

    /// Only on a new unpublished store. The engine already enrolled a private
    /// recovery receipt. Index construction follows before publication.
    pub(crate) fn stage_logical(&self, rows: Vec<Row>) -> Result<()> {
        ensure!(!self.is_autocommit(), "logical import requires a gate");
        self.visit(&[], |key, _| {
            ensure!(recovery::private(key), "restore requires an empty store");
            Ok(())
        })?;
        for (k, v) in rows {
            ensure!(authoritative(&k)?, "derived entry in backup");
            self.set(k, Some(v))?;
        }
        Ok(())
    }
}

#[test]
fn logical_import_rejects_derived_and_unknown_tables_and_export_rejects_unknown() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Db::create(dir.path())?;
    let tx = db.transaction()?;
    let unknown = "unknown backup table: future_table";
    for (table, expected) in [
        ("future_table", unknown),
        ("certified", "derived entry in backup"),
        ("inverse_checked", "derived entry in backup"),
        ("recheck_success", "derived entry in backup"),
    ] {
        let row = (key(table, &["id"]), b"true".to_vec());
        let err = tx.stage_logical(vec![row]).unwrap_err();
        assert_eq!(err.to_string(), expected, "importing {table}");
    }

    tx.put("future_table", &["id"], &true)?;
    assert_eq!(tx.logical_rows().unwrap_err().to_string(), unknown);
    Ok(())
}
