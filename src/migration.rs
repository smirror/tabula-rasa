//! One-shot importer for the private, counted stream from tools/migrate_v2.py.
use crate::{
    Commit, Repo, Tip,
    kv::{self, Db},
    store::{MAX_BYTES, digest},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema: String,
    actor: String,
    delivery: bool,
    epoch: i64,
    bound: i64,
    submission_seq: i64,
    tables: Vec<(String, usize)>,
}

// Key columns, then value columns. s = text, i = nonnegative i64, b = bool,
// x = length followed by raw bytes. Uppercase permits NULL. The ledger must
// precede objects so insertion can never overwrite a sender with NULL.
const TABLES: &[(&str, &str, &str)] = &[
    ("hub_deliveries", "s", "S"),
    ("certified", "s", "siS"),
    ("check_attempts", "s", "i"),
    ("decision_file_v2", "ss", "issis"),
    ("deliveries", "ss", "sb"),
    ("failed_checks", "ss", ""),
    ("hub_attempts", "s", "SIIb"),
    ("hub_candidates", "si", "s"),
    ("hub_decisions", "s", "s"),
    ("hub_failures", "sis", "is"),
    ("hub_leaves", "s", "s"),
    ("hub_owners", "s", "ss"),
    ("hub_policy", "s", "is"),
    ("hub_proofs", "s", "is"),
    ("identity_intents", "s", "s"),
    ("incoming_edits", "s", "x"),
    ("lab_derived", "i", "s"),
    ("lab_mode", "", "s"),
    ("lab_revisions", "i", "sxi"),
    ("objects", "s", "sx"),
    ("operations", "ss", "ss"),
    ("proof_attempts", "s", "SI"),
    ("queue_blocked", "ss", "ss"),
    ("refs", "s", "si"),
    ("remote_pins", "s", "sssi"),
    ("resolutions", "s", "s"),
    ("series_requests", "ss", "ssb"),
    ("submissions", "ss", "sSi"),
];

fn check(columns: &[Value], types: &str) -> Result<()> {
    ensure!(columns.len() == types.len(), "wrong field count");
    for (v, t) in columns.iter().zip(types.bytes()) {
        let valid = match t.to_ascii_lowercase() {
            b's' => v.is_string(),
            b'i' | b'x' => v.as_i64().is_some_and(|n| n >= 0),
            b'b' => v.is_boolean(),
            _ => false,
        };
        ensure!(
            valid || t.is_ascii_uppercase() && v.is_null(),
            "wrong field type"
        );
    }
    Ok(())
}

fn validate_object(kind: &str, data: &[u8]) -> Result<()> {
    fn decode<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<()> {
        serde_json::from_slice::<T>(data)?;
        Ok(())
    }
    match kind {
        "blob" => Ok(()),
        "node" => decode::<crate::tree::Node>(data),
        "commit" => decode::<Commit>(data),
        "rewrite" => decode::<crate::Rewrite>(data),
        "candidate" => decode::<crate::Candidate>(data),
        "verified" => decode::<crate::Verification>(data),
        "conflict" => decode::<crate::resolve::Ticket>(data),
        "hub-conflict-v1" => decode::<(crate::resolve::Ticket, Value)>(data),
        "decision" | "hub-decision-v1" => decode::<(String, crate::tree::Patch)>(data),
        _ => bail!("unknown v2 object kind"),
    }
}

// The importer must replay patch history exactly as Lab::open does, even
// when the optional model-lab feature is disabled.
pub(crate) mod lab {
    use crate::{Id, tree::Patch};
    use anyhow::{Context, Result, ensure};
    use serde::{Deserialize, Serialize};
    use std::collections::{BTreeMap, BTreeSet};

    // A revision number is the durable request key in this single-writer trial.
    // For a merge, the after-images apply to parent 0, never to both parents.
    #[derive(Default, Serialize, Deserialize)]
    pub(crate) struct Revision {
        pub(crate) seq: u64,
        pub(crate) parents: Vec<u64>,
        pub(crate) depth: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(crate) root: Option<Id>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pub(crate) changes: Patch,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pub(crate) needs: BTreeMap<String, u64>,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        pub(crate) frontier: BTreeSet<u64>,
    }

