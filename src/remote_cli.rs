use anyhow::Result;
use clap::{Args, Subcommand};
use std::{
    io::Write,
    net::{SocketAddr, TcpListener},
    path::PathBuf,
};
use tabula_rasa::{
    Repo,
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
    /// Exchange immutable data with a pinned TLS peer. Does not move refs.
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
    pub fn run(self, repo: &Repo) -> Result<()> {
        match self {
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
