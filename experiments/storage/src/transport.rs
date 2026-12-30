//! One closed-loop TCP session per fresh child; only the metadata codec changes.
use crate::wire;
use anyhow::{Context, Result, ensure};
use buffa::Message;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    thread,
    time::{Duration, Instant},
};

const STEPS: usize = 128;
const FILES: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_META: usize = 64 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Json,
    Buffa,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Query {
    History,
    Partial,
    Diff,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    round: usize,
    mode: Mode,
    query: Query,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
struct Change {
    parents: Vec<String>,
    edits: Vec<Edit>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
struct Edit {
    path: String,
    kind: u32,
    detail: Detail,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
struct Detail {
    before: String,
    after: String,
    #[serde(default)]
    executable: bool,
}

impl Change {
    // Frozen v1 logical fields, not the bytes of either transport.
    fn id(&self) -> String {
        fn text(h: &mut Sha256, s: &str) {
            h.update((s.len() as u64).to_be_bytes());
            h.update(s.as_bytes());
        }
        let mut h = Sha256::new();
        h.update(b"p9-transport-v1\0");
        h.update((self.parents.len() as u64).to_be_bytes());
        for p in &self.parents {
            text(&mut h, p);
        }
        h.update((self.edits.len() as u64).to_be_bytes());
        for e in &self.edits {
            text(&mut h, &e.path);
            h.update(e.kind.to_be_bytes());
            text(&mut h, &e.detail.before);
            text(&mut h, &e.detail.after);
            h.update([u8::from(e.detail.executable)]);
        }
        format!("{:x}", h.finalize())
    }

    fn encode(self, mode: Mode) -> Result<Vec<u8>> {
        if matches!(mode, Mode::Json) {
            return Ok(serde_json::to_vec(&self)?);
        }
        let edits = self
            .edits
            .into_iter()
            .map(|e| wire::Edit {
                path: e.path,
                kind: e.kind,
                detail: wire::Detail {
                    before: e.detail.before,
                    after: e.detail.after,
                    executable: e.detail.executable,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            })
            .collect();
        Ok(wire::Changeset {
            parents: self.parents,
            edits,
            ..Default::default()
        }
        .encode_to_vec())
    }

    fn decode(mode: Mode, bytes: &[u8]) -> Result<Self> {
        if matches!(mode, Mode::Json) {
            return Ok(serde_json::from_slice(bytes)?);
        }
        let c = wire::Changeset::decode_from_slice(bytes)?;
        let mut edits = Vec::with_capacity(c.edits.len());
        for e in c.edits {
            let d = e.detail.into_option().context("missing detail")?;
            edits.push(Edit {
                path: e.path,
                kind: e.kind,
                detail: Detail {
                    before: d.before,
                    after: d.after,
                    executable: d.executable,
                },
            });
        }
        Ok(Self {
            parents: c.parents,
            edits,
        })
    }
}

#[derive(Default)]
struct Store {
    tip: String,
    changes: BTreeMap<String, Change>,
    blobs: BTreeMap<String, Vec<u8>>,
}

fn fixture() -> Store {
    let mut store = Store::default();
    let mut previous = vec![String::new(); FILES];
    for step in 0..STEPS {
        let mut edits = Vec::new();
        for (i, last) in previous.iter_mut().enumerate() {
            let blob = crate::contents(0, step, i as u8);
            let after = format!("{:x}", Sha256::digest(&blob));
            store.blobs.insert(after.clone(), blob);
            edits.push(Edit {
                path: format!("src/pkg{}/file{i:02}.rs", i / 4),
                kind: if step == 0 { 1 } else { 2 },
                detail: Detail {
                    before: std::mem::replace(last, after.clone()),
                    after,
                    executable: (step + i).is_multiple_of(7),
                },
            });
        }
        let parents = if step == 0 { vec![] } else { vec![store.tip] };
        let change = Change { parents, edits };
        store.tip = change.id();
        store.changes.insert(store.tip.clone(), change);
    }
    store
}

fn pair() -> Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let client = TcpStream::connect_timeout(&listener.local_addr()?, TIMEOUT)?;
    listener.set_nonblocking(true)?;
    // On Darwin the connect can complete just before the accept queue is ready.
    let deadline = Instant::now() + TIMEOUT;
    let (server, peer) = loop {
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::yield_now();
            }
            result => break result.context("accept loopback connection")?,
        }
    };
    ensure!(peer == client.local_addr()?);
    for socket in [&server, &client] {
        socket.set_nonblocking(false)?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
    }
    Ok((server, client))
}

fn serve(mut socket: TcpStream, store: &Store, spec: &Spec) -> Result<usize> {
    let mut bytes = 0;
    for _ in 0..STEPS {
        let mut id = [0; 64];
        socket.read_exact(&mut id)?;
        let c = store
            .changes
            .get(std::str::from_utf8(&id)?)
            .context("unknown change")?;
        let edits = match spec.query {
            Query::History => vec![],
            Query::Partial => c
                .edits
                .iter()
                .filter(|e| e.path.starts_with("src/pkg1/"))
                .cloned()
                .collect(),
            Query::Diff => c.edits.clone(),
        };
        let projection = Change {
            parents: c.parents.clone(),
            edits,
        };
        let blobs: Vec<_> = if matches!(spec.query, Query::Partial) {
            projection
                .edits
                .iter()
                .map(|e| &store.blobs[&e.detail.after])
                .collect()
        } else {
            vec![]
        };
        let meta = projection.encode(spec.mode)?;
        ensure!(meta.len() <= MAX_META);
        let mut response = (meta.len() as u32).to_be_bytes().to_vec();
        response.extend(meta);
        for blob in blobs {
            response.extend_from_slice(blob);
        }
        socket.write_all(&response)?;
        bytes += response.len();
    }
    Ok(bytes)
}

fn traverse(mut socket: TcpStream, store: &Store, spec: &Spec) -> Result<usize> {
    let mut next = Some(store.tip.clone());
    let mut bytes = 0;
    for _ in 0..STEPS {
        let id = next.context("short history")?;
        let full = &store.changes[&id];
        socket.write_all(id.as_bytes())?;
        let mut size = [0; 4];
        socket.read_exact(&mut size)?;
        let len = u32::from_be_bytes(size) as usize;
        ensure!(len <= MAX_META);
        let mut meta = vec![0; len];
        socket.read_exact(&mut meta)?;
        bytes += 4 + len;
        let got = Change::decode(spec.mode, &meta)?;
        ensure!(got.parents == full.parents);
        match spec.query {
            Query::History => ensure!(got.edits.is_empty()),
            Query::Partial => {
                ensure!(got.edits.as_slice() == &full.edits[4..8]);
                for edit in &got.edits {
                    let mut blob = [0; 4096];
                    socket.read_exact(&mut blob)?;
                    ensure!(blob.as_slice() == store.blobs[&edit.detail.after].as_slice());
                    bytes += blob.len();
                }
            }
            Query::Diff => ensure!(got == *full && got.id() == id),
        }
        next = got.parents.into_iter().next();
    }
    ensure!(next.is_none());
    Ok(bytes)
}

fn usage() -> Result<(i128, i64)> {
    let mut r = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage initializes the writable rusage on success only.
    let r = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, r.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        r.assume_init()
    };
    let us = |t: libc::timeval| i128::from(t.tv_sec) * 1_000_000 + i128::from(t.tv_usec);
    let scale = if cfg!(target_os = "macos") { 1 } else { 1024 };
    Ok((us(r.ru_utime) + us(r.ru_stime), r.ru_maxrss * scale))
}