    impl Revision {
        pub(crate) fn check(&self, seq: u64) -> Result<()> {
            ensure!(
                self.seq == seq
                    && self.parents.len() <= 2
                    && self.parents.is_empty() == (seq == 1)
                    && self.parents.iter().all(|p| *p > 0 && *p < seq),
                "invalid lab parent/sequence"
            );
            ensure!(
                self.needs.values().all(|p| *p < seq),
                "invalid lab dependency"
            );
            Ok(())
        }
    }

    // Disposable projection. The causal model does not use physical parent
    // traversal for reads. A revision names a frontier of atomic patches. Each
    // touched path requires its exact last writer (including tombstones).
    #[derive(Default)]
    pub(crate) struct Graph {
        pub(crate) patches: BTreeMap<u64, Revision>,
        #[cfg(feature = "model-lab")]
        pub(crate) bodies: BTreeMap<Id, u64>,
    }
    impl Graph {
        pub(crate) fn closure(&self, seq: u64) -> Result<BTreeSet<u64>> {
            let mut todo: Vec<_> = self
                .patches
                .get(&seq)
                .context("missing version")?
                .frontier
                .iter()
                .copied()
                .collect();
            let mut seen = BTreeSet::new();
            while let Some(i) = todo.pop() {
                if i == 0 || !seen.insert(i) {
                    continue;
                }
                let step = self.patches.get(&i).context("missing patch")?;
                todo.extend(step.needs.values().copied());
            }
            Ok(seen)
        }
        pub(crate) fn dependencies(&self, r: &mut Revision) -> Result<()> {
            let active = if let Some(base) = r.parents.first() {
                r.frontier = self
                    .patches
                    .get(base)
                    .context("missing first parent")?
                    .frontier
                    .clone();
                self.closure(*base)?
            } else {
                BTreeSet::new()
            };
            for p in r.changes.keys() {
                let last = active
                    .iter()
                    .rev()
                    .find(|i| self.patches[i].changes.contains_key(p))
                    .copied()
                    .unwrap_or(0);
                r.needs.insert(p.clone(), last);
                r.frontier.remove(&last);
            }
            r.frontier.insert(r.seq);
            Ok(())
        }
        pub(crate) fn recover(&mut self, r: Revision) -> Result<()> {
            let mut expected = Revision {
                seq: r.seq,
                parents: r.parents.clone(),
                changes: r.changes.clone(),
                ..Default::default()
            };
            self.dependencies(&mut expected)?;
            ensure!(
                r.needs == expected.needs && r.frontier == expected.frontier,
                "damaged dependencies"
            );
            self.patches.insert(r.seq, r);
            Ok(())
        }
    }
}

struct Stream<R> {
    reader: R,
    checksum: Sha256,
    batch_bytes: usize,
}

impl<R: BufRead> Stream<R> {
    fn line<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        let mut buf = Vec::new();
        self.reader.read_until(b'\n', &mut buf)?;
        ensure!(buf.last() == Some(&b'\n'), "truncated v2 stream");
        self.batch_bytes += buf.len();
        self.checksum.update(&buf);
        Ok(serde_json::from_slice(&buf)?)
    }

    fn body(&mut self, size: &Value) -> Result<Vec<u8>> {
        let size = usize::try_from(size.as_u64().context("missing size")?)?;
        ensure!(size <= 1_000_000_000, "oversize v2 blob");
        let mut body = vec![0; size];
        self.reader.read_exact(&mut body)?;
        self.batch_bytes += size;
        self.checksum.update(&body);
        Ok(body)
    }

    fn finish(mut self) -> Result<()> {
        let mut trailer = [0; 65];
        self.reader.read_exact(&mut trailer)?;
        ensure!(
            trailer.as_slice() == format!("{:x}\n", self.checksum.finalize()).as_bytes()
                && self.reader.fill_buf()?.is_empty(),
            "invalid v2 checksum or trailing data"
        );
        Ok(())
    }
}

