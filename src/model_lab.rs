//! Isolated P15.5 representation trial. Not a store format or a migration
//! tool. Single writer per synthetic DB. Inputs are confirmed after-images;
//! the admission/ACL/working-file layer is outside ALL four measurements.
mod log;
#[cfg(test)]
mod tests;
use crate::{
    File, Id, Repo,
    store::{BLOB, NODE, digest},
    tree::{Index, Patch},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub file_id: u64,
    pub body: String,
    pub executable: bool,
}
pub type State = BTreeMap<String, Entry>;
pub type Delta = BTreeMap<String, Option<Entry>>;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Mode {
    Tree,
    Checkpoint(u64),
    Lazy,
    Patch,
    Append,
}
impl Mode {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "tree" => Self::Tree,
            "cp8" => Self::Checkpoint(8),
            "cp32" => Self::Checkpoint(32),
            "lazy" => Self::Lazy,
            "patch" => Self::Patch,
            "append" => Self::Append,
            _ => bail!("unknown model"),
        })
    }
    fn causal(self) -> bool {
        matches!(self, Self::Patch | Self::Append)
    }
}

// A revision number is the durable request key in this single-writer trial.
// For a merge, the after-images apply to parent 0, never to both parents.
#[derive(Default, Serialize, Deserialize)]
struct Revision {
    seq: u64,
    parents: Vec<u64>,
    depth: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<Id>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    changes: Patch,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    needs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    frontier: BTreeSet<u64>,
}

impl Revision {
    fn check(&self, seq: u64) -> Result<()> {
        ensure!(
            self.seq == seq
                && self.parents.len() <= 2
                && self.parents.is_empty() == (seq == 1)
                && self.parents.iter().all(|p| *p > 0 && *p < seq),
            "invalid parent/sequence"
        );
        ensure!(
            self.needs.values().all(|p| *p < seq),
            "dependency is not prior"
        );
        Ok(())
    }
}