fn exchange(server: TcpStream, client: TcpStream, store: &Store, spec: &Spec) -> Result<usize> {
    thread::scope(|s| -> Result<usize> {
        let job = s.spawn(|| serve(server, store, spec));
        let received = traverse(client, store, spec)?;
        ensure!(job.join().expect("server panic")? == received);
        Ok(received)
    })
}

pub fn cell(spec: &str) -> Result<()> {
    let spec: Spec = serde_json::from_str(spec)?;
    ensure!((1..=3).contains(&spec.round));
    let store = fixture();
    let (server, client) = pair()?;
    let (cpu, _) = usage()?;
    let start = Instant::now();
    let response = exchange(server, client, &store, &spec)?;
    let elapsed = start.elapsed();
    let (end_cpu, peak) = usage()?;
    let request = STEPS * 64;
    println!(
        "{}",
        json!({"round":spec.round,"mode":spec.mode,"query":spec.query,
        "tip_id":store.tip,"requests":STEPS,"total_ns":elapsed.as_nanos(),
        "request_bytes":request,"response_bytes":response,"bytes_transmitted":request+response,
        "cpu_us":end_cpu-cpu,"peak_rss_bytes":peak,"verified":true})
    );
    Ok(())
}

pub fn run() -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut modes = [Mode::Json, Mode::Buffa];
    for round in 1..=3 {
        for query in [Query::History, Query::Partial, Query::Diff] {
            for mode in modes {
                let spec = serde_json::to_string(&Spec { round, mode, query })?;
                let status = Command::new(&exe)
                    .arg("--transport-cell")
                    .arg(&spec)
                    .status()?;
                ensure!(status.success(), "failed transport cell {spec}");
            }
            modes.rotate_left(1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_detail_defaults_and_future_metadata_do_not_change_v1_identity() -> Result<()> {
        let old_json =
            br#"{"parents":[],"edits":[{"path":"a","kind":1,"detail":{"before":"","after":"b"}}]}"#;
        // Changeset.edits[0] = {path: "a", kind: 1, detail: {after: "b"}}.
        let old_proto = b"\x12\x0a\x0a\x01a\x10\x01\x1a\x03\x12\x01b";
        let expected = Change::decode(Mode::Json, old_json)?;
        assert!(!expected.edits[0].detail.executable);
        assert_eq!(Change::decode(Mode::Buffa, old_proto)?, expected);
        let mut future = serde_json::to_value(&expected)?;
        future["hint"] = json!(42);
        let mut extended = old_proto.to_vec();
        extended.extend([0x18, 42]); // new optional Changeset field 3
        for (mode, bytes) in [
            (Mode::Json, serde_json::to_vec(&future)?),
            (Mode::Buffa, extended),
        ] {
            let got = Change::decode(mode, &bytes)?;
            assert_eq!(got, expected);
            assert_eq!(got.id(), expected.id());
            let mut changed = got;
            changed.edits[0].detail.executable = true;
            assert_ne!(changed.id(), expected.id());
            let encoded = changed.clone().encode(mode)?;
            assert_eq!(Change::decode(mode, &encoded)?, changed);
        }
        Ok(())
    }

    #[test]
    fn existing_object_ids_survive_both_wire_envelopes() -> Result<()> {
        // Keep the authoritative encoded body, not a re-encoded projection.
        let trace = crate::trace::Trace::generate_k(12, 1, 2, 2)?;
        for mode in [Mode::Json, Mode::Buffa] {
            let (mut tx, mut rx) = pair()?;
            for (key, value) in &trace.changes[0][1].objects {
                let bytes = match mode {
                    Mode::Json => serde_json::to_vec(&(key, value))?,
                    Mode::Buffa => wire::Row {
                        key: key.clone(),
                        value: value.clone(),
                        ..Default::default()
                    }
                    .encode_to_vec(),
                };
                ensure!(bytes.len() < MAX_META);
                tx.write_all(&bytes)?;
                let mut data = vec![0; bytes.len()];
                rx.read_exact(&mut data)?;
                let (got, body): (String, Vec<u8>) = match mode {
                    Mode::Json => serde_json::from_slice(&data)?,
                    Mode::Buffa => {
                        let row = wire::Row::decode_from_slice(&data)?;
                        (row.key, row.value)
                    }
                };
                let (kind, id) = got.split_once('/').context("missing object type")?;
                let digest = Sha256::new()
                    .chain_update(kind)
                    .chain_update([0])
                    .chain_update(&body)
                    .finalize();
                ensure!(format!("{digest:x}") == id && &got == key && &body == value);
            }
        }
        Ok(())
    }

    #[test]
    fn projections_over_loopback() -> Result<()> {
        let store = fixture();
        for query in [Query::History, Query::Partial, Query::Diff] {
            for mode in [Mode::Json, Mode::Buffa] {
                let spec = Spec {
                    round: 1,
                    mode,
                    query,
                };
                let (server, client) = pair()?;
                exchange(server, client, &store, &spec)?;
            }
        }
        Ok(())
    }
}
