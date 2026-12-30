//! Compiled inside b9f5377 only. Repo::open may install extensions, so the
//! caller must supply a private copy of the already verified v2 snapshot.
use crate::Repo;
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, types::ValueRef};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::Path,
};

use Column::*;
#[derive(Clone, Copy)]
enum Column {
    Text,
    Int,
    Blob,
    Flag,
    OptionalText,
    OptionalInt,
}

// Wire order, one-based SQL key positions, and storage classes in SELECT order.
// submissions includes the actual rowid as its final value.
const TABLES: &[(&str, &[usize], &[Column])] = &[
    ("hub_deliveries", &[1], &[Text, OptionalText]),
    ("certified", &[1], &[Text, Text, Int, OptionalText]),
    ("check_attempts", &[1], &[Text, Int]),
    (
        "decision_file_v2",
        &[1, 2],
        &[Text, Text, Int, Text, Text, Int, Text],
    ),
    ("deliveries", &[1, 2], &[Text, Text, Text, Flag]),
    ("failed_checks", &[1, 2], &[Text, Text]),
    (
        "hub_attempts",
        &[1],
        &[Text, OptionalText, OptionalInt, OptionalInt, Flag],
    ),
    ("hub_candidates", &[1, 2], &[Text, Int, Text]),
    ("hub_decisions", &[1], &[Text, Text]),
    ("hub_failures", &[1, 2, 4], &[Text, Int, Int, Text, Text]),
    ("hub_leaves", &[1], &[Text, Text]),
    ("hub_owners", &[1], &[Text, Text, Text]),
    ("hub_policy", &[1], &[Text, Int, Text]),
    ("hub_proofs", &[1], &[Text, Int, Text]),
    ("identity_intents", &[1], &[Text, Text]),
    ("incoming_edits", &[1], &[Text, Blob]),
    ("lab_derived", &[1], &[Int, Text]),
    ("lab_mode", &[], &[Text]),
    ("lab_revisions", &[1], &[Int, Text, Blob, Int]),
    ("objects", &[1], &[Text, Text, Blob]),
    ("operations", &[1, 2], &[Text, Text, Text, Text]),
    ("proof_attempts", &[1], &[Text, OptionalText, OptionalInt]),
    ("queue_blocked", &[1, 2], &[Text, Text, Text, Text]),
    ("refs", &[1], &[Text, Text, Int]),
    ("remote_pins", &[1], &[Text, Text, Text, Text, Int]),
    ("resolutions", &[1], &[Text, Text]),
    ("series_requests", &[1, 2], &[Text, Text, Text, Text, Flag]),
    (
        "submissions",
        &[1, 2],
        &[Text, Text, Text, OptionalText, Int],
    ),
];

fn scalar(db: &Connection, sql: &str) -> Result<i64> {
    Ok(db.query_row(sql, [], |row| row.get(0))?)
}

pub fn export(path: &Path) -> Result<()> {
    let repo = Repo::open(path)?;
    repo.db
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    let db = repo.db.unchecked_transaction()?;
    ensure!(
        scalar(&db, "PRAGMA query_only")? == 1,
        "expected read-only export"
    );
    ensure!(
        scalar(&db, "PRAGMA application_id")? == 0,
        "unexpected application id"
    );
    ensure!(
        scalar(&db, "SELECT count(*) FROM identity")? == 1,
        "invalid identity"
    );
    repo.tip("main")?;
    repo.tip("work")?;

    let mut tables = Vec::new();
    for &(name, _, _) in TABLES {
        let present: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
            [name],
            |row| row.get(0),
        )?;
        let count = if present {
            scalar(&db, &format!("SELECT count(*) FROM {name}"))?
        } else {
            ensure!(
                !matches!(
                    name,
                    "certified" | "objects" | "operations" | "refs" | "submissions"
                ),
                "missing {name}"
            );
            0
        };
        if name == "lab_mode" && present {
            ensure!(count == 1, "invalid lab_mode count");
        }
        tables.push((name, count));
    }
    let header = json!({
        "schema": "tabula-v2/b9f5377/1",
        "actor": repo.actor,
        "delivery": repo.tracks_delivery()?,
        "epoch": scalar(&db, "SELECT value FROM integrity_epoch WHERE singleton=1")?,
        "bound": scalar(&db, "SELECT n FROM object_bound WHERE singleton=1")?,
        "submission_seq": scalar(&db, "SELECT coalesce(max(rowid),0) FROM submissions")?,
        "tables": tables,
    });
    let mut out = io::BufWriter::new(io::stdout().lock());
    writeln!(out, "{header}")?;
    for (&(name, keys, columns), (_, count)) in TABLES.iter().zip(tables) {
        if count == 0 {
            continue;
        }
        let extra = if name == "submissions" { ",rowid" } else { "" };
        let mut sql = format!("SELECT *{extra} FROM {name}");
        if !keys.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(
                &keys
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        let mut stmt = db.prepare(&sql)?;
        ensure!(
            stmt.column_count() == columns.len(),
            "unexpected columns: {name}"
        );
        let mut rows = stmt.query([])?;
        let mut written = 0;
        while let Some(row) = rows.next()? {
            let mut key = Vec::new();
            let mut values = Vec::new();
            let mut body: &[u8] = &[];
            for (i, &kind) in columns.iter().enumerate() {
                let value = match (kind, row.get_ref(i)?) {
                    (OptionalText | OptionalInt, ValueRef::Null) => Value::Null,
                    (Text | OptionalText, ValueRef::Text(s)) => {
                        Value::from(std::str::from_utf8(s)?)
                    }
                    (Int | OptionalInt, ValueRef::Integer(n)) => Value::from(n),
                    (Flag, ValueRef::Integer(n @ 0..=1)) => Value::Bool(n == 1),
                    (Blob, ValueRef::Blob(bytes)) => {
                        body = bytes;
                        Value::from(bytes.len())
                    }
                    _ => bail!("invalid storage class or flag: {name} column {}", i + 1),
                };
                if keys.contains(&(i + 1)) {
                    key.push(value);
                } else {
                    values.push(value);
                }
            }
            serde_json::to_writer(&mut out, &(key, values))?;
            out.write_all(b"\n")?;
            out.write_all(body)?;
            written += 1;
        }
        ensure!(written == count, "row count changed: {name}");
    }
    db.commit()?;
    out.flush()?;
    Ok(())
}