// Disposable projection. The causal model does not use physical parent
// traversal for reads. A revision names a frontier of atomic patches. Each
// touched path requires its exact last writer (including tombstones).
#[derive(Default)]
struct Graph {
    patches: BTreeMap<u64, Revision>,
    bodies: BTreeMap<Id, u64>,
}
impl Graph {
    fn closure(&self, seq: u64) -> Result<BTreeSet<u64>> {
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
    fn dependencies(&self, r: &mut Revision) -> Result<()> {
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
    fn recover(&mut self, r: Revision) -> Result<()> {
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
    fn project(&self, order: impl IntoIterator<Item = u64>) -> Result<Index> {
        let mut state = Index::new();
        let mut last = BTreeMap::new();
        for i in order {
            let patch = self.patches.get(&i).context("unknown patch")?;
            for (p, dep) in &patch.needs {
                ensure!(
                    last.get(p).copied().unwrap_or(0) == *dep,
                    "out of order or conflicting patches"
                );
                last.insert(p, i);
            }
            for (p, f) in &patch.changes {
                if let Some(f) = f {
                    state.insert(p.clone(), f.clone());
                } else {
                    state.remove(p);
                }
            }
        }
        Ok(state)
    }
}

#[derive(Serialize, Deserialize)]
struct Packet {
    frame: Revision,
    bodies: BTreeMap<Id, String>,
}

enum Storage {
    Sql(Box<Repo>),
    Log(log::Log),
}

pub struct Lab {
    mode: Mode,
    store: Storage,
    last: u64,
    graph: Graph,
}

fn frame(r: &Repo, n: u64) -> Result<Revision> {
    let (hash, body): (String, Vec<u8>) =
        r.db.prepare_cached("SELECT hash,body FROM lab_revisions WHERE seq=?")?
            .query_row([i64::try_from(n)?], |row| Ok((row.get(0)?, row.get(1)?)))?;
    ensure!(digest("revision", &body) == hash, "damaged revision");
    let rev: Revision = serde_json::from_slice(&body)?;
    rev.check(n)?;
    Ok(rev)
}
fn anchor(r: &Repo, n: u64) -> Result<Option<String>> {
    Ok(r.db
        .prepare_cached("SELECT root FROM lab_derived WHERE seq=?")?
        .query_row([i64::try_from(n)?], |row| row.get(0))
        .optional()?)
}

// Fold newest to oldest. A tombstone is an answer, never a miss. Stop at
// the closest materialized root, not a whole-history replay on the client.
fn fold(r: &Repo, mut n: u64) -> Result<(String, Patch)> {
    let mut patch = Patch::new();
    while n != 0 {
        if let Some(root) = anchor(r, n)? {
            return Ok((root, patch));
        }
        let rev = frame(r, n)?;
        for (p, f) in rev.changes {
            patch.entry(p).or_insert(f);
        }
        n = rev.parents.first().copied().unwrap_or(0);
    }
    Ok((r.commit(&r.tip("main")?.head)?.snapshot, patch))
}
fn materialize(r: &Repo, n: u64) -> Result<String> {
    if let Some(root) = anchor(r, n)? {
        return Ok(root);
    }
    let (root, patch) = fold(r, n)?;
    let root = r.patch(&root, &patch)?;
    r.db.execute(
        "INSERT INTO lab_derived VALUES(?,?)",
        params![i64::try_from(n)?, root],
    )?;
    Ok(root)
}
fn tree_index(r: &Repo, root: String) -> Result<Index> {
    let mut out = Index::new();
    let mut todo = vec![(String::new(), root)];
    while let Some((p, id)) = todo.pop() {
        let node = r.node(&id)?;
        node.validate_at(&p)?;
        if let Some(f) = node.file {
            out.insert(p.clone(), f);
        }
        for (edge, child) in node.children {
            todo.push((format!("{p}{}", char::from(edge)), child));
        }
    }
    Ok(out)
}

impl Lab {
    pub fn create(path: &Path, mode: &str) -> Result<Self> {
        let kind = Mode::parse(mode)?;
        let store = if kind == Mode::Append {
            Storage::Log(log::Log::create(path)?)
        } else {
            let r = Repo::init(path)?;
            r.db.execute_batch("CREATE TABLE lab_mode(mode TEXT PRIMARY KEY);
                CREATE TABLE lab_revisions(seq INTEGER PRIMARY KEY,hash TEXT NOT NULL,body BLOB NOT NULL,depth INTEGER NOT NULL);
                CREATE TABLE lab_derived(seq INTEGER PRIMARY KEY,root TEXT NOT NULL);")?;
            r.db.execute("INSERT INTO lab_mode VALUES(?)", [mode])?;
            Storage::Sql(Box::new(r))
        };
        Ok(Self {
            mode: kind,
            store,
            last: 0,
            graph: Graph::default(),
        })
    }
    pub fn open(path: &Path, mode: &str) -> Result<Self> {
        let kind = Mode::parse(mode)?;
        let (store, last) = if kind == Mode::Append {
            let log = log::Log::open(path)?;
            let count = log.len();
            (Storage::Log(log), count)
        } else {
            let r = Repo::open(path)?;
            let saved: String =
                r.db.query_row("SELECT mode FROM lab_mode", [], |row| row.get(0))?;
            ensure!(saved == mode, "model mismatch");
            let n: i64 = r.db.query_row(
                "SELECT coalesce(max(seq),0) FROM lab_revisions",
                [],
                |row| row.get(0),
            )?;
            (Storage::Sql(Box::new(r)), n as u64)
        };
        let mut lab = Self {
            mode: kind,
            store,
            last,
            graph: Graph::default(),
        };
        if kind.causal() {
            lab.recover()?;
        }
        Ok(lab)
    }
    fn recover(&mut self) -> Result<()> {
        let mut graph = Graph::default();
        for n in 1..=self.last {
            let rev = match &mut self.store {
                Storage::Sql(r) => frame(r, n)?,
                Storage::Log(log) => {
                    let packet: Packet = serde_json::from_slice(&log.get(n)?)?;
                    for (id, raw) in packet.bodies {
                        ensure!(digest(BLOB, raw.as_bytes()) == id, "wrong log body");
                        graph.bodies.insert(id, n);
                    }
                    packet.frame.check(n)?;
                    packet.frame
                }
            };
            graph.recover(rev)?;
        }
        self.graph = graph;
        Ok(())
    }
    pub fn record(&mut self, parents: &[u64], delta: &Delta) -> Result<u64> {
        let n = self.last + 1;
        let mut rev = Revision {
            seq: n,
            parents: parents.to_vec(),
            ..Default::default()
        };
        rev.check(n)?;
        let mut bodies = BTreeMap::new();
        for (p, change) in delta {
            crate::check_path(p)?;
            let item = if let Some(f) = change {
                // The trial supplies identical stable creation labels to all
                // models; retrieving one does not require a full history walk.
                let raw = serde_json::to_string(&(f.file_id, &f.body))?;
                let data = digest(BLOB, raw.as_bytes());
                bodies.insert(data.clone(), raw);
                Some(File {
                    data,
                    executable: f.executable,
                })
            } else {
                None
            };
            rev.changes.insert(p.clone(), item);
        }
        if self.mode.causal() {
            self.graph.dependencies(&mut rev)?;
        }
        match &mut self.store {
            Storage::Log(log) => {
                bodies.retain(|id, _| !self.graph.bodies.contains_key(id));
                let packet = Packet { frame: rev, bodies };
                ensure!(
                    log.append(&serde_json::to_vec(&packet)?)? == n,
                    "sequence mismatch"
                );
                for id in packet.bodies.into_keys() {
                    self.graph.bodies.insert(id, n);
                }
                rev = packet.frame;
            }
            Storage::Sql(r) => {
                let tx = r.write()?;
                for (id, data) in bodies {
                    ensure!(r.put(BLOB, data.as_bytes())? == id, "invalid blob");
                }
                if self.mode == Mode::Tree {
                    let root = if let Some(p) = parents.first() {
                        frame(r, *p)?.root.context("missing root")?
                    } else {
                        r.commit(&r.tip("main")?.head)?.snapshot
                    };
                    rev.root = Some(r.patch(&root, &rev.changes)?);
                    rev.changes.clear();
                } else if matches!(self.mode, Mode::Checkpoint(_))
                    && let Some(p) = parents.first()
                {
                    let prior: i64 = r.db.query_row(
                        "SELECT depth FROM lab_revisions WHERE seq=?",
                        [i64::try_from(*p)?],
                        |row| row.get(0),
                    )?;
                    rev.depth = u64::try_from(prior)? + 1;
                }
                let bytes = serde_json::to_vec(&rev)?;
                r.db.execute(
                    "INSERT INTO lab_revisions VALUES(?,?,?,?)",
                    params![
                        i64::try_from(n)?,
                        digest("revision", &bytes),
                        bytes,
                        i64::try_from(rev.depth)?
                    ],
                )?;
                if let Mode::Checkpoint(k) = self.mode
                    && rev.depth.is_multiple_of(k)
                {
                    materialize(r, n)?;
                }
                tx.commit()?;
            }
        }
        if self.mode.causal() {
            self.graph.patches.insert(n, rev);
        }
        self.last = n;
        Ok(n)
    }
    pub fn parents(&mut self, n: u64) -> Result<Vec<u64>> {
        if let Some(rev) = self.graph.patches.get(&n) {
            return Ok(rev.parents.clone());
        }
        let Storage::Sql(r) = &self.store else {
            bail!("missing revision")
        };
        Ok(frame(r, n)?.parents)
    }
    fn entries(&mut self, idx: Index) -> Result<State> {
        let mut out = State::new();
        let mut packets = BTreeMap::new();
        for (p, f) in idx {
            let raw = match &mut self.store {
                Storage::Sql(r) => r.get(BLOB, &f.data)?,
                Storage::Log(log) => {
                    let n = *self.graph.bodies.get(&f.data).context("missing blob")?;
                    if let std::collections::btree_map::Entry::Vacant(v) = packets.entry(n) {
                        v.insert(serde_json::from_slice::<Packet>(&log.get(n)?)?.bodies);
                    }
                    packets[&n]
                        .get(&f.data)
                        .context("unindexed log body")?
                        .as_bytes()
                        .to_vec()
                }
            };
            let (file_id, body) = serde_json::from_slice(&raw)?;
            out.insert(
                p,
                Entry {
                    file_id,
                    body,
                    executable: f.executable,
                },
            );
        }
        Ok(out)
    }
    fn tree_view(&self, n: u64) -> Result<(String, Patch)> {
        let Storage::Sql(r) = &self.store else {
            bail!("not a tree view")
        };
        let root = match self.mode {
            Mode::Tree => frame(r, n)?.root.context("missing root")?,
            Mode::Lazy => {
                if let Some(id) = anchor(r, n)? {
                    id
                } else {
                    let tx = r.write()?;
                    let id = materialize(r, n)?;
                    tx.commit()?;
                    id
                }
            }
            Mode::Checkpoint(_) => return fold(r, n),
            _ => bail!("not a tree view"),
        };
        Ok((root, Patch::new()))
    }
    pub fn select(&mut self, n: u64, paths: &[String]) -> Result<Delta> {
        ensure!((1..=self.last).contains(&n), "missing version");
        for p in paths {
            crate::check_path(p)?;
        }
        let mut idx = Index::new();
        if self.mode.causal() {
            let active = self.graph.closure(n)?;
            for p in paths {
                if let Some(Some(f)) = active
                    .iter()
                    .rev()
                    .find_map(|i| self.graph.patches[i].changes.get(p))
                {
                    idx.insert(p.clone(), f.clone());
                }
            }
        } else {
            let (root, patch) = self.tree_view(n)?;
            let Storage::Sql(r) = &self.store else {
                unreachable!()
            };
            for p in paths {
                let entry = match patch.get(p) {
                    Some(f) => f.clone(),
                    None => r.entry_at(&root, p)?,
                };
                if let Some(f) = entry {
                    idx.insert(p.clone(), f);
                }
            }
        }
        let selected = self.entries(idx)?;
        Ok(paths
            .iter()
            .map(|p| (p.clone(), selected.get(p).cloned()))
            .collect())
    }
    pub fn snapshot(&mut self, n: u64) -> Result<State> {
        ensure!((1..=self.last).contains(&n), "missing version");
        let idx = if self.mode.causal() {
            self.graph.project(self.graph.closure(n)?)?
        } else {
            let (root, patch) = self.tree_view(n)?;
            let Storage::Sql(r) = &self.store else {
                unreachable!()
            };
            let mut state = tree_index(r, root)?;
            for (p, f) in patch {
                if let Some(f) = f {
                    state.insert(p, f);
                } else {
                    state.remove(&p);
                }
            }
            state
        };
        self.entries(idx)
    }
    pub fn rebuild(&mut self, n: u64) -> Result<()> {
        ensure!((1..=self.last).contains(&n), "missing version");
        if self.mode.causal() {
            return self.recover();
        }
        let Storage::Sql(r) = &self.store else {
            unreachable!()
        };
        let tx = r.write()?;
        // Tree nodes are authoritative for Tree, disposable for CP and Lazy.
        if self.mode == Mode::Tree {
            r.db.execute_batch("REINDEX objects")?;
        } else {
            let seed = r.commit(&r.tip("main")?.head)?.snapshot;
            r.db.execute("DELETE FROM lab_derived", [])?;
            r.db.execute(
                "DELETE FROM objects WHERE kind=? AND id!=?",
                params![NODE, seed],
            )?;
            if let Mode::Checkpoint(k) = self.mode {
                for i in 1..=self.last {
                    if frame(r, i)?.depth.is_multiple_of(k) {
                        materialize(r, i)?;
                    }
                }
            } else {
                materialize(r, n)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn take_io(&mut self) -> [u64; 5] {
        match &mut self.store {
            Storage::Sql(_) => [0; 5],
            Storage::Log(log) => log.take_io(),
        }
    }
}
