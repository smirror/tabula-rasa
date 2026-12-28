use anyhow::Result;
use clap::{Args, Subcommand};
use std::{
    io::Write,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
};
use tabula_rasa::{
    Repo,
    hub::Call,
    net::{Credentials, Remote},
};

#[derive(Args)]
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
        keys: Keys,
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long, default_value = "localhost")]
        name: String,
        #[command(subcommand)]
        action: Action,
    },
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
                let listener = TcpListener::bind(bind)?;
                println!("{}", serde_json::json!({"address":listener.local_addr()?}));
                std::io::stdout().flush()?;
                super::print(repo.serve_once(&listener, &keys.into(), allow_write)?)
            }
            Self::Remote {
                keys,
                addr,
                name,
                action,
            } => {
                let op = match action {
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
                    Action::Submit {
                        target,
                        head,
                        request,
                    } => Remote::Submit {
                        target,
                        head,
                        request,
                    },
                };
                super::print(repo.remote(addr, &name, &keys.into(), op)?)
            }
        }
    }
}