// Retain keys and expected value digests, not all payloads or a second database.
// For objects the source ID itself is the digest of kind + NUL + bytes.
struct Expected {
    table: &'static str,
    key: Vec<String>,
    hash: [u8; 32],
}

fn fingerprint(value: &Value) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, value)?;
    Ok(hash.finalize().into())
}

#[derive(Default)]
struct Import {
    rows: Vec<Expected>,
    lab_count: u64,
    lab_mode: Option<String>,
    patches: BTreeMap<u64, lab::Revision>,
    rewrites: usize,
    submissions: BTreeSet<i64>,
    failures: BTreeMap<String, BTreeSet<String>>,
}

impl Import {
    fn row(
        &mut self,
        db: &Db,
        stream: &mut Stream<impl BufRead>,
        (table, keys, types): (&'static str, &str, &str),
        header: &Header,
    ) -> Result<()> {
        let (key, mut values): (Vec<Value>, Vec<Value>) = stream.line()?;
        check(&key, keys)?;
        check(&values, types)?;
        // Unique integer keys in 1..=count imply continuity without imposing
        // a row order. Derived anchors may be sparse, but never orphaned.
        if matches!(table, "lab_derived" | "lab_revisions") {
            ensure!(
                (1..=self.lab_count).contains(&key[0].as_u64().unwrap()),
                "invalid lab sequence"
            );
        }
        let key: Vec<String> = key
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                n => n.to_string(),
            })
            .collect();
        let parts: Vec<_> = key.iter().map(String::as_str).collect();
        fn text(v: &Value) -> &str {
            v.as_str().expect("checked text column")
        }
        match table {
            "failed_checks" => {
                // b9f5377 keyed each independent failure by (candidate, inputs).
                serde_json::from_str::<Vec<String>>(&key[1])?;
                ensure!(
                    self.failures
                        .entry(key[0].clone())
                        .or_default()
                        .insert(key[1].clone()),
                    "duplicate failure scope"
                );
                return Ok(());
            }
            "objects" => {
                let kind = text(&values[0]);
                ensure!(
                    values[1].as_u64().unwrap() <= MAX_BYTES as u64,
                    "oversize object"
                );
                let data = stream.body(&values[1])?;
                ensure!(digest(kind, &data) == key[0], "wrong object digest");
                validate_object(kind, &data)?;
                if kind == "rewrite" {
                    self.rewrites += 1;
                }
                if kind == "commit" && header.delivery {
                    ensure!(
                        db.contains("hub_deliveries", &parts)?,
                        "missing delivery record"
                    );
                }
                ensure!(db.insert_object(&key[0], kind, &data)?, "duplicate object");
                self.rows.push(Expected {
                    table,
                    key,
                    hash: [0; 32],
                });
                return Ok(());
            }
            "incoming_edits" => {
                let raw = stream.body(&values[0])?;
                ensure!(
                    digest("rewrite", &raw) == key[0],
                    "wrong incoming edit digest"
                );
                values[0] = json!(raw);
            }
            "lab_mode" => {
                let mode = text(&values[0]);
                ensure!(
                    matches!(mode, "tree" | "cp8" | "cp32" | "lazy" | "patch"),
                    "unsupported lab mode"
                );
                self.lab_mode = Some(mode.to_owned());
            }
            "lab_revisions" => {
                let raw = stream.body(&values[1])?;
                ensure!(
                    digest("revision", &raw) == text(&values[0]),
                    "wrong revision digest"
                );
                let revision: lab::Revision = serde_json::from_slice(&raw)?;
                revision.check(key[0].parse()?)?;
                ensure!(
                    revision.depth == values[2].as_u64().unwrap(),
                    "wrong revision depth"
                );
                match self.lab_mode.as_deref().context("missing lab mode")? {
                    "tree" => ensure!(revision.root.is_some(), "missing tree root"),
                    "patch" => {
                        self.patches.insert(revision.seq, revision);
                    }
                    _ => {}
                }
                values[1] = json!(raw);
            }
            "identity_intents" => ensure!(
                digest("rewrite", text(&values[0]).as_bytes()) == key[0],
                "wrong intent digest"
            ),
            "submissions" => {
                let item: crate::Submission = serde_json::from_str(text(&values[0]))?;
                ensure!(item.request == key[1], "wrong submission key");
                if let Some(adopted) = values[1].as_str() {
                    let tip: Tip = serde_json::from_str(adopted)?;
                    ensure!(tip.generation >= 0, "invalid adoption generation");
                }
                let seq = values[2].as_i64().unwrap();
                ensure!(
                    seq > 0 && self.submissions.insert(seq),
                    "invalid submission order"
                );
                if values[1].is_null() {
                    db.insert("pending_submissions", &parts, &seq)?;
                }
            }
            "operations" => {
                let tip: Tip = serde_json::from_str(text(&values[1]))?;
                ensure!(tip.generation >= 0, "invalid receipt generation");
            }
            "certified" => ensure!(
                values[1].as_i64().unwrap() <= header.epoch,
                "future certificate"
            ),
            "decision_file_v2" => {
                let epoch = values[0].as_i64().unwrap();
                let bytes = u32::try_from(values[3].as_u64().unwrap())?;
                let binding = serde_json::to_vec(&(
                    &key[0],
                    &key[1],
                    epoch,
                    text(&values[1]),
                    text(&values[2]),
                    bytes,
                ))?;
                ensure!(
                    epoch <= header.epoch
                        && digest("decision-file-proof-v2", &binding) == text(&values[4]),
                    "invalid decision certificate"
                );
            }
            "proof_attempts" => ensure!(
                values[0].is_null() == values[1].is_null(),
                "partial proof binding"
            ),
            "hub_policy" => {
                ensure!(key[0] == "main" && values[0] != 0, "invalid policy");
                let policy: crate::hub::Policy = serde_json::from_str(text(&values[1]))?;
                policy.validate()?;
                for (principal, member) in policy.members {
                    for leaf in member.leaves {
                        ensure!(
                            db.required::<String>("hub_leaves", &[&leaf])? == principal,
                            "missing or conflicting leaf owner"
                        );
                    }
                }
            }
            _ => {}
        }
        let value = if table == "refs" {
            json!(Tip {
                head: text(&values[0]).to_owned(),
                generation: values[1].as_i64().unwrap()
            })
        } else if values.len() == 1 {
            values.remove(0)
        } else {
            Value::Array(values)
        };
        db.insert(table, &parts, &value)?;
        self.rows.push(Expected {
            table,
            key,
            hash: fingerprint(&value)?,
        });
        Ok(())
    }

    fn verify(self, db: &Db) -> Result<()> {
        let mut pending = 0;
        for Expected { table, key, hash } in self.rows {
            if table == "objects" {
                let (kind, data) = db.object(&key[0])?.context("lost object")?;
                ensure!(digest(&kind, &data) == key[0], "object digest changed");
                if kind == "rewrite" {
                    ensure!(
                        db.required::<bool>("rewrites", &[&key[0]])?,
                        "invalid rewrite index"
                    );
                }
            } else {
                let parts: Vec<_> = key.iter().map(String::as_str).collect();
                let value = db.required::<Value>(table, &parts)?;
                ensure!(fingerprint(&value)? == hash, "{table} changed");
                if table == "submissions" && value[1].is_null() {
                    pending += 1;
                    ensure!(
                        db.required::<i64>("pending_submissions", &parts)?
                            == value[2].as_i64().unwrap(),
                        "wrong pending submission sequence"
                    );
                }
                if table == "refs" {
                    let tip: Tip = serde_json::from_value(value)?;
                    let (kind, _) = db.object(&tip.head)?.context("missing ref head")?;
                    ensure!(kind == "commit", "wrong ref head kind");
                }
            }
        }
        ensure!(
            db.scan::<i64>("pending_submissions", &[])?.len() == pending,
            "pending_submissions count changed"
        );
        for name in ["main", "work"] {
            db.required::<Tip>("refs", &[name])?;
        }
        Ok(())
    }
}

