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
    #[command(flatten)]
    Other(Remote),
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
            Action::Other(operation) => operation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Command, FromArgMatches};
    use serde_json::json;

    fn parse(args: &str) -> Result<Remote> {
        let matches = Action::augment_subcommands(Command::new("remote"))
            .try_get_matches_from(args.split_whitespace())?;
        Action::from_arg_matches(&matches)?.operation()
    }

    #[test]
    fn remote_actions_keep_cli_order_and_wire_shape() {
        for (args, expected) in [
            ("remote hub tip", json!({"Hub":{"call":{"op":"tip"}}})),
            (
                "remote identity h p",
                json!({"Identity":{"head":"h","path":"p"}}),
            ),
            (
                "remote fetch h a b",
                json!({"Fetch":{"head":"h","paths":["a","b"]}}),
            ),
            (
                "remote pull h r",
                json!({"Pull":{"head":"h","request":"r","limit":null}}),
            ),
            (
                "remote pull h r --limit 2",
                json!({"Pull":{"head":"h","request":"r","limit":2}}),
            ),
            (
                "remote push b h r --limit 3",
                json!({"Push":{"base":"b","head":"h","request":"r","limit":3}}),
            ),
            (
                "remote submit t h r",
                json!({"Submit":{"target":"t","head":"h","request":"r"}}),
            ),
            (
                "remote withdraw t r",
                json!({"Withdraw":{"target":"t","request":"r"}}),
            ),
            (
                "remote replace t r n h",
                json!({"Replace":{"target":"t","request":"r","new_request":"n","head":"h"}}),
            ),
            (
                "remote revert t r n",
                json!({"Revert":{"target":"t","request":"r","new_request":"n"}}),
            ),
            (
                "remote receipt t r",
                json!({"Receipt":{"target":"t","request":"r"}}),
            ),
        ] {
            let operation = parse(args).unwrap();
            assert_eq!(serde_json::to_value(operation).unwrap(), expected, "{args}");
        }
    }

    #[test]
    fn remote_requires_paths_named_limits_and_typed_hub_calls() {
        assert!(parse("remote fetch h").is_err());
        assert!(parse("remote pull h r 3").is_err());
        assert!(parse("remote push b h r 3").is_err());
        assert!(parse(r#"remote hub {"op":"tip"}"#).is_err());
        assert!(parse("remote other identity h p").is_err());
    }
}
