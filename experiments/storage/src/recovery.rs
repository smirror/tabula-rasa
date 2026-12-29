//! Process recovery checks, never run in a measured writer.
use crate::{
    backend, meter,
    record::{Record, Rows, prepare},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    ffi::CString,
    fs,
    io::{self, Read, Seek, Write},
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{self, Child, Command, ExitStatus},
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Case {
    Race,
    KillAck,
    KillSync,
    SyncEio,
    ShortWrite,
    Enospc,
}

impl Case {
    fn fault(self) -> u32 {
        match self {
            Self::SyncEio => 1,
            Self::ShortWrite => 2,
            Self::Enospc => 3,
            Self::KillSync => 4,
            _ => 0,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Action {
    Write(Case),
    Retry { last: usize },
    Verify { last: usize, uncertain: bool },
}

// Recompute from deterministic inputs, not recovered heads, receipts or keys.
// 2 and 3 are alternatives with the same parent; only one can be published.
fn series() -> Result<[Arc<Record>; 4]> {
    let make = |id, old: Option<&tabula_rasa::Tip>| {
        prepare(0, id, 2, old, |p| Ok(crate::contents(0, id, p)))
    };
    let (a, first) = make(0, None)?;
    let (b, second) = make(1, Some(&first))?;
    let (c, _) = make(2, Some(&second))?;
    let (d, _) = make(3, Some(&second))?;
    Ok([a, b, c, d].map(Arc::new))
}

fn emit(event: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{event}")?;
    out.flush()?;
    Ok(())
}

fn write(mode: &str, case: Case) -> Result<()> {
    let records = series()?;
    let width = if case == Case::Race { 2 } else { 1 };
    let mut writers = backend::workers(&env::current_dir()?, mode, width, 4, 100)?;
    for (id, record) in records[..2].iter().enumerate() {
        ensure!(writers[0].write(record)?, "seed replay");
        emit(json!({"ack":id}))?;
    }
    match case {
        Case::Race => {
            let gate = Barrier::new(2);
            let [left, right] = &mut writers[..] else {
                bail!("expected two writers")
            };
            let race = |writer: &mut backend::Backend, id: usize| -> Result<()> {
                gate.wait();
                match writer.write(&records[id]) {
                    Ok(true) => emit(json!({"ack":id})),
                    Ok(false) => bail!("race replay"),
                    Err(e) if e.to_string() == "stale tip" || e.is::<fjall::Conflict>() => {
                        emit(json!({"rejected":id,"reason":e.to_string()}))
                    }
                    Err(e) => Err(e),
                }
            };
            thread::scope(|s| {
                let a = s.spawn(|| race(left, 2));
                let b = race(right, 3);
                a.join().expect("race writer panic")?;
                b
            })
        }
        Case::KillAck => {
            ensure!(writers[0].write(&records[2])?, "unexpected replay");
            emit(json!({"ack":2}))?;
            // SAFETY: stop only this child, keeping all writer handles open.
            unsafe {
                libc::raise(libc::SIGSTOP);
            }
            bail!("resumed after ack")
        }
        _ => {
            emit(json!({"arming":case.fault()}))?;
            meter::arm_fault(case.fault());
            let result = writers[0].write(&records[2]);
            let hits = meter::fault_hits();
            let short_writes = meter::short_writes();
            meter::arm_fault(0);
            let event = match result {
                Ok(new) => json!({"ack":2,"new":new,"hits":hits,"short_writes":short_writes}),
                Err(e) => json!({"error":format!("{e:#}"),"hits":hits,"short_writes":short_writes}),
            };
            emit(event)?;
            // Do not let close/checkpoint hide an incomplete write.
            process::exit(0)
        }
    }
}

// Independent of prepare()/its row encoder: walk the published tip, validate
// object addresses, then compare paths, input bytes and receipt transitions.
fn verify_chain(rows: &Rows, ids: &[usize]) -> Result<()> {
    use sha2::{Digest, Sha256};
    use tabula_rasa::{Commit, Tip};
    let get = |kind: &str, id: &str| -> Result<&[u8]> {
        let bytes = rows
            .get(&format!("{kind}/{id}"))
            .context("missing object")?;
        let digest = Sha256::new()
            .chain_update(kind)
            .chain_update([0])
            .chain_update(bytes)
            .finalize();
        ensure!(format!("{digest:x}") == id, "object address mismatch");
        Ok(bytes)
    };
    let mut tip: Tip = serde_json::from_slice(&rows["tip/w0"])?;
    for (generation, &id) in ids.iter().enumerate().rev() {
        let op = format!("w0-{id}");
        ensure!(tip.generation == (generation + 1) as i64);
        let c: Commit = serde_json::from_slice(get("commit", &tip.head)?)?;
        ensure!(c.operation == op && c.parents.len() == usize::from(generation > 0));
        let root: crate::record::Node = serde_json::from_slice(get("node", &c.snapshot)?)?;
        ensure!(root.children.len() == 2 && root.file.is_none());
        for path in *b"ab" {
            let leaf: crate::record::Node =
                serde_json::from_slice(get("node", &root.children[&path])?)?;
            let file = leaf.file.context("missing leaf")?;
            ensure!(
                leaf.children.is_empty()
                    && !file.executable
                    && get("blob", &file.data)? == crate::contents(0, id, path)
            );
        }
        let (old, next): (Option<Tip>, Tip) =
            serde_json::from_slice(&rows[&format!("receipt/{op}")])?;
        ensure!(next == tip && old.as_ref().map(|t| &t.head) == c.parents.first());
        if let Some(parent) = old {
            tip = parent;
        }
    }
    Ok(())
}

fn verify(mode: &str, last: usize, audit: Option<bool>) -> Result<()> {
    ensure!(matches!(last, 2 | 3));
    let records = series()?;
    let cwd = env::current_dir()?;
    let dir = cwd.as_path();
    let mut expected = Rows::new();
    let apply = |rows: &mut Rows, r: &Record| {
        rows.extend(r.objects.clone());
        rows.insert(r.receipt.0.clone(), r.receipt.1.clone());
        rows.insert(r.tip.0.clone(), r.tip.1.clone());
    };
    apply(&mut expected, &records[0]);
    apply(&mut expected, &records[1]);
    let seed = expected.clone();
    apply(&mut expected, &records[last]);
    let ids = [0, 1, last];
    if let Some(uncertain) = audit {
        let actual = backend::load(dir, mode)?;
        let absent = uncertain && actual == seed;
        ensure!(
            absent || actual == expected,
            "restart mismatch: {} rows; expected {} with final request",
            actual.len(),
            expected.len()
        );
        verify_chain(&actual, &ids[..if absent { 2 } else { 3 }])?;
        emit(json!({"recovered_rows":actual.len(),"last_present":!absent,"chain_verified":true}))?;

        let mut writer = backend::workers(dir, mode, 1, 4, 100)?.remove(0);
        for (id, should_apply) in [(0, false), (1, false), (last, absent), (last, false)] {
            let new = writer.write(&records[id])?;
            emit(json!({"retry":id,"new":new}))?;
            ensure!(new == should_apply, "unexpected retry result");
        }
        let reused = Arc::new(prepare(0, 0, 2, None, |_| Ok(vec![42]))?.0);
        for (request, reason) in [
            (&records[5 - last], "stale tip"),
            (&reused, "request ID reused"),
        ] {
            let error = writer
                .write(request)
                .err()
                .context("invalid request accepted")?;
            ensure!(error.to_string() == reason, "expected {reason}: {error:#}");
            emit(json!({"rejected":reason}))?;
        }
        drop(writer);
    } else {
        // No load or preliminary replay: opening a store can repair or sync it.
        meter::reset();
        let mut writer = backend::workers(dir, mode, 1, 4, 100)?.remove(0);
        let result = writer.write(&records[last]);
        let sync = meter::snapshot();
        emit(json!({"retry":last,"new":result.as_ref().ok(),
            "sync_window":"before_writer_open_through_retry_before_drop", "sync":sync}))?;
        result?;
        drop(writer);
    }
    let final_rows = backend::load(dir, mode)?;
    ensure!(final_rows == expected, "post-retry mismatch");
    verify_chain(&final_rows, &ids)?;
    emit(json!({"verified_rows":expected.len()}))
}

fn child(arg: &str) -> Result<()> {
    let (mode, action): (&str, Action) = serde_json::from_str(arg)?;
    let cwd = env::current_dir()?;
    // SAFETY: getppid has no arguments or preconditions.
    let parent = unsafe { libc::getppid() };
    ensure!(
        backend::MODES.contains(&mode)
            && cwd.parent() == Some(Path::new(crate::SCRATCH).canonicalize()?.as_path())
            && cwd
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("storage-tmp-"))
            && env::var("P9_RECOVERY_OWNER").ok() == Some(format!("{parent}:{}", cwd.display())),
        "not a recovery child"
    );
    match action {
        Action::Write(case) => {
            ensure!(
                fs::read_dir(".")?.next().is_none(),
                "nonempty recovery directory"
            );
            write(mode, case)
        }
        Action::Retry { last } => verify(mode, last, None),
        Action::Verify { last, uncertain } => verify(mode, last, Some(uncertain)),
    }
}

// A terminal waitpid result consumes the child: never signal that PID again.
fn wait(child: &mut Child, evidence: &mut Value) -> Result<bool> {
    let start = Instant::now();
    loop {
        let mut raw = 0;
        // SAFETY: wait only for this freshly spawned child with live status storage.
        let pid = unsafe {
            libc::waitpid(
                child.id() as libc::pid_t,
                &mut raw,
                libc::WUNTRACED | libc::WNOHANG,
            )
        };
        if pid < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                if error.raw_os_error() != Some(libc::ECHILD) {
                    child.kill()?;
                    child.wait()?;
                }
                return Err(error.into());
            }
        } else if pid > 0 {
            let status = ExitStatus::from_raw(raw);
            evidence["status"] = json!(status.to_string());
            if let Some(signal) = status.stopped_signal() {
                child.kill()?;
                let killed = child.wait()?;
                evidence["termination"] = json!(killed.to_string());
                ensure!(
                    signal == libc::SIGSTOP && killed.signal() == Some(libc::SIGKILL),
                    "unexpected stop or termination"
                );
                return Ok(true);
            }
            ensure!(status.success(), "child {status}");
            return Ok(false);
        }
        if start.elapsed() >= Duration::from_secs(30) {
            child.kill()?;
            evidence["timeout"] = json!(child.wait()?.to_string());
            bail!("recovery child timed out");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn launch(dir: &Path, mode: &str, action: Action, evidence: &mut Value) -> Result<bool> {
    // Parent-owned external ledger, never inside the fault hook's cwd. A
    // regular file avoids pipe backpressure and retains partial failure logs.
    let mut ledger = tempfile::tempfile_in(crate::SCRATCH)?;
    let mut child = Command::new(env::current_exe()?)
        .current_dir(dir)
        .env(
            "P9_RECOVERY_OWNER",
            format!("{}:{}", process::id(), dir.display()),
        )
        .arg("--recovery")
        .arg(serde_json::to_string(&(mode, action))?)
        .stdout(ledger.try_clone()?)
        .spawn()?;
    evidence["pid"] = json!(child.id());
    let result = wait(&mut child, evidence);
    ledger.rewind()?;
    let mut text = String::new();
    ledger.read_to_string(&mut text)?;
    evidence["events"] = json!([]);
    for line in text.lines() {
        let event: Value =
            serde_json::from_str(line).with_context(|| format!("bad event {line:?}"))?;
        evidence["events"].as_array_mut().unwrap().push(event);
    }
    result
}

fn trial(dir: &Path, mode: &str, case: Case, report: &mut Value) -> Result<()> {
    let stopped = launch(dir, mode, Action::Write(case), &mut report["writer"])?;
    let events = report["writer"]["events"].as_array().context("no events")?;
    ensure!(
        events.starts_with(&[json!({"ack":0}), json!({"ack":1})]),
        "missing prior acknowledgements"
    );
    let mut uncovered = false;
    let mut invalid_response = false;
    let (last, uncertain) = match case {
        Case::Race => {
            ensure!(!stopped && events.len() == 4, "incomplete race");
            let race = &events[2..];
            let winner = race
                .iter()
                .find_map(|v| v["ack"].as_u64())
                .context("no race winner")?;
            ensure!(
                matches!(winner, 2 | 3) && race.iter().any(|v| v["rejected"] == 5 - winner),
                "expected one winner and one rejection"
            );
            (winner as usize, false)
        }
        Case::KillAck => {
            ensure!(
                stopped && events[2..] == [json!({"ack":2})],
                "missing stop after success"
            );
            (2, false)
        }
        _ => {
            ensure!(
                events.get(2) == Some(&json!({"arming":case.fault()})),
                "missing fault marker"
            );
            if stopped {
                ensure!(
                    case == Case::KillSync && events.len() == 3,
                    "unexpected stop or response before sync"
                );
                (2, true)
            } else {
                ensure!(events.len() == 4, "missing fault result");
                let response = &events[3];
                let hits = response["hits"].as_u64().context("missing hit count")?;
                let ack = response["ack"] == 2;
                let short_writes = response["short_writes"]
                    .as_u64()
                    .context("missing short write count")?;
                uncovered = hits == 0 || (case == Case::ShortWrite && short_writes == 0);
                invalid_response = if hits == 0 {
                    !ack || response["new"] != true
                } else {
                    case == Case::KillSync || ack || !response["error"].is_string()
                };
                (2, !ack)
            }
        }
    };
    report["uncovered"] = json!(uncovered);
    report["invalid_response"] = json!(invalid_response);
    // The writer is reaped. Clone every entry (including WAL/sidecars) before
    // either reader opens the database. Never fall back to auditing in place.
    let copy = crate::scratch()?;
    let audit_dir = copy.path().canonicalize()?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let src = CString::new(entry.path().as_os_str().as_encoded_bytes())?;
        let dst = CString::new(
            audit_dir
                .join(entry.file_name())
                .as_os_str()
                .as_encoded_bytes(),
        )?;
        // SAFETY: both paths are live NUL-terminated strings in private scratch dirs.
        if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error()).context("clone recovery audit store");
        }
    }
    report["audit_source"] = json!("closed_store_clone_before_first_open");
    let retry = launch(dir, mode, Action::Retry { last }, &mut report["first_open"]);
    let audit = launch(
        &audit_dir,
        mode,
        Action::Verify { last, uncertain },
        &mut report["audit"],
    );
    copy.close()?;
    ensure!(!audit_dir.try_exists()?, "audit directory not removed");
    ensure!(!retry?, "first-open retry stopped");
    ensure!(!audit?, "audit stopped");
    for check in ["first_open", "audit"] {
        let verified = report[check]["events"]
            .as_array()
            .and_then(|events| events.last())
            .and_then(|v| v["verified_rows"].as_u64());
        ensure!(
            verified.is_some_and(|n| n > 0),
            "missing final {check} evidence"
        );
    }
    let first = &report["first_open"]["events"][0];
    let present = report["audit"]["events"][0]["last_present"]
        .as_bool()
        .context("missing audit state")?;
    ensure!(
        first["retry"] == last && first["new"] == !present && first["sync"].is_object(),
        "first-open retry disagrees with audit or lacks sync evidence"
    );
    if matches!(case, Case::KillSync | Case::SyncEio) {
        // A complete but previously unsynced receipt cannot authorize an
        // immediate success just because recovery made it visible.
        let kind = match mode {
            "sqlite" | "rocksdb" | "lmdb" => "fsync",
            _ => "fullfsync",
        };
        ensure!(
            first["sync"][kind]["calls"].as_u64().is_some_and(|n| n > 0)
                && first["sync"][kind]["errors"] == 0,
            "missing successful {kind} on first retry after uncertain sync"
        );
    }
    ensure!(
        !invalid_response,
        "unexpected write response or missed stop"
    );
    Ok(())
}

pub fn run(arg: &str) -> Result<()> {
    if arg.starts_with('[') {
        return child(arg).inspect_err(|e| {
            let _ = emit(json!({"child_error":format!("{e:#}")}));
        });
    }
    ensure!(
        backend::MODES.contains(&arg),
        "unknown recovery mode: {arg}"
    );
    let mut complete = true;
    for case in [
        Case::Race,
        Case::KillAck,
        Case::KillSync,
        Case::SyncEio,
        Case::ShortWrite,
        Case::Enospc,
    ] {
        let mut report = json!({"mode":arg,"case":case});
        let result = (|| -> Result<()> {
            let tmp = crate::scratch()?;
            let dir = tmp.path().canonicalize()?;
            let result = trial(&dir, arg, case, &mut report);
            tmp.close()?;
            ensure!(!dir.try_exists()?, "recovery directory not removed");
            result
        })();
        let status = match result {
            Err(e) => {
                report["error"] = json!(format!("{e:#}"));
                "failed"
            }
            Ok(()) if report["uncovered"] == true => "uncovered",
            Ok(()) => "passed",
        };
        complete &= status == "passed";
        report["status"] = json!(status);
        emit(report)?;
    }
    ensure!(complete, "{arg}: failed or uncovered recovery cases");
    Ok(())
}