impl Repo {
    /// Import once into a new store. No legacy reader or fallback on normal open.
    pub fn import_v2(reader: impl BufRead, dest: &Path) -> Result<()> {
        let mut stream = Stream {
            reader,
            checksum: Sha256::new(),
            batch_bytes: 0,
        };
        let header: Header = stream.line()?;
        ensure!(
            header.schema == "tabula-v2/b9f5377/1" && header.tables.len() == TABLES.len(),
            "unknown v2 stream"
        );
        ensure!(
            header.actor.len() == 32
                && header
                    .actor
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && header.epoch >= 0
                && header.bound >= 0,
            "invalid v2 metadata"
        );
        let metadata = [
            ("format", json!(3u64)),
            ("actor", json!(header.actor)),
            ("epoch", json!(header.epoch)),
            ("delivery", json!(header.delivery)),
            ("bound", json!(header.bound)),
            ("submission_seq", json!(header.submission_seq)),
        ];
        kv::publish(dest, |path| {
            let db = Db::create(path)?;
            let mut tx = db.transaction()?;
            for (key, value) in &metadata {
                tx.insert("meta", &[key], value)?;
            }
            tx.put("meta", &["bound"], &0i64)?;
            let mut counts = BTreeMap::new();
            for (spec, (name, count)) in TABLES.iter().zip(&header.tables) {
                ensure!(spec.0 == name.as_str(), "unexpected table: {name}");
                ensure!(
                    name != "hub_deliveries" || header.delivery || *count == 0,
                    "unexpected ledger"
                );
                counts.insert(spec.0, *count);
            }
            ensure!(
                counts["lab_mode"] <= 1
                    && (counts["lab_mode"] == 1
                        || (counts["lab_revisions"] == 0 && counts["lab_derived"] == 0)),
                "invalid lab mode count"
            );
            let mut import = Import {
                lab_count: u64::try_from(counts["lab_revisions"])?,
                ..Import::default()
            };
            for (spec, (name, count)) in TABLES.iter().zip(&header.tables) {
                for index in 0..*count {
                    if index % 256 == 0 || stream.batch_bytes >= MAX_BYTES {
                        stream.batch_bytes = 0;
                        tx.commit()?;
                        tx = db.transaction()?;
                    }
                    import
                        .row(&tx, &mut stream, *spec, &header)
                        .with_context(|| format!("importing {name} row {index}"))?;
                }
            }
            stream.finish()?;
            // Neither stream nor decimal key order is necessarily causal order.
            let mut graph = lab::Graph::default();
            for revision in std::mem::take(&mut import.patches).into_values() {
                graph.recover(revision)?;
            }
            drop(graph);
            counts.insert("meta", metadata.len());
            counts.insert("rewrites", import.rewrites);
            counts.insert("failed_checks", import.failures.len());
            for (index, (id, scopes)) in
                std::mem::take(&mut import.failures).into_iter().enumerate()
            {
                if index % 256 == 0 {
                    tx.commit()?;
                    tx = db.transaction()?;
                }
                let value = if scopes.len() == 1 {
                    json!(scopes.first().unwrap())
                } else {
                    json!(scopes)
                };
                tx.insert("failed_checks", &[&id], &value)?;
                import.rows.push(Expected {
                    table: "failed_checks",
                    key: vec![id],
                    hash: fingerprint(&value)?,
                });
            }
            ensure!(
                import.submissions.last().copied().unwrap_or(0) == header.submission_seq,
                "wrong submission sequence"
            );
            ensure!(
                tx.required::<i64>("meta", &["bound"])? <= header.bound,
                "invalid object bound"
            );
            tx.put("meta", &["bound"], &header.bound)?;
            tx.commit()?;
            let state = db.state_digest()?;
            drop(db);
            let db = Db::open(path)?;
            ensure!(db.state_digest()? == state, "state changed after reopen");
            for (key, value) in metadata {
                ensure!(
                    db.required::<Value>("meta", &[key])? == value,
                    "metadata changed: {key}"
                );
            }
            for (table, count) in counts {
                let actual = if table == "objects" {
                    db.object_ids(None)?.len()
                } else {
                    db.scan::<serde::de::IgnoredAny>(table, &[])?.len()
                };
                ensure!(actual == count, "{table} count changed");
            }
            import.verify(&db)
        })
    }
}
