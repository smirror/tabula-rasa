mod remote_cli;
mod resolve_cli;
mod retention_cli;
mod workspace_cli;

use anyhow::{Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    fs::File,
    io::Write,
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
    process::ExitCode,
};
use tabula_rasa::{Change, Edit, Plan, Repo, Tip, classify_error, work};

#[derive(Parser)]
#[command(about = "Scoped snapshot VCS (Unix prototype)")]
struct Cli {
    /// Keep this store outside the working directory.
    #[arg(long)]
    db: PathBuf,
    /// Report operation failures as code/retry JSON on stderr instead of diagnostics.
    #[arg(long)]
    json_errors: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(flatten)]
    Network(remote_cli::Network),
    #[command(flatten)]
    Resolution(resolve_cli::ResolutionCmd),
    /// Inspect local snapshot dependencies and retention evidence.
    Retention {
        #[command(subcommand)]
        cmd: retention_cli::RetentionCmd,
    },
    /// Manage scoped working directories.
    Workspace {
        #[command(subcommand)]
        cmd: workspace_cli::WorkspaceCmd,
    },
    /// Create a new store. By default it can later serve as a managed hub.
    Init {
        /// Worker-only store without the hub delivery ledger. Cannot become a hub.
        #[arg(long)]
        terminal: bool,
        /// New isolated, non-serving terminal with offline pins (incompatible format).
        #[arg(long, requires = "terminal")]
        offline: bool,
    },
    /// Restore a separately identified backup into a NEW --db path.
    RestoreBackup {
        archive: std::path::PathBuf,
        expected: String,
    },
    /// Edit an expected task tip; both HEAD and GENERATION come from tip.
    Rewrite {
        task: String,
        head: String,
        generation: i64,
        request: String,
        #[command(subcommand)]
        edit: RewriteCmd,
    },
    Successors {
        id: String,
    },
    /// Receive sparse work after a shared base. Resume with the same IDs.
    SyncSince {
        source: PathBuf,
        base: String,
        id: String,
        request: String,
        #[arg(long)]
        max_blobs: Option<usize>,
    },
    /// Transfer missing objects from another trusted local store. Repeat to resume.
    Sync {
        source: PathBuf,
        id: String,
        request: String,
        #[arg(long)]
        max_objects: Option<usize>,
    },
    /// Expand one full snapshot into a new directory without touching task refs.
    RestoreAll {
        id: String,
        root: PathBuf,
    },
    /// Plan cache reclamation. Only --apply TOKEN evicts certificates and compacts.
    Gc {
        #[arg(long)]
        apply: Option<String>,
    },
    /// Bypass completeness certificates and verify all dependencies.
    Audit {
        id: String,
    },
    /// Explicitly restore a full history into a NEW local DB, without publishing refs.
    ArchiveLocal {
        id: String,
        destination: PathBuf,
    },
    /// Send one immutable history to a new offline bundle.
    Send {
        id: String,
        bundle: PathBuf,
    },
    /// Receive objects only. Use propose, verify and adopt separately.
    Receive {
        bundle: PathBuf,
        request: String,
    },
    /// Materialize only selected paths of a pinned task into a fresh directory.
    View {
        task: String,
        root: PathBuf,
        paths: Vec<String>,
    },
    /// Durably accept a complete immutable version, without publishing it.
    Submit {
        target: String,
        source: String,
        request: String,
        #[arg(long)]
        after: Vec<String>,
    },
    /// Enable cancellation offline, only after upgrading all participants.
    EnableCancellation {
        #[arg(long, required = true)]
        fleet_upgraded: bool,
    },
    /// Withdraw an unpublished submission.
    Withdraw {
        target: String,
        request: String,
    },
    /// Retire the old receipt and queue a new version atomically.
    Replace {
        target: String,
        request: String,
        new_request: String,
        head: String,
        #[arg(long)]
        after: Vec<String>,
    },
    /// Queue the inverse of an adopted submission for normal review.
    Revert {
        target: String,
        request: String,
        new_request: String,
    },
    /// Query a target-local submission receipt, including its publication tip.
    Status {
        target: String,
        request: String,
    },
    /// Combine ready submissions and report conflicts without moving the target.
    Batch {
        target: String,
        #[arg(long, default_value_t = 16)]
        limit: usize,
    },
    /// Pick runnable receipts; unchanged, unanswered conflicts may be omitted.
    ReadyBatch {
        target: String,
        #[arg(long, default_value_t = 16)]
        limit: usize,
    },
    /// Retry an interrupted publication; fall back to normal scheduling if needed.
    RetryBatch {
        proof: String,
    },
    /// Apply a trusted local JSON rule, optionally comparing prior evidence.
    VerifyRule {
        id: String,
        rule: PathBuf,
        #[arg(long)]
        prior: Option<String>,
    },
    /// Compute a candidate without moving the target (source is a commit ID).
    Propose {
        target: String,
        source: String,
    },
    Candidate {
        id: String,
    },
    /// Verify files or --absent PATH. Omit all paths only for an empty snapshot.
    Verify {
        id: String,
        #[arg(long)]
        absent: Vec<String>,
        paths: Vec<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    Proof {
        id: String,
    },
    Adopt {
        proof: String,
        request: String,
    },
    /// Walk scoped document links and the optional deps.list at a fixed commit.
    Discover {
        source: PathBuf,
        id: String,
        scope: String,
        #[arg(required = true)]
        documents: Vec<String>,
    },
    /// Fetch just the given paths, their proofs and their contents.
    FetchPaths {
        source: PathBuf,
        id: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Bring in just the metadata of one version from another store.
    FetchIndex {
        source: PathBuf,
        id: String,
    },
    FetchBody {
        source: PathBuf,
        id: String,
        path: String,
    },
    /// Print the current immutable ID and generation.
    Tip {
        task: String,
    },
    Branch {
        task: String,
        from: String,
    },
    /// Confirm named paths; stdout is the receipt to save outside the view.
    Check {
        task: String,
        root: PathBuf,
        /// Require the generation of the pinned task before reading the view.
        #[arg(long)]
        at: Option<i64>,
        #[arg(long)]
        delete: Vec<String>,
        #[arg(long, value_name = "OLD:NEW")]
        rename: Vec<String>,
        paths: Vec<String>,
    },
    /// Immediately record explicit paths at HEAD and GENERATION from tip.
    /// Retry with the original arguments and unchanged files.
    RecordFast {
        task: String,
        head: String,
        generation: i64,
        root: PathBuf,
        request: String,
        message: String,
        #[arg(long)]
        delete: Vec<String>,
        #[arg(long, value_name = "OLD:NEW")]
        rename: Vec<String>,
        paths: Vec<String>,
    },
    /// Commit all confirmed changes or just the listed paths.
    Record {
        plan: PathBuf,
        root: PathBuf,
        request: String,
        message: String,
        only: Vec<String>,
    },
    /// Inspect only named working files against a fixed commit, never infer deletes.
    WorkStatus {
        id: String,
        root: PathBuf,
        #[arg(required = true)]
        paths: Vec<String>,
        #[arg(long)]
        text: bool,
    },
    /// Compare snapshot entries. --text reads bodies of explicitly named paths only.
    Diff {
        from: String,
        to: String,
        #[arg(long)]
        text: bool,
        paths: Vec<String>,
    },
    /// Explain the stable identity of a file at this version.
    FileId {
        id: String,
        path: String,
    },
    /// Copy only metadata proving a file identity, without admitting rewrites.
    FetchIdentity {
        source: PathBuf,
        id: String,
        path: String,
    },
    /// Trace a local file across physical parent edges and ordinary moves.
    FileLog {
        id: String,
        path: String,
        #[arg(long, default_value_t = 32)]
        depth: usize,
    },
    /// Fetch the commits and path proofs needed for file-log, never file bodies.
    FetchHistory {
        source: PathBuf,
        id: String,
        path: String,
        #[arg(long, default_value_t = 32)]
        depth: usize,
    },
    /// Show commit metadata including snapshot ID.
    Show {
        id: String,
    },
    /// Restore one path from a commit ID without overwriting anything.
    Restore {
        id: String,
        root: PathBuf,
        path: String,
    },
}
#[derive(Subcommand)]
enum RewriteCmd {
    Amend {
        message: String,
        #[arg(long)]
        draft: Option<String>,
    },
    Split {
        first: Vec<String>,
    },
    Squash {
        message: String,
    },
    Undo {
        original: String,
    },
}
fn print(value: impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}
fn read_edits(
    root: &std::path::Path,
    paths: Vec<String>,
    delete: Vec<String>,
    rename: Vec<String>,
) -> Result<Vec<Change<Vec<u8>>>> {
    let mut edits = vec![];
    for p in paths {
        let f = work::read(root, &p)?;
        edits.push(Change::Put(p, f));
    }
    for p in delete {
        edits.push(Change::Delete(p));
    }
    for pair in rename {
        let (a, b) = pair
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("expected OLD:NEW"))?;
        edits.push(Change::Rename(a.into(), b.into()));
    }
    Ok(edits)
}
fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    if !cli.json_errors {
        return run(cli).map(|()| ExitCode::SUCCESS);
    }

    // Checkers inherit stderr for both output streams. Reserve a private,
    // close-on-exec copy for the JSON result before starting any workers.
    let mut report = File::from(std::io::stderr().as_fd().try_clone_to_owned()?);
    let sink = File::options().write(true).open("/dev/null")?;
    // SAFETY: both descriptors are live; stderr stays open for the process lifetime.
    if unsafe { libc::dup2(sink.as_raw_fd(), libc::STDERR_FILENO) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    match run(cli) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) => {
            let code = classify_error(&error);
            writeln!(
                report,
                "{}",
                serde_json::json!({"code":code,"retry":code.retry()})
            )?;
            Ok(ExitCode::FAILURE)
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Cmd::RestoreBackup {
        ref archive,
        ref expected,
    } = cli.cmd
    {
        return print(Repo::restore_backup(archive, expected, &cli.db)?);
    }
    if let Cmd::Init { terminal, offline } = cli.cmd {
        let repo = if offline {
            Repo::init_offline(cli.db)?
        } else if terminal {
            Repo::init_terminal(cli.db)?
        } else {
            Repo::init(cli.db)?
        };
        return print(repo.tip("work")?);
    }
    let repo = Repo::open(&cli.db)?;
    #[cfg(feature = "hub-trials")]
    let _trace = tabula_rasa::hub::trials::Trace::begin(&repo, "cli");
    match cli.cmd {
        Cmd::Init { .. } | Cmd::RestoreBackup { .. } => unreachable!(),
        Cmd::Resolution(cmd) => cmd.run(&repo),
        Cmd::Retention { cmd } => cmd.run(&repo),
        Cmd::Workspace { cmd } => cmd.run(&repo),
        Cmd::Rewrite {
            task,
            head,
            generation,
            request,
            edit,
        } => {
            let op = match edit {
                RewriteCmd::Amend { message, draft } => Edit::Amend { message, draft },
                RewriteCmd::Split { first } => Edit::Split { first },
                RewriteCmd::Squash { message } => Edit::Squash { message },
                RewriteCmd::Undo { original } => Edit::Undo { request: original },
            };
            print(repo.rewrite(&task, &Tip { head, generation }, &request, op)?)
        }
        Cmd::Successors { id } => print(repo.successors(&id)?),
        Cmd::SyncSince {
            source,
            base,
            id,
            request,
            max_blobs,
        } => {
            let report = repo.sync_since(&Repo::open(source)?, &base, &id, &request, max_blobs)?;
            let done = report.complete;
            print(report)?;
            ensure!(done, "series paused; repeat sync-since with the same IDs");
            Ok(())
        }
        Cmd::Sync {
            source,
            id,
            request,
            max_objects,
        } => {
            let transfer = repo.sync_from(&Repo::open(source)?, &id, &request, max_objects)?;
            let complete = transfer.complete;
            print(transfer)?;
            ensure!(
                complete,
                "sync paused; repeat the same source, ID and request to resume"
            );
            Ok(())
        }
        Cmd::RestoreAll { id, root } => {
            let paths = repo.index(&id)?.into_keys().collect::<Vec<_>>();
            let snapshot = tabula_rasa::View {
                task: "restore".into(),
                pinned: Tip {
                    head: id,
                    generation: 0,
                },
            };
            snapshot.expand(&repo, &root, &paths)
        }
        Cmd::Gc { apply } => print(match apply {
            Some(token) => repo.gc_apply(&token)?,
            None => repo.gc_plan()?,
        }),
        Cmd::FileId { id, path } => print(repo.file_identity(&id, &path)?),
        Cmd::FetchIdentity { source, id, path } => {
            print(repo.fetch_identity(&Repo::open(source)?, &id, &path)?)
        }
        Cmd::Network(cmd) => cmd.run(&repo, &cli.db),
        Cmd::Audit { id } => repo.audit_full(&id),
        Cmd::ArchiveLocal { id, destination } => print(repo.archive_local(&id, destination)?),
        Cmd::Send { id, bundle } => {
            repo.require_source()?;
            let parent = bundle
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            let n = repo.send(&id, &mut tmp)?;
            tmp.persist_noclobber(bundle)?;
            print(n)
        }
        Cmd::Receive { bundle, request } => print(repo.receive(
            std::io::BufReader::new(std::fs::File::open(bundle)?),
            &request,
        )?),
        Cmd::View { task, root, paths } => {
            let v = repo.view(&task)?;
            v.expand(&repo, &root, &paths)?;
            print(v)
        }
        Cmd::Submit {
            target,
            source,
            request,
            after,
        } => print(repo.submit(&target, &source, &request, &after)?),
        Cmd::EnableCancellation { fleet_upgraded } => {
            ensure!(fleet_upgraded, "fleet upgrade required");
            repo.enable_cancellation()
        }
        Cmd::Withdraw { target, request } => print(repo.withdraw(&target, &request)?),
        Cmd::Replace {
            target,
            request,
            new_request,
            head,
            after,
        } => print(repo.replace(
            &target,
            &request,
            &tabula_rasa::Submission {
                request: new_request,
                source: head,
                after,
            },
        )?),
        Cmd::Revert {
            target,
            request,
            new_request,
        } => print(repo.revert(&target, &request, &new_request)?),
        Cmd::Status { target, request } => print(repo.status(&target, &request)?),
        Cmd::Batch { target, limit } => print(repo.batch(&target, limit)?),
        Cmd::ReadyBatch { target, limit } => print(repo.ready_batch(&target, limit)?),
        Cmd::RetryBatch { proof } => {
            let (batch, hit) = repo.retry_or_batch(&proof)?;
            print(serde_json::json!({"recomposed_from_prior":hit,"batch":batch}))
        }
        Cmd::VerifyRule { id, rule, prior } => {
            let rule = serde_json::from_slice(&std::fs::read(rule)?)?;
            print(repo.verify_rule(&id, &rule, prior.as_deref())?)
        }
        Cmd::Propose { target, source } => print(repo.propose(&target, &source)?),
        Cmd::Candidate { id } => print(repo.candidate(&id)?),
        Cmd::Verify {
            id,
            paths,
            absent,
            command,
        } => print(repo.verify_inputs(&id, &paths, &absent, &command)?),
        Cmd::Proof { id } => print(repo.verification(&id)?),
        Cmd::Adopt { proof, request } => print(repo.adopt(&proof, &request)?),
        Cmd::Discover {
            source,
            id,
            scope,
            documents,
        } => {
            let remote = Repo::open(source)?;
            let mut scan = tabula_rasa::Discovery::new(&repo, &id, &scope, &documents)?;
            while !scan.step(&repo, &remote)? {}
            print(scan)
        }
        Cmd::FetchPaths { source, id, paths } => {
            repo.fetch_paths(&Repo::open(source)?, &id, &paths)
        }
        Cmd::FetchIndex { source, id } => repo.fetch_index(&Repo::open(source)?, &id),
        Cmd::FetchBody { source, id, path } => repo.fetch_body(&Repo::open(source)?, &id, &path),
        Cmd::Tip { task } => print(repo.tip(&task)?),
        Cmd::Branch { task, from } => print(repo.branch(&task, &from)?),
        Cmd::Check {
            task,
            root,
            at,
            delete,
            rename,
            paths,
        } => {
            let expected = repo.tip(&task)?;
            ensure!(
                at.is_none_or(|g| g == expected.generation),
                "stale view generation"
            );
            let edits = read_edits(&root, paths, delete, rename)?;
            let plan = repo.confirm(&task, edits)?;
            ensure!(plan.expected == expected, "tip changed during confirmation");
            print(plan)
        }
        Cmd::RecordFast {
            task,
            head,
            generation,
            root,
            request,
            message,
            delete,
            rename,
            paths,
        } => {
            let edits = read_edits(&root, paths, delete, rename)?;
            print(repo.record_fast(
                &task,
                &Tip { head, generation },
                edits,
                &request,
                &message,
                |p| work::read(&root, p),
            )?)
        }
        Cmd::Record {
            plan,
            root,
            request,
            message,
            only,
        } => {
            ensure!(
                plan.metadata()?.len() <= 16 * 1024 * 1024,
                "oversize receipt"
            );
            let plan: Plan = serde_json::from_slice(&std::fs::read(plan)?)?;
            print(repo.record(&plan, &only, &request, &message, |p| work::read(&root, p))?)
        }
        Cmd::WorkStatus {
            id,
            root,
            paths,
            text,
        } => print(repo.work_status(&id, &root, &paths, text)?),
        Cmd::Diff {
            from,
            to,
            text,
            paths,
        } => print(repo.diff(&from, &to, &paths, text)?),
        Cmd::FileLog { id, path, depth } => print(repo.file_log(&id, &path, depth)?),
        Cmd::FetchHistory {
            source,
            id,
            path,
            depth,
        } => print(repo.fetch_history(&Repo::open(source)?, &id, &path, depth)?),
        Cmd::Show { id } => print(repo.commit(&id)?),
        Cmd::Restore { id, root, path } => work::restore(&root, &path, &repo.read(&id, &path)?),
    }
}
