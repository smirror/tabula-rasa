use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};
use tabula_rasa::{Repo, Tip, workspace::Plan};

#[derive(Args)]
pub struct Binding {
    root: PathBuf,
    task: String,
    head: String,
    generation: i64,
    #[arg(required = true)]
    paths: Vec<String>,
}

impl Binding {
    fn parts(mut self) -> Result<(PathBuf, String, Tip, Vec<String>)> {
        self.paths.sort();
        ensure!(
            self.paths.windows(2).all(|pair| pair[0] != pair[1]),
            "duplicate workspace path"
        );
        let tip = Tip {
            head: self.head,
            generation: self.generation,
        };
        Ok((self.root, self.task, tip, self.paths))
    }
}

#[derive(Subcommand)]
pub enum WorkspaceCmd {
    /// Materialize selected task files into a new directory.
    Create(Binding),
    /// Bind an existing directory whose selected files match the task tip.
    Attach(Binding),
    /// Show the state of files in a workspace.
    Status { root: PathBuf },
    /// Print the changes needed to update to a task tip.
    Plan {
        root: PathBuf,
        head: String,
        generation: i64,
    },
    /// Apply a saved JSON plan.
    Apply {
        root: PathBuf,
        #[arg(value_name = "PLAN_JSON_FILE")]
        plan_file: PathBuf,
        request: String,
    },
    /// Finish an interrupted update.
    Recover { root: PathBuf, request: String },
}

impl WorkspaceCmd {
    pub fn run(self, repo: &Repo) -> Result<()> {
        match self {
            Self::Create(binding) => {
                let (root, task, tip, paths) = binding.parts()?;
                super::print(repo.workspace_create(&root, &task, &tip, &paths)?)
            }
            Self::Attach(binding) => {
                let (root, task, tip, paths) = binding.parts()?;
                super::print(repo.workspace_attach(&root, &task, &tip, &paths)?)
            }
            Self::Status { root } => super::print(repo.workspace_status(&root)?),
            Self::Plan {
                root,
                head,
                generation,
            } => super::print(repo.workspace_plan(&root, &Tip { head, generation })?),
            Self::Apply {
                root,
                plan_file,
                request,
            } => {
                let plan = read_plan(&plan_file)?;
                super::print(repo.workspace_apply(&root, &plan, &request)?)
            }
            Self::Recover { root, request } => {
                super::print(repo.workspace_recover(&root, &request)?)
            }
        }
    }
}

fn read_plan(path: &Path) -> Result<Plan> {
    ensure!(
        std::fs::metadata(path)
            .context("cannot inspect plan file")?
            .is_file(),
        "plan must be a regular file"
    );
    let text = std::fs::read_to_string(path).context("cannot read plan file")?;
    // Typed parsing rejects duplicate struct fields; the round trip rejects unknown ones.
    let plan: Plan = serde_json::from_str(&text).context("invalid workspace plan")?;
    let input: serde_json::Value = serde_json::from_str(&text)?;
    ensure!(
        serde_json::to_value(&plan)? == input,
        "workspace plan has unrecognized or missing fields"
    );
    Ok(plan)
}
