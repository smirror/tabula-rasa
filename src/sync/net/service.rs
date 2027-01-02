//! Long-lived listener, but no shared repository connection or cached grant.
use super::{
    CONTROL, Credentials, HUB_REPLY, HubReply, Meter, Peer, Remote, TIMEOUT, leaf, put, send, take,
};
use crate::{Repo, hub::Session, integrate::HistorySlot, store::digest};
use anyhow::{Result, ensure};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::Value;
use std::{
    io::ErrorKind,
    net::{TcpListener, TcpStream},
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const WORKERS: usize = 16;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

impl Repo {
    /// Serve one RPC per connection on a loopback-only listener. The hub
    /// policy, not `keys.peer`, selects authorized client leaves.
    pub fn serve_hub(db: &Path, listener: &TcpListener, keys: &Credentials) -> Result<()> {
        Repo::open(db)?.require_source()?;
        ensure!(
            listener.local_addr()?.ip().is_loopback(),
            "loopback required"
        );
        let mut config = keys.server_config()?;
        // Require fresh client-certificate verification on every handshake.
        config.send_tls13_tickets = 0;
        let config = Arc::new(config);
        let history = Arc::new(HistorySlot::default());
        let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
        loop {
            let (stream, addr) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) => match e.kind() {
                    ErrorKind::Interrupted
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset => continue,
                    _ => return Err(e.into()),
                },
            };
            // Drop excess sockets before TLS, without queuing more work.
            workers.retain(|worker| !worker.is_finished());
            if workers.len() >= WORKERS || !addr.ip().is_loopback() {
                continue;
            }
            let db = db.to_owned();
            let config = config.clone();
            let history = history.clone();
            workers.push(thread::Builder::new().spawn(move || {
                // Fail closed on a bad handshake, frame or disconnect. Never
                // print requests, credentials or repository diagnostics.
                let _ = handle(&db, stream, config, &history);
            })?);
        }
    }
}

fn handle(
    db: &Path,
    stream: TcpStream,
    config: Arc<ServerConfig>,
    history: &HistorySlot,
) -> Result<()> {
    let mut sock = Meter::new(stream)?;
    sock.deadline = Some(Instant::now() + TIMEOUT);
    let mut conn = ServerConnection::new(config)?;
    conn.complete_io(&mut sock)?;
    let fingerprint = digest("peer", leaf(&conn)?.as_ref());
    let repo = Repo::open(db)?;
    let session = Session::open(&repo, &fingerprint)?;
    let mut io = StreamOwned::new(conn, sock);
    let action: Remote = take(&mut io, CONTROL)?;
    io.sock.check_deadline()?;
    io.sock.deadline = Some(Instant::now() + TRANSFER_TIMEOUT);
    session.current(&repo)?;
    if let Remote::Hub { call } = action {
        // Never retry a partial write or expose an internal error as text.
        match reply(&repo, &session, call, history) {
            Ok(bytes) => send(&mut io, &bytes),
            Err(_) => put(&mut io, &HubReply::Refused),
        }
    } else {
        #[cfg(feature = "hub-trials")]
        let _trace = crate::hub::trials::Trace::begin(
            &repo,
            match &action {
                Remote::Identity { .. } => "identity",
                Remote::Fetch { .. } => "fetch",
                Remote::Push { .. } => "push",
                Remote::Pull { .. } => "pull",
                _ => "invalid",
            },
        );
        repo.respond(io, action, Peer::Service(&session))?;
        Ok(())
    }
}

fn reply(repo: &Repo, session: &Session, call: Value, history: &HistorySlot) -> Result<Vec<u8>> {
    let revert = call.get("op").and_then(Value::as_str) == Some("revert");
    let response = match repo.hub_with_history(session, call, history) {
        Ok(result) => HubReply::Success(result),
        // Revert planning follows the receipt ownership and grant checks.
        // Never expose a failed adoption or an unrelated operation's error.
        Err(e) if revert && e.is::<crate::revert::Conflict>() => {
            session.require("read")?;
            session.require("submit")?;
            let evidence = e.downcast::<crate::revert::Conflict>()?;
            evidence.validate()?;
            HubReply::RevertConflict(evidence)
        }
        // Other failures must carry an authorized Need or go through Refused.
        Err(e) => {
            session.require("read")?;
            HubReply::Need(e.downcast::<crate::gap::Need>()?)
        }
    };
    // Bound serialization itself, not only the length sent to the client.
    let mut bytes = vec![0; HUB_REPLY];
    let mut remaining = bytes.as_mut_slice();
    serde_json::to_writer(&mut remaining, &response)?;
    let len = HUB_REPLY - remaining.len();
    bytes.truncate(len);
    session.current(repo)?;
    Ok(bytes)
}
