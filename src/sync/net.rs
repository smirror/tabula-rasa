//! One authenticated RPC per TLS connection. The CA validates chains and
//! names; the server either pins one peer or looks up the authenticated
//! leaf in local hub policy. Clients always pin the server leaf.
#[cfg(test)]
mod deadline;
mod service;
use super::{
    Header, MAX_TRANSFER,
    series::{Delivery, Series},
};
use crate::{
    Commit, ErrorCode, Id, Repo, Retirement, Submission, SubmissionStatus,
    error::failure,
    hub::Session,
    queue::Authority,
    store::{BLOB, COMMIT, MAX_BYTES, NODE, digest},
    tree::Node,
};
use anyhow::{Context, Result, ensure};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    server::WebPkiClientVerifier,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(30);
const PROTOCOL: &[u8] = b"tabula/1";
const CONTROL: usize = 65536;
const HUB_REPLY: usize = 8 * 1024 * 1024;

pub struct Credentials {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub peer: PathBuf,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, clap::Subcommand)]
#[serde(deny_unknown_fields)]
pub enum Remote {
    /// Fetch only the metadata proving a file identity.
    Identity { head: Id, path: String },
    /// Fetch selected path proofs and bodies only.
    Fetch {
        head: Id,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Receive full history, resuming by verified object address.
    Pull {
        head: Id,
        request: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Transfer sparse work after a shared base, without submission.
    Push {
        base: Id,
        head: Id,
        request: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Queue a received version; separate from push and adoption.
    Submit {
        target: String,
        head: Id,
        request: String,
    },
    /// Withdraw an unpublished submission.
    Withdraw { target: String, request: String },
    /// Retire the old receipt and queue a new version atomically.
    Replace {
        target: String,
        request: String,
        new_request: String,
        head: Id,
    },
    /// Queue the inverse of an adopted submission for normal review.
    Revert {
        target: String,
        request: String,
        new_request: String,
    },
    /// Query a receipt, including withdrawal or replacement.
    Receipt { target: String, request: String },
    // The CLI parses a typed hub::Call instead of accepting arbitrary JSON.
    #[command(skip)]
    Hub { call: Value },
}

#[derive(Serialize, Deserialize)]
enum HubReply {
    Success(Value),
    Need(crate::gap::Need),
    RevertConflict(crate::revert::Conflict),
    Refused,
}

// Preserve the existing success frame. Only the new revert action can
// return evidence, after echoing the exact action like a normal receipt.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ReceiptReply {
    Conflict {
        revert_conflict: crate::revert::Conflict,
    },
    Status(Option<SubmissionStatus>),
}

#[derive(Serialize, Deserialize)]
pub struct Exchange {
    pub sent: u64,
    pub received: u64,
    pub result: Value,
}

struct Meter {
    stream: TcpStream,
    deadline: Option<Instant>,
    sent: u64,
    received: u64,
}
impl Meter {
    fn new(stream: TcpStream) -> Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        Ok(Self {
            stream,
            deadline: None,
            sent: 0,
            received: 0,
        })
    }

    // In addition to socket timeouts, bound slow trickles on hub workers.
    fn check_deadline(&self) -> std::io::Result<()> {
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}
impl Read for Meter {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.check_deadline()?;
        let n = self.stream.read(b)?;
        self.received += n as u64;
        Ok(n)
    }
}
impl Write for Meter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.check_deadline()?;
        let n = self.stream.write(b)?;
        self.sent += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

struct Identity {
    roots: RootCertStore,
    cert: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}
impl Credentials {
    /// P13 peer ID of the first certificate in a PEM chain.
    pub fn fingerprint(path: &Path) -> Result<String> {
        Ok(digest(
            "peer",
            CertificateDer::from_pem_file(path)?.as_ref(),
        ))
    }

