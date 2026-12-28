//! One authenticated RPC per TLS connection. The CA validates chains and
//! names; a separate leaf pin selects exactly one repository peer and role.
//! No peer-provided filesystem paths, commands, ref updates or verification.
use super::{
    Header, MAX_TRANSFER,
    series::{Delivery, Series},
};
use crate::{
    Commit, Id, Repo,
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
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(30);
const PROTOCOL: &[u8] = b"tabula/1";
const CONTROL: usize = 65536;

pub struct Credentials {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub peer: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Remote {
    Identity {
        head: Id,
        path: String,
    },
    Fetch {
        head: Id,
        paths: Vec<String>,
    },
    Pull {
        head: Id,
        request: String,
        limit: Option<usize>,
    },
    Push {
        base: Id,
        head: Id,
        request: String,
        limit: Option<usize>,
    },
    Submit {
        target: String,
        head: Id,
        request: String,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Exchange {
    pub sent: u64,
    pub received: u64,
    pub result: Value,
}

struct Meter {
    stream: TcpStream,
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
            sent: 0,
            received: 0,
        })
    }
}
impl Read for Meter {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.stream.read(b)?;
        self.received += n as u64;
        Ok(n)
    }
}
impl Write for Meter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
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
    peer: CertificateDer<'static>,
}
impl Credentials {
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
            peer: CertificateDer::from_pem_file(&self.peer)?,
        })
    }
}
fn authenticate(state: &rustls::CommonState, pin: &CertificateDer<'_>) -> Result<()> {
    ensure!(
        state.alpn_protocol() == Some(PROTOCOL)
            && state.peer_certificates().and_then(|chain| chain.first()) == Some(pin),
        "unrecognized repository peer"
    );
    Ok(())
}

fn send(io: &mut impl Write, b: &[u8]) -> Result<()> {
    ensure!(b.len() <= MAX_BYTES, "oversize message");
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
) -> Result<()> {
    let mut bytes = 0;
    loop {
        let id = recv(io, 64)?;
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
        send(io, &b)?;
    }
}

// Walk both ends in the same order. The receiver determines every expected
// address from the pinned head, including absence proofs. Buffer only the
// selected set so neither end holds a write lock during network reads.
type Selection = BTreeMap<Id, (&'static str, Vec<u8>)>;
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
    let commit: Commit = serde_json::from_slice(&objects[head].1)?;
    for path in paths {
        let file = repo.lookup_with(&commit.snapshot, path, true, |id, prefix| {
            if !objects.contains_key(id) {
                load(&mut objects, NODE, id)?;
            }
            ensure!(objects[id].0 == NODE, "invalid node edge");
            let node: Node = serde_json::from_slice(&objects[id].1)?;
            node.validate_at(prefix)?;
            Ok(node)
        })?;
        if let Some(f) = file
            && seen.insert(f.data.clone())
        {
            load(&mut objects, BLOB, &f.data)?;
        }
    }
    Ok(objects)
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
        let Identity {
            roots,
            cert,
            key,
            peer,
        } = keys.load()?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(cert, key)?;
        config.alpn_protocols = vec![PROTOCOL.to_vec()];
        let mut conn = ServerConnection::new(Arc::new(config))?;
        let mut sock = Meter::new(listener.accept()?.0)?;
        conn.complete_io(&mut sock)?;
        authenticate(&conn, &peer)?;
        let mut io = StreamOwned::new(conn, sock);
        let action: Remote = take(&mut io, CONTROL)?;
        let sender = format!("tls/{}", digest("peer", peer.as_ref()));
        let result = match action {
            Remote::Identity { head, path } => {
                send(&mut io, &self.identity_witness(&head, &path)?)?;
                json!({"head":head,"path":path})
            }
            Remote::Fetch { head, paths } => {
                let objects = sparse(self, &head, &paths, |kind, id| {
                    let data = self.get(kind, id)?;
                    send(&mut io, &data)?;
                    Ok(data)
                })?;
                json!({"head":head,"objects":objects.len()})
            }
            Remote::Pull { head, .. } => {
                let header = self.manifest(&head)?;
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
                )?;
                json!({"head":head})
            }
            Remote::Push {
                base,
                head,
                request,
                limit,
            } => {
                ensure!(write, "read-only peer");
                send(&mut io, b"series")?;
                let series: Series = take(&mut io, MAX_BYTES)?;
                let report = self.receive_series(
                    Delivery {
                        sender: &sender,
                        base: &base,
                        head: &head,
                        request: &request,
                        max_blobs: limit,
                    },
                    || Ok(series),
                    |id| need(&mut io, id),
                )?;
                send(&mut io, &[])?;
                serde_json::to_value(report)?
            }
            Remote::Submit {
                target,
                head,
                request,
            } => {
                ensure!(write, "read-only peer");
                crate::check_path(&request)?;
                let receipt = format!("{sender}/{request}");
                serde_json::to_value(self.submit(&target, &head, &receipt, &[])?)?
            }
        };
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
        let Identity {
            roots,
            cert,
            key,
            peer,
        } = keys.load()?;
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
        put(&mut io, &action)?;
        let result = match action {
            Remote::Identity { head, path } => {
                let proof = recv(&mut io, MAX_BYTES)?;
                let receipt: Value = take(&mut io, CONTROL)?;
                ensure!(
                    receipt == json!({"head":head,"path":path}),
                    "wrong identity receipt"
                );
                serde_json::to_value(self.import_identity(&head, &path, &proof)?)?
            }
            Remote::Fetch { head, paths } => {
                let objects = sparse(self, &head, &paths, |_, _| recv(&mut io, MAX_BYTES))?;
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
                let header = Header::read(&mut io, self.closure_limit)?;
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
                )?;
                let report: Value = take(&mut io, CONTROL)?;
                ensure!(
                    report["base"] == base && report["head"] == head,
                    "wrong push receipt"
                );
                report
            }
            Remote::Submit { head, .. } => {
                let receipt: crate::SubmissionStatus = take(&mut io, CONTROL)?;
                ensure!(
                    receipt.submission.source == head,
                    "wrong submission receipt"
                );
                serde_json::to_value(receipt)?
            }
        };
        Ok(Exchange {
            sent: io.sock.sent,
            received: io.sock.received,
            result,
        })
    }
}
