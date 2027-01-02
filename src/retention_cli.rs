use anyhow::Result;
use std::path::PathBuf;
use tabula_rasa::{
    Repo,
    retention::{Inventory, Scope},
};

#[derive(clap::Args)]
pub struct Selection {
    head: String,
    #[arg(long, value_name = "PATH", conflicts_with = "directory")]
    file: Option<String>,
    #[arg(long, value_name = "PATH")]
    directory: Option<String>,
}

impl Selection {
    fn scope(self) -> (String, Scope) {
        let scope = match (self.file, self.directory) {
            (None, None) => Scope::Snapshot,
            (Some(path), _) => Scope::File(path),
            (_, Some(path)) => Scope::Directory(path),
        };
        (self.head, scope)
    }
}

#[derive(clap::Subcommand)]
pub enum RetentionCmd {
    /// List one atomic batch of expired exclusive offline objects after independent restore.
    Plan {
        archive: PathBuf,
        expected: String,
        proof: PathBuf,
    },
    /// Apply a plan once after checking the same backup and fresh restored DB again.
    Apply {
        archive: PathBuf,
        expected: String,
        proof: PathBuf,
        token: String,
    },
    /// Recover only ordinary state in a NEW v3 terminal; the full backup remains mandatory.
    ExportOrdinary {
        archive: PathBuf,
        expected: String,
        proof: PathBuf,
        destination: PathBuf,
    },
    /// Export authoritative records and objects to a NEW file.
    Backup { destination: PathBuf },
    /// Compare a DB against a backup and separately held expected digest.
    VerifyBackup { archive: PathBuf, expected: String },
    /// Retain a snapshot in isolated storage on a new offline terminal.
    Pin {
        source: PathBuf,
        name: String,
        #[command(flatten)]
        selection: Selection,
    },
    /// List active and released pins and inclusive protection deadlines.
    Holdings,
    /// Materialize one retained pin at a NEW destination without its source.
    RestorePin { name: String, destination: PathBuf },
    /// Add or extend a lease. UNTIL is an inclusive Unix second.
    Lease {
        name: String,
        lease: String,
        until: u64,
    },
    /// Release a pin. No duration means indefinite retention, not immediate deletion.
    Release {
        name: String,
        #[arg(long)]
        keep_seconds: Option<u64>,
    },
    /// List positive protection evidence, not a list of deletable objects.
    Evidence,
    /// Inspect the base, pending target and replay history of one workspace.
    Workspace { root: PathBuf },
    /// Inspect local snapshot dependencies without fetching missing objects.
    Inspect(Selection),
    /// Fill missing dependencies in ordinary storage from a local DB.
    Fetch {
        source: PathBuf,
        #[command(flatten)]
        selection: Selection,
    },
    /// Restore an available snapshot scope into a NEW directory.
    Restore {
        #[command(flatten)]
        selection: Selection,
        destination: PathBuf,
    },
}

#[derive(serde::Serialize)]
struct Inspection {
    ready: bool,
    #[serde(flatten)]
    inventory: Inventory,
}

impl RetentionCmd {
    pub fn run(self, repo: &Repo) -> Result<()> {
        let inventory = match self {
            Self::Plan {
                archive,
                expected,
                proof,
            } => return crate::print(repo.reclaim_plan(&archive, &expected, &proof)?),
            Self::Apply {
                archive,
                expected,
                proof,
                token,
            } => return crate::print(repo.reclaim_apply(&archive, &expected, &proof, &token)?),
            Self::ExportOrdinary {
                archive,
                expected,
                proof,
                destination,
            } => {
                return crate::print(repo.export_ordinary(
                    &archive,
                    &expected,
                    &proof,
                    &destination,
                )?);
            }
            Self::Backup { destination } => return crate::print(repo.backup(&destination)?),
            Self::VerifyBackup { archive, expected } => {
                return crate::print(repo.verify_backup(&archive, &expected)?);
            }
            Self::Pin {
                source,
                name,
                selection,
            } => {
                let (head, scope) = selection.scope();
                repo.pin_offline(&Repo::open(source)?, &name, &head, &scope)?
            }
            Self::Holdings => return crate::print(repo.holdings()?),
            Self::RestorePin { name, destination } => repo.restore_pin(&name, &destination)?,
            Self::Lease { name, lease, until } => {
                return crate::print(repo.pin_lease(&name, &lease, until)?);
            }
            Self::Release { name, keep_seconds } => {
                return crate::print(repo.release_pin(&name, keep_seconds)?);
            }
            Self::Evidence => return crate::print(repo.retention_evidence()?),
            Self::Workspace { root } => return crate::print(repo.workspace_evidence(&root)?),
            Self::Inspect(selection) => {
                let (head, scope) = selection.scope();
                repo.offline_inventory(&head, &scope)?
            }
            Self::Fetch { source, selection } => {
                let (head, scope) = selection.scope();
                repo.fetch_scope(&Repo::open(source)?, &head, &scope)?
            }
            Self::Restore {
                selection,
                destination,
            } => {
                let (head, scope) = selection.scope();
                repo.restore_scope(&head, &scope, &destination)?
            }
        };
        crate::print(Inspection {
            ready: inventory.ready(),
            inventory,
        })
    }
}