    fn load(&self) -> Result<Identity> {
        let meta = self.key.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o077 == 0,
            "private key must be owner-only"
        );
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(&self.ca)?)?;
        let cert = CertificateDer::pem_file_iter(&self.cert)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Identity {
            roots,
            cert,
            key: PrivateKeyDer::from_pem_file(&self.key)?,
        })
    }

    fn server_config(&self) -> Result<ServerConfig> {
        let Identity { roots, cert, key } = self.load()?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(cert, key)?;
        config.alpn_protocols = vec![PROTOCOL.to_vec()];
        Ok(config)
    }
}
fn check_protocol(alpn: Option<&[u8]>) -> Result<()> {
    ensure!(
        alpn == Some(PROTOCOL),
        failure(ErrorCode::UnsupportedFormat, "unrecognized repository peer")
    );
    Ok(())
}

#[test]
fn compatibility_requires_exact_repository_protocol() -> Result<()> {
    check_protocol(Some(b"tabula/1"))?;
    for protocol in [None, Some(b"tabula/2".as_slice()), Some(b"tabula/10")] {
        let error = check_protocol(protocol).unwrap_err();
        assert_eq!(crate::classify_error(&error), ErrorCode::UnsupportedFormat);
    }
    Ok(())
}

fn leaf(state: &rustls::CommonState) -> Result<&CertificateDer<'static>> {
    ensure!(!state.is_handshaking(), "unrecognized repository peer");
    check_protocol(state.alpn_protocol())?;
    state
        .peer_certificates()
        .and_then(|chain| chain.first())
        .context("unrecognized repository peer")
}
fn authenticate(state: &rustls::CommonState, pin: &CertificateDer<'_>) -> Result<()> {
    ensure!(leaf(state)? == pin, "unrecognized repository peer");
    Ok(())
}

// Synthetic trials compare the complete application frame stream, including
// duplicates, before parsing or inserting any object. Never print payloads.
#[cfg(feature = "hub-trials")]
fn trial_frame(direction: &str, b: &[u8]) {
    if std::env::var_os("TABULA_TRIAL_FRAMES").is_some() {
        eprintln!(
            "trial-frame {direction} {} {}",
            b.len(),
            digest("trial-frame", b)
        );
    }
}

fn send(io: &mut impl Write, b: &[u8]) -> Result<()> {
    ensure!(b.len() <= MAX_BYTES, "oversize message");
    #[cfg(feature = "hub-trials")]
    trial_frame("send", b);
    io.write_all(&(b.len() as u32).to_be_bytes())?;
    io.write_all(b)?;
    io.flush()?;
    Ok(())
}
fn recv(io: &mut impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut size = [0; 4];
    io.read_exact(&mut size)?;
    let n = u32::from_be_bytes(size) as usize;
    ensure!(n <= limit, "oversize message");
    let mut b = vec![0; n];
    io.read_exact(&mut b)?;
    #[cfg(feature = "hub-trials")]
    trial_frame("recv", &b);
    Ok(b)
}
fn put(io: &mut impl Write, msg: &impl Serialize) -> Result<()> {
    send(io, &serde_json::to_vec(msg)?)
}
fn take<T: DeserializeOwned>(io: &mut impl Read, limit: usize) -> Result<T> {
    Ok(serde_json::from_slice(&recv(io, limit)?)?)
}
fn need(io: &mut (impl Read + Write), id: &str) -> Result<Vec<u8>> {
    send(io, id.as_bytes())?;
    recv(io, MAX_BYTES)
}

// Allow the receiver to skip all locally verified frames. Requests must
// belong to this specific transfer, not arbitrary objects in the sender DB.
fn supply(
    repo: &Repo,
    io: &mut (impl Read + Write),
    mut allowed: BTreeMap<&str, &str>,
    push_base: Option<&str>,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    let mut bytes = 0;
    loop {
        let id = recv(io, if push_base.is_some() { 2048 } else { 64 })?;
        if id.len() > 64 {
            let HubReply::Need(need) = serde_json::from_slice(&id)? else {
                anyhow::bail!("invalid request frame")
            };
            ensure!(push_base == Some(&need.boundary), "unrelated base response");
            return Err(need.into());
        }
        if id.is_empty() {
            return Ok(());
        }
        let id = std::str::from_utf8(&id)?;
        let kind = allowed
            .remove(id)
            .context("unrequested or repeated frame")?;
        let b = repo.get(kind, id)?;
        bytes += b.len() as u64;
        ensure!(bytes <= MAX_TRANSFER, "transfer too large");
        check()?;
        send(io, &b)?;
    }
}

