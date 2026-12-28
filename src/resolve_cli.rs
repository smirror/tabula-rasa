use anyhow::{Result, ensure};
use clap::{Args, Subcommand};
use std::path::PathBuf;
use tabula_rasa::{Answer, Repo, work};

#[derive(Subcommand)]
pub enum ResolutionCmd {
    /// Answer every disputed path in a batch conflict; returns a candidate ID.
    Resolve(Decision),
    /// Correct explicit inputs of a failed batch check; returns a new candidate ID.
    Correct(Decision),
}

#[derive(Args)]
pub struct Decision {
    /// Conflict ID for resolve, failed candidate ID for correct.
    id: String,
    /// Read only the named files from this directory.
    root: PathBuf,
    paths: Vec<String>,
    #[arg(long)]
    delete: Vec<String>,
}

impl ResolutionCmd {
    pub fn run(self, repo: &Repo) -> Result<()> {
        let d = match &self {
            Self::Resolve(d) | Self::Correct(d) => d,
        };
        let mut answer = Answer::new();
        for path in &d.paths {
            let file = work::read(&d.root, path)?;
            ensure!(
                answer.insert(path.clone(), Some(file)).is_none(),
                "duplicate path: {path}"
            );
        }
        for path in &d.delete {
            ensure!(
                answer.insert(path.clone(), None).is_none(),
                "duplicate path: {path}"
            );
        }
        for (path, file) in &answer {
            if let Some(file) = file {
                ensure!(
                    work::read(&d.root, path)? == *file,
                    "changed during decision: {path}"
                );
            }
        }
        super::print(match self {
            Self::Resolve(_) => repo.resolve(&d.id, &answer)?,
            Self::Correct(_) => repo.correct(&d.id, &answer)?,
        })
    }
}
