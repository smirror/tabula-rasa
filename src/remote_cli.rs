mod profiles;

use anyhow::Result;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
};
use tabula_rasa::{
    Repo,
    hub::Call,
    net::{Credentials, Exchange, Remote},
};

#[derive(Args, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    /// Trusted CA certificate (PEM).
    #[arg(long)]
    ca: PathBuf,
    /// Local leaf certificate, then optional intermediates (PEM).
    #[arg(long)]
    cert: PathBuf,
    /// Local owner-only private key (PEM).
    #[arg(long)]
    key: PathBuf,
    /// Public leaf certificate of the authorized peer (PEM).
    #[arg(long)]
    peer: PathBuf,
}
impl From<Keys> for Credentials {
    fn from(k: Keys) -> Self {
        Self {
            ca: k.ca,
            cert: k.cert,
            key: k.key,
            peer: k.peer,
        }
    }
}

#[derive(Args, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    #[command(flatten)]
    keys: Keys,
    #[arg(long)]
    addr: SocketAddr,
    #[arg(long, default_value = "localhost")]
    name: String,
}
impl Endpoint {
    fn call(self, repo: &Repo, action: Action) -> Result<Exchange> {
        repo.remote(
            self.addr,
            &self.name,
            &self.keys.into(),
            action.operation()?,
        )
    }
}

#[derive(Subcommand)]
pub enum Network {
    /// Digest of a public leaf certificate for the local administrator.
    Fingerprint { cert: PathBuf },
    /// Atomically replace the managed main policy and advance its revision.
    HubPolicy { path: PathBuf },
    /// Run a bounded, mutually authenticated service on loopback.
    ServeHub {
        #[arg(long)]
        ca: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: SocketAddr,
    },
    /// Listen for one mutually authenticated RPC; read-only by default.
    ServeOnce {
        #[command(flatten)]
        keys: Keys,
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: SocketAddr,
        /// Permit receiving work and queuing it, never adoption.
        #[arg(long)]
        allow_write: bool,
    },
    /// Use a pinned TLS peer. Only an authorized hub publish can advance main.
    Remote {
        #[command(flatten)]
        endpoint: Endpoint,
        #[command(subcommand)]
        action: Action,
    },
    /// Verify hub read access and save credential paths and the server leaf pin.
    Connect {
        label: String,
        #[command(flatten)]
        endpoint: Endpoint,
        /// Explicitly update an existing profile, keeping the same server leaf.
        #[arg(long)]
        update: bool,
    },
    /// Run a remote action through a saved connection.
    Via {
        label: String,
        #[command(subcommand)]
        action: Action,
    },
    /// Start a NEW task at remote main, fetching only selected paths and bodies.
    /// Returns the remote pin receipt and combined tip + fetch byte counts.
    Pin {
        label: String,
        task: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Show the original remote main head and generation offline, not the local tip.
    Pinned { label: String, task: String },
}
#[derive(Subcommand)]
pub enum Action {
    /// Operations on a managed, authenticated main.
    Hub {
        #[command(subcommand)]
        call: Call,
    },
    /// Fetch only the metadata proving a file identity.
    Identity { head: String, path: String },
    /// Fetch selected path proofs and bodies only.
    Fetch {
        head: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Receive full history, resuming by verified object address.
    Pull {
        head: String,
        request: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Transfer sparse work after a shared base, without submission.
    Push {
        base: String,
        head: String,
        request: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Queue a received version; separate from push and adoption.
    Submit {
        target: String,
        head: String,
        request: String,
    },
    /// Withdraw an unpublished submission.
    Withdraw { target: String, request: String },
    /// Retire the old receipt and queue a new version atomically.
    Replace {
        target: String,
        request: String,
        new_request: String,
        head: String,
    },
    /// Queue the inverse of an adopted submission for normal review.
    Revert {
        target: String,
        request: String,
        new_request: String,
    },
    /// Query a receipt, including withdrawal or replacement.
    Receipt { target: String, request: String },
}
impl Network {
    pub fn run(self, repo: &Repo, db: &Path) -> Result<()> {
        match self {
            Self::Fingerprint { cert } => super::print(Credentials::fingerprint(&cert)?),
            Self::HubPolicy { path } => {
                let policy = serde_json::from_slice(&std::fs::read(path)?)?;
                super::print(repo.set_policy(&policy)?)
            }
            Self::ServeHub {
                ca,
                cert,
                key,
                bind,
            } => {
                anyhow::ensure!(bind.ip().is_loopback(), "loopback only");
                repo.require_source()?;
                let listener = TcpListener::bind(bind)?;
                println!("{}", serde_json::json!({"address":listener.local_addr()?}));
                std::io::stdout().flush()?;
                Repo::serve_hub(
                    db,
                    &listener,
                    &Credentials {
                        ca,
                        peer: cert.clone(),
                        cert,
                        key,
                    },
                )
            }
            Self::ServeOnce {
                keys,
                bind,
                allow_write,
            } => {
                repo.require_source()?;
                let listener = TcpListener::bind(bind)?;
                println!("{}", serde_json::json!({"address":listener.local_addr()?}));
                std::io::stdout().flush()?;
                super::print(repo.serve_once(&listener, &keys.into(), allow_write)?)
            }
            Self::Remote { endpoint, action } => super::print(endpoint.call(repo, action)?),
            Self::Connect {
                label,
                endpoint,
                update,
            } => super::print(profiles::connect(repo, db, &label, endpoint, update)?),
            Self::Via { label, action } => super::print(profiles::via(repo, db, &label, action)?),
            Self::Pin { label, task, paths } => {
                super::print(profiles::pin(repo, db, &label, &task, paths)?)
            }
            Self::Pinned { label, task } => super::print(profiles::pinned(db, &label, &task)?),
        }
    }
}

impl Action {
    fn operation(self) -> Result<Remote> {
        Ok(match self {
            Action::Hub { call } => Remote::Hub {
                call: serde_json::to_value(call)?,
            },
            Action::Identity { head, path } => Remote::Identity { head, path },
            Action::Fetch { head, paths } => Remote::Fetch { head, paths },
            Action::Pull {
                head,
                request,
                limit,
            } => Remote::Pull {
                head,
                request,
                limit,
            },
            Action::Push {
                base,
                head,
                request,
                limit,
            } => Remote::Push {
                base,
                head,
                request,
                limit,
            },
            Action::Withdraw { target, request } => Remote::Withdraw { target, request },
            Action::Replace {
                target,
                request,
                new_request,
                head,
            } => Remote::Replace {
                target,
                request,
                new_request,
                head,
            },
            Action::Revert {
                target,
                request,
                new_request,
            } => Remote::Revert {
                target,
                request,
                new_request,
            },
            Action::Receipt { target, request } => Remote::Receipt { target, request },
            Action::Submit {
                target,
                head,
                request,
            } => Remote::Submit {
                target,
                head,
                request,
            },
        })
    }
}