// Walk both ends in the same order. The receiver determines every expected
// address from the pinned head, including absence proofs. Buffer only the
// selected set so neither end holds a write lock during network reads.
type Selection = BTreeMap<Id, (&'static str, Vec<u8>)>;
// Before the first frame of a read, a reserved length distinguishes a
// bounded diagnostic from arbitrary bytes (including JSON-looking blobs).
// Successful transfers keep the old wire format, including pull's magic.
const READ_GAP: [u8; 4] = u32::MAX.to_be_bytes();
fn read_start<'a>(
    io: &'a mut impl Read,
    op: &str,
    head: &str,
    paths: &[String],
) -> Result<impl Read + 'a> {
    let mut first = [0; 4];
    io.read_exact(&mut first)?;
    if first == READ_GAP {
        let need: crate::gap::Need = take(io, 2048)?;
        ensure!(
            need.matches_read(op, head, paths),
            "unrelated read diagnostic"
        );
        return Err(need.into());
    }
    Ok(std::io::Cursor::new(first).chain(io))
}

#[test]
fn read_gap_is_bound_to_the_requested_operation_and_selection() {
    let head = "a".repeat(64);
    let other = "b".repeat(64);
    let paths = vec!["dir/doc".to_owned()];
    for (op, kind, version, prefix, ok) in [
        ("fetch", "node", &head, "dir/", true),
        ("fetch", "node", &head, "other", false),
        ("fetch", "blob", &head, "dir/doc", true),
        ("fetch", "blob", &head, "dir", false),
        ("fetch", "blob", &other, "dir/doc", false),
        ("fetch", "rewrite-intent", &head, "dir/doc", false),
        ("identity", "blob", &head, "dir/doc", false),
        ("identity", "node", &other, "old/", true),
        ("identity", "rewrite-intent", &head, "elsewhere", false),
        ("identity", "rewrite-intent", &head, "dir/doc", true),
        ("identity", "rewrite-intent", &other, "old/doc", true),
    ] {
        let mut bytes = READ_GAP.to_vec();
        put(&mut bytes,&json!({"operation":op,"kind":kind,"version":version,"prefix":prefix,"object":other,"boundary":head})).unwrap();
        let mut input = bytes.as_slice();
        let Err(e) = read_start(&mut input, op, &head, &paths) else {
            panic!("diagnostic became data")
        };
        assert_eq!(e.is::<crate::gap::Need>(), ok, "{op} {kind} {prefix}");
        if ok {
            assert_eq!(crate::classify_error(&e), ErrorCode::Need);
        }
        for (wrong_op, wrong_boundary) in [("pull", &head), (op, &other)] {
            let mut input = bytes.as_slice();
            let Err(e) = read_start(&mut input, wrong_op, wrong_boundary, &paths) else {
                panic!("diagnostic became data")
            };
            assert!(!e.is::<crate::gap::Need>());
        }
    }
}

fn sparse(
    repo: &Repo,
    head: &str,
    paths: &[String],
    mut frame: impl FnMut(&str, &str) -> Result<Vec<u8>>,
) -> Result<Selection> {
    ensure!(
        !paths.is_empty() && paths.len() <= 256,
        "expected 1..256 paths"
    );
    // Validate the whole selection before a missing head or an early
    // missing path can mask a later invalid request component.
    for path in paths {
        crate::check_path(path)?;
    }
    let mut objects = BTreeMap::new();
    let mut bytes = 0;
    let mut load = |objects: &mut BTreeMap<Id, (&'static str, Vec<u8>)>,
                    kind: &'static str,
                    id: &str|
     -> Result<()> {
        let b = frame(kind, id)?;
        bytes += b.len();
        ensure!(
            bytes <= 64 * 1024 * 1024 && digest(kind, &b) == id,
            "invalid or oversized path selection"
        );
        objects.insert(id.to_owned(), (kind, b));
        Ok(())
    };
    load(&mut objects, COMMIT, head)?;
    let mut seen = BTreeSet::new();
    let commit: Commit = crate::store::decode_record(&objects[head].1)?;
    for path in paths {
        let file = repo.lookup_with(&commit.snapshot, path, true, |id, prefix| {
            if !objects.contains_key(id) {
                load(&mut objects, NODE, id)
                    .map_err(|e| crate::gap::Missing::locate(e, Some(head), prefix))?;
            }
            ensure!(objects[id].0 == NODE, "invalid node edge");
            let node: Node = serde_json::from_slice(&objects[id].1)?;
            node.validate_at(prefix)?;
            Ok(node)
        })?;
        if let Some(f) = file
            && seen.insert(f.data.clone())
        {
            load(&mut objects, BLOB, &f.data)
                .map_err(|e| crate::gap::Missing::locate(e, Some(head), path))?;
        }
    }
    Ok(objects)
}

enum Peer<'a> {
    Pinned { sender: String, write: bool },
    Service(&'a Session),
}
impl Peer<'_> {
    fn read(&self) -> Result<()> {
        if let Self::Service(session) = self {
            session.require("read")?;
        }
        Ok(())
    }

    fn read_input<T>(
        &self,
        repo: &Repo,
        io: &mut impl Write,
        op: &str,
        head: &str,
        load: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.read()?;
        let result = load();
        self.current(repo)?;
        match result {
            Ok(value) => Ok(value),
            Err(e) => {
                let error = crate::gap::Need::for_operation(e, op, head);
                if let Some(need) = error.downcast_ref::<crate::gap::Need>() {
                    io.write_all(&READ_GAP)?;
                    put(io, need)?;
                }
                Err(error)
            }
        }
    }

    fn current(&self, repo: &Repo) -> Result<()> {
        if let Self::Service(session) = self {
            session.current(repo)?;
        }
        Ok(())
    }
}

impl Repo {
    /// Serve exactly one connection. The caller chooses the listen address and
    /// whether this pinned peer may deliver work and queue submissions.
    pub fn serve_once(
        &self,
        listener: &TcpListener,
        keys: &Credentials,
        write: bool,
    ) -> Result<Exchange> {
        self.require_source()?;
        let peer = CertificateDer::from_pem_file(&keys.peer)?;
        let mut conn = ServerConnection::new(Arc::new(keys.server_config()?))?;
        let mut sock = Meter::new(listener.accept()?.0)?;
        conn.complete_io(&mut sock)?;
        authenticate(&conn, &peer)?;
        let mut io = StreamOwned::new(conn, sock);
        let action: Remote = take(&mut io, CONTROL)?;
        let sender = format!("tls/{}", digest("peer", peer.as_ref()));
        self.respond(io, action, Peer::Pinned { sender, write })
    }

    fn respond(
        &self,
        mut io: StreamOwned<ServerConnection, Meter>,
        action: Remote,
        peer: Peer<'_>,
    ) -> Result<Exchange> {
        let result = match action {
            Remote::Identity { head, path } => {
                let proof = peer.read_input(self, &mut io, "identity", &head, || {
                    self.identity_witness(&head, &path)
                })?;
                send(&mut io, &proof)?;
                json!({"head":head,"path":path})
            }
            Remote::Fetch { head, paths } => {
                // Validate the entire bounded selection before emitting the
                // first object. Keep only the order alongside sparse's map.
                let mut order = Vec::new();
                let objects = peer.read_input(self, &mut io, "fetch", &head, || {
                    sparse(self, &head, &paths, |kind, id| {
                        order.push(id.to_owned());
                        self.get(kind, id)
                    })
                })?;
                for key in order {
                    peer.current(self)?;
                    send(&mut io, &objects[&key].1)?;
                }
                json!({"head":head,"objects":objects.len()})
            }
            Remote::Pull { head, .. } => {
                let header =
                    peer.read_input(self, &mut io, "pull", &head, || self.manifest(&head))?;
                header.write(&mut io)?;
                io.flush()?;
                supply(
                    self,
                    &mut io,
                    header
                        .objects
                        .iter()
                        .map(|(id, (kind, _))| (id.as_str(), kind.as_str()))
                        .collect(),
                    None,
                    || peer.current(self),
                )?;
                json!({"head":head})
            }
            Remote::Push {
                base,
                head,
                request,
                limit,
            } => {
                let sender = match &peer {
                    Peer::Pinned { sender, write } => {
                        ensure!(*write, "read-only peer");
                        sender.clone()
                    }
                    Peer::Service(session) => {
                        session.require("submit")?;
                        crate::hub::short(&request)?;
                        format!("hub/{}", session.principal)
                    }
                };
                send(&mut io, b"series")?;
                let series: Series = take(&mut io, MAX_BYTES)?;
                peer.current(self)?;
                let report = self.receive_series(
                    Delivery {
                        sender: &sender,
                        base: &base,
                        head: &head,
                        request: &request,
                        max_blobs: limit,
                    },
                    || Ok(series),
                    |id| {
                        let body = need(&mut io, id)?;
                        peer.current(self)?;
                        Ok(body)
                    },
                );
                let report = match report {
                    Ok(report) => report,
                    Err(error) => {
                        if let Peer::Service(session) = &peer
                            && session.require("read").is_ok()
                            && let Some(need) = error.downcast_ref::<crate::gap::Need>()
                            && need.boundary == base
                        {
                            session.current(self)?;
                            let reply = HubReply::Need(error.downcast::<crate::gap::Need>()?);
                            put(&mut io, &reply)?;
                            anyhow::bail!("incomplete delivery base");
                        }
                        return Err(error);
                    }
                };
                send(&mut io, &[])?;
                serde_json::to_value(report)?
            }
            Remote::Submit {
                target,
                head,
                request,
            } => {
                let Peer::Pinned { sender, write } = &peer else {
                    anyhow::bail!("legacy submit not supported")
                };
                ensure!(*write, "read-only peer");
                crate::check_path(&request)?;
                let receipt = format!("{sender}/{request}");
                let status =
                    self.submit_as(Authority::Pinned(sender), &target, &head, &receipt, &[])?;
                // Legacy clients discard unknown fields and would report pending.
                ensure!(
                    status.retired.is_none(),
                    "use receipt for retired submissions"
                );
                serde_json::to_value(status)?
            }
            Remote::Withdraw {
                ref target,
                ref request,
            }
            | Remote::Replace {
                ref target,
                ref request,
                ..
            }
            | Remote::Revert {
                ref target,
                ref request,
                ..
            }
            | Remote::Receipt {
                ref target,
                ref request,
            } => {
                let Peer::Pinned { sender, write } = &peer else {
                    anyhow::bail!("pinned peer required")
                };
                ensure!(
                    *write || matches!(&action, Remote::Receipt { .. }),
                    "read-only peer"
                );
                let actor = Authority::Pinned(sender);
                let key = |name: &str| -> Result<String> {
                    crate::check_path(name)?;
                    Ok(format!("{sender}/{name}"))
                };
                let request = key(request)?;
                let status = match &action {
                    Remote::Withdraw { .. } => Some(self.retire(actor, target, &request, None)?),
                    Remote::Replace {
                        new_request, head, ..
                    } => {
                        let next = Submission {
                            request: key(new_request)?,
                            source: head.clone(),
                            after: vec![],
                        };
                        Some(self.retire(actor, target, &request, Some(&next))?)
                    }
                    Remote::Revert { new_request, .. } => {
                        match self.revert_as(actor, target, &request, &key(new_request)?) {
                            Ok(status) => Some(status),
                            Err(err) => {
                                let Some(evidence) = err.downcast_ref::<crate::revert::Conflict>()
                                else {
                                    return Err(err);
                                };
                                evidence.validate()?;
                                put(&mut io, &action)?;
                                put(
                                    &mut io,
                                    &ReceiptReply::Conflict {
                                        revert_conflict: evidence.clone(),
                                    },
                                )?;
                                return Err(err);
                            }
                        }
                    }
                    Remote::Receipt { .. } => {
                        let status = self.status(target, &request)?;
                        if let Some(found) = &status {
                            self.authorize_receipt(actor, target, &found.submission)?;
                        }
                        status
                    }
                    _ => unreachable!(),
                };
                // The status alone omits the replacement head, the original
                // request of a revert, or even the lookup key for a miss.
                put(&mut io, &action)?;
                serde_json::to_value(status)?
            }
            Remote::Hub { .. } => anyhow::bail!("hub service required"),
        };
        peer.current(self)?;
        put(&mut io, &result)?;
        Ok(Exchange {
            sent: io.sock.sent,
            received: io.sock.received,
            result,
        })
    }

    pub fn remote(
        &self,
        addr: SocketAddr,
        name: &str,
        keys: &Credentials,
        action: Remote,
    ) -> Result<Exchange> {
        // Inbound transfers and the tip lookup used by connect/pin don't
        // publish local work. Fail closed for other RPCs before connecting.
        match &action {
            Remote::Identity { .. } | Remote::Fetch { .. } | Remote::Pull { .. } => {}
            Remote::Hub { call } if call == &json!({"op":"tip"}) => {}
            _ => self.require_source()?,
        }
        let Identity { roots, cert, key } = keys.load()?;
        let sender = cert
            .first()
            .map(|leaf| format!("tls/{}", digest("peer", leaf.as_ref())));
        let peer = CertificateDer::from_pem_file(&keys.peer)?;
        let mut config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_client_auth_cert(cert, key)?;
        config.alpn_protocols = vec![PROTOCOL.to_vec()];
        let mut conn =
            ClientConnection::new(Arc::new(config), ServerName::try_from(name.to_owned())?)?;
        let mut sock = Meter::new(TcpStream::connect_timeout(&addr, TIMEOUT)?)?;
        conn.complete_io(&mut sock)?;
        authenticate(&conn, &peer)?;
        let mut io = StreamOwned::new(conn, sock);
        if matches!(&action, Remote::Hub { .. }) {
            let request = serde_json::to_vec(&action)?;
            ensure!(request.len() <= CONTROL, "oversize hub request");
            send(&mut io, &request)?;
        } else {
            put(&mut io, &action)?;
        }
        let result = match action {
            Remote::Identity { head, path } => {
                let proof = recv(
                    &mut read_start(&mut io, "identity", &head, std::slice::from_ref(&path))?,
                    MAX_BYTES,
                )?;
                let receipt: Value = take(&mut io, CONTROL)?;
                ensure!(
                    receipt == json!({"head":head,"path":path}),
                    "wrong identity receipt"
                );
                serde_json::to_value(self.import_identity(&head, &path, &proof)?)?
            }
            Remote::Fetch { head, paths } => {
                let objects = {
                    let mut data = read_start(&mut io, "fetch", &head, &paths)?;
                    sparse(self, &head, &paths, |_, _| recv(&mut data, MAX_BYTES))?
                };
                let result: Value = take(&mut io, CONTROL)?;
                ensure!(
                    result == json!({"head":head,"objects":objects.len()}),
                    "invalid fetch receipt"
                );
                let tx = self.write()?;
                for (id, (kind, body)) in objects {
                    ensure!(self.put(kind, &body)? == id, "wrong path frame");
                }
                tx.commit()?;
                result
            }
            Remote::Pull {
                head,
                request,
                limit,
            } => {
                let header = Header::read(
                    &mut read_start(&mut io, "pull", &head, &[])?,
                    self.transfer_limit,
                )?;
                ensure!(header.head == head, "wrong pull head");
                let report =
                    self.receive_delta(header, &request, limit, |_, id| need(&mut io, id))?;
                send(&mut io, &[])?;
                let done: Value = take(&mut io, CONTROL)?;
                ensure!(done == json!({"head":head}), "wrong pull receipt");
                serde_json::to_value(report)?
            }
            Remote::Push { base, head, .. } => {
                ensure!(recv(&mut io, 16)? == b"series", "push not accepted");
                let series = self.describe_series(&base, &head)?;
                put(&mut io, &series)?;
                supply(
                    self,
                    &mut io,
                    series.outputs().into_iter().map(|id| (id, BLOB)).collect(),
                    Some(&base),
                    || Ok(()),
                )?;
                let report: Value = take(&mut io, CONTROL)?;
                ensure!(
                    report["base"] == base && report["head"] == head,
                    "wrong push receipt"
                );
                report
            }
            Remote::Submit {
                target,
                head,
                request,
            } => {
                let sender = sender.context("missing client certificate")?;
                let receipt: SubmissionStatus = take(&mut io, CONTROL)?;
                ensure!(
                    receipt.target == target
                        && receipt.submission.request == format!("{sender}/{request}")
                        && receipt.submission.source == head
                        && receipt.submission.after.is_empty()
                        && receipt.retired.is_none(),
                    "wrong submission receipt"
                );
                serde_json::to_value(receipt)?
            }
            Remote::Withdraw {
                ref target,
                ref request,
            }
            | Remote::Replace {
                ref target,
                ref request,
                ..
            }
            | Remote::Revert {
                ref target,
                ref request,
                ..
            }
            | Remote::Receipt {
                ref target,
                ref request,
            } => {
                let sender = sender.context("missing client certificate")?;
                ensure!(
                    take::<Remote>(&mut io, CONTROL)? == action,
                    "wrong receipt action"
                );
                let status = match take(&mut io, CONTROL)? {
                    ReceiptReply::Status(status) => status,
                    ReceiptReply::Conflict { revert_conflict } => {
                        ensure!(
                            matches!(action, Remote::Revert { .. }),
                            "unexpected revert evidence"
                        );
                        revert_conflict.validate()?;
                        return Err(revert_conflict.into());
                    }
                };
                if let Some(found) = &status {
                    let expected = match &action {
                        Remote::Revert { new_request, .. } => new_request,
                        _ => request,
                    };
                    ensure!(
                        &found.target == target
                            && found.submission.request == format!("{sender}/{expected}")
                            && crate::store::valid_id(&found.submission.source)
                            && !(found.adopted.is_some() && found.retired.is_some()),
                        "wrong submission receipt"
                    );
                    match &action {
                        Remote::Withdraw { .. } => ensure!(
                            found.retired == Some(Retirement::Withdrawn),
                            "wrong withdrawal receipt"
                        ),
                        Remote::Replace { new_request, .. } => ensure!(
                            found.retired
                                == Some(Retirement::Replaced {
                                    request: format!("{sender}/{new_request}")
                                }),
                            "wrong replacement receipt"
                        ),
                        _ => (),
                    }
                } else {
                    ensure!(
                        matches!(&action, Remote::Receipt { .. }),
                        "missing submission receipt"
                    );
                }
                serde_json::to_value(status)?
            }
            Remote::Hub { .. } => match take(&mut io, HUB_REPLY)? {
                HubReply::Success(value) => value,
                HubReply::Need(need) => return Err(need.into()),
                HubReply::RevertConflict(evidence) => {
                    ensure!(
                        matches!(&action, Remote::Hub {call} if call.get("op").and_then(Value::as_str)==Some("revert")),
                        "unexpected revert evidence"
                    );
                    evidence.validate()?;
                    return Err(evidence.into());
                }
                HubReply::Refused => {
                    return Err(failure(ErrorCode::Refused, "hub request refused"));
                }
            },
        };
        Ok(Exchange {
            sent: io.sock.sent,
            received: io.sock.received,
            result,
        })
    }
}
