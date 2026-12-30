"""Run one bounded matrix slice; persist evidence, never reuse a writer for audit."""

import argparse
import hashlib
import itertools
import json
import os
import platform
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

if __package__:
    from . import p20_build
else:
    import p20_build

ROOT = Path(__file__).resolve().parents[2]
TMP = ROOT / "target/p9"
MODES = [
    "sqlite",
    "sqlite-full",
    "fjall",
    "fjall-group",
    "redb",
    "log",
    "log-group",
    "p20",
    "rocksdb",
    "lmdb",
]
GROUPS = ("fjall-group", "log-group")
FINALISTS = ("fjall-group", "rocksdb")
WIDTHS = (1, 4, 8, 16, 32)
ACTION_TIMEOUT = 3600  # Allow a full W32 stress cell, but bound stalled writers.
LOCK = Path(__file__).with_name("Cargo.lock")
P20_ROOT = p20_build.PIN


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def output(command, cwd=ROOT, timeout=30, env=None):
    return subprocess.run(
        command,
        cwd=cwd,
        capture_output=True,
        text=True,
        check=True,
        timeout=timeout,
        env=env,
    ).stdout


def object_row(text):
    row = json.loads(text)
    if not isinstance(row, dict):
        raise TypeError("expected a JSON object")
    return row


def archived_lock():
    # p20_build stages the checkout storage lock with the pinned root dependencies.
    pinned = output(["git", "--no-replace-objects", "show", f"{P20_ROOT}:Cargo.lock"])
    marker = 'name = "tabula-rasa"\n'
    before, package = LOCK.read_text().split(marker)
    _, after = package.split("\n]", 1)
    archived, _ = pinned.split(marker)[1].split("\n]", 1)
    lock = before + marker + archived + "\n]" + after
    return hashlib.sha256(lock.encode()).hexdigest()


def provenance(args):
    info = object_row(output([args.bin, "--selection-info"]))
    if not isinstance(info.get("p20_archive"), bool):
        raise TypeError("missing or invalid p20_archive capability")
    if "p20" in args.modes and not info["p20_archive"]:
        raise ValueError("p20 requires an archived binary")
    binary = digest(args.bin)
    dependency = p20_build.meter_dependency(args.bin)
    if info["p20_archive"]:
        build = object_row(Path(str(args.bin) + ".build.json").read_text())
        meter = Path(build["meter_path"])
        if (
            dependency != f"@executable_path/{meter.name}"
            or meter.parent.resolve() != args.bin.parent
        ):
            raise ValueError("P20 linked meter mismatch")
        lock = (
            hashlib.sha256(build["lock"].encode()).hexdigest()
            if isinstance(build.get("lock"), str)
            else archived_lock()
        )
        if (
            build["root"] != P20_ROOT
            or build["sha256"] != binary
            or build["lock_sha256"] != lock
        ):
            raise ValueError("P20 build provenance mismatch")
    else:
        meter = Path(dependency)
        if not meter.is_absolute() or meter.name != "libselection_meter.dylib":
            raise ValueError("unresolved selection meter path")
        lock = digest(LOCK)
    meter_hash = digest(meter)
    row = {
        "selection_info": info,
        "bin_sha256": binary,
        "meter_path": str(meter),
        "meter_sha256": meter_hash,
        "lock": lock,
        "lock_sha256": lock,
    }
    if info["p20_archive"]:
        if build["meter_sha256"] != meter_hash:
            raise ValueError("P20 meter hash mismatch")
        row["root"] = build["root"]
        row["build"] = build
    return row


def execute(exe, spec, action, cwd):
    command = [exe, "--selection", json.dumps(dict(spec, action=action))]
    # The cell context removes child temporaries even on timeout.
    env = dict(os.environ, TMPDIR=str(cwd)) if action == "measure" else None
    row = object_row(output(command, cwd, ACTION_TIMEOUT, env=env))
    if not isinstance(row.get("sha256"), str) or not row["sha256"]:
        raise ValueError("missing input hash")
    return row


def trials(args):
    if args.phase == "pilot":
        shapes = [(4000, 2, 2, 4)]
    elif args.phase == "sync":
        shapes = [(40000, 2, 1, 32)]
    elif args.phase == "tune":
        shapes = [(40000, 2, w, 64) for w in (1, 16, 32)]
    elif args.phase == "scale":
        shapes = [(n, k, 1, 448) for n, k in itertools.product([4000, 400000], [1, 10])]
    elif args.phase == "long":
        shapes = [(40000, 2, 4, 4096)]
    else:
        shapes = [(40000, 2, w, 448) for w in WIDTHS]
    configs = json.loads(args.settings.read_text()) if args.settings else {}
    modes = args.modes
    if args.phase == "tune":
        modes = list(dict.fromkeys(modes))
        modes += [mode.removesuffix("-group") for mode in modes]
    for n, k, w, steps in shapes:
        if args.width and w != args.width:
            continue
        cases = []
        for mode in modes:
            if args.phase == "tune" and mode in GROUPS:
                settings = [(1, 0)] + list(
                    itertools.product((4, 16, 32), (0, 100, 300))
                )
            elif mode in GROUPS and args.phase not in ("pilot", "sync"):
                settings = [configs[mode]]
            else:
                settings = [(16, 0)] if mode in GROUPS else [(1, 0)]
            for limit, wait_us in settings:
                for independent in args.layout:
                    cases.append(
                        {
                            "n": n,
                            "k": k,
                            "w": w,
                            "steps": steps,
                            "mode": mode,
                            "independent": independent,
                            "limit": limit,
                            "wait_us": wait_us,
                        }
                    )
        yield cases


def scratch(root):
    return tempfile.TemporaryDirectory(prefix="storage-tmp-", dir=root)


def check_space(root):
    if shutil.disk_usage(root).free < 20 * 1024**3:
        raise OSError("low scratch space")


def trial_key(spec, rnd):
    return (tuple(sorted(spec.items())), rnd)


def verified_prefix(paths, phase, binary):
    """Retain successful cells before a stop. Never trust start/failure entries."""
    previous = {}
    for path in paths:
        with path.open() as f:
            run = object_row(next(f))
            if (
                run["event"] != "run"
                or run["phase"] != phase
                or run["bin_sha256"] != binary
            ):
                raise ValueError("resume requires same phase and device binary")
            for line in f:
                row = object_row(line)
                if row["event"] != "cell":
                    continue
                spec = row["spec"]
                if spec["mode"] not in FINALISTS:
                    continue
                key = trial_key(spec, row["round"])
                if (
                    key in previous
                    or not row["verified"]
                    or row["records"] != spec["w"] * spec["steps"]
                    or len(row["samples_ns"]) != spec["w"]
                    or any(len(a) != spec["steps"] for a in row["samples_ns"])
                    or any(m["errors"] for m in row["meter"].values())
                ):
                    raise ValueError("invalid completed cell in resume evidence")
                previous[key] = row["sha256"]
    return previous


def run(args, save, context):
    root = getattr(args, "scratch", None) or TMP
    previous = getattr(args, "previous", {})
    for cases in trials(args):
        if all(trial_key(s, r) in previous for s in cases for r in (1, 2, 3)):
            continue
        context.clear()
        context.update(action="preflight", spec=cases[0])
        check_space(root)
        context.update(action="prepare")
        with scratch(root) as fixture:
            meta = execute(args.bin, cases[0], "prepare", fixture)
            save(dict(event="fixture", spec=cases[0], **meta))
            for rnd in range(1, 2 if args.phase == "pilot" else 4):
                order = (
                    cases
                    if rnd == 1
                    else list(reversed(cases))
                    if rnd == 2
                    else cases[1:] + cases[:1]
                )
                for spec in order:
                    key = trial_key(spec, rnd)
                    if key in previous:
                        if previous[key] != meta["sha256"]:
                            raise ValueError("resume input mismatch")
                        continue
                    context.clear()
                    context.update(action="preflight", spec=spec, round=rnd)
                    check_space(root)
                    t = time.monotonic()
                    save(
                        {
                            "event": "start",
                            "round": rnd,
                            "spec": spec,
                            "load": os.getloadavg(),
                        }
                    )
                    context.update(action="measure")
                    with scratch(root) as cell:
                        os.link(Path(fixture) / "input", Path(cell) / "input")
                        try:
                            record = execute(args.bin, spec, "measure", cell)
                        except subprocess.CalledProcessError as exc:
                            # A contended SQLite control can hit its existing 15s
                            # busy timeout. Preserve the failed attempt, never a rate.
                            if not (
                                args.phase in ("common", "long")
                                and spec["mode"] in ("sqlite", "sqlite-full")
                                and not spec["independent"]
                                and spec["w"] > 1
                                and exc.returncode == 1
                                and isinstance(exc.stderr, str)
                                and exc.stderr.strip().splitlines()
                                == [
                                    "Error: database is locked",
                                    "",
                                    "Caused by:",
                                    "    Error code 5: database is locked",
                                ]
                            ):
                                raise
                            save(
                                dict(
                                    event="busy",
                                    **context,
                                    code=exc.returncode,
                                    stderr=exc.stderr,
                                    sha256=meta["sha256"],
                                    wall_s=time.monotonic() - t,
                                )
                            )
                            continue
                        context.update(action="audit", measure=record)
                        audit = execute(args.bin, spec, "audit", cell)
                        context.update(action="verify", audit=audit)
                        if not (
                            audit["verified"] is True
                            and record["sha256"] == audit["sha256"] == meta["sha256"]
                            and record["records"] == spec["w"] * spec["steps"]
                            and isinstance(record["samples_ns"], list)
                            and len(record["samples_ns"]) == spec["w"]
                            and all(
                                isinstance(s, list)
                                and len(s) == spec["steps"]
                                and all(type(ns) is int and ns >= 0 for ns in s)
                                for s in record["samples_ns"]
                            )
                        ):
                            raise ValueError("cell verification failed")
                        save(
                            dict(
                                event="cell",
                                spec=spec,
                                round=rnd,
                                wall_s=time.monotonic() - t,
                                **(record | audit),
                            )
                        )


def collect(args, save):
    context = {"action": "provenance"}
    try:
        args.bin = args.bin.resolve(strict=True)
        external = getattr(args, "scratch", None) is not None
        root = args.scratch.resolve(strict=True) if external else TMP.resolve()
        if external and not root.is_dir():
            raise NotADirectoryError(f"not a scratch directory: {root}")
        identity = provenance(args)
        build = identity.get("build", {})
        if "scratch" in build and Path(build["scratch"]).resolve() != root:
            raise ValueError("P20 build scratch mismatch")
        sources = getattr(args, "resume_from", [])
        args.previous = verified_prefix(sources, args.phase, identity["bin_sha256"])
        save(
            {
                "event": "run",
                "os": platform.platform(),
                "phase": args.phase,
                "scratch": str(root),
                **identity,
                "commit": output(["git", "rev-parse", "HEAD"]).strip(),
                "timeout_s": ACTION_TIMEOUT,
                "resume_sha256": [digest(path) for path in sources],
                "started": time.time(),
            }
        )
        context.update(action="preflight")
        if not external:
            TMP.mkdir(parents=True, exist_ok=True)
        else:
            args.scratch = root
        run(args, save, context)
    except (
        OSError,
        subprocess.SubprocessError,
        ValueError,
        KeyError,
        TypeError,
        IndexError,
    ) as e:
        failure = dict(
            event="failure", **context, error=type(e).__name__, message=str(e)[-1000:]
        )
        if isinstance(e, subprocess.TimeoutExpired):
            failure["timeout_s"] = e.timeout
        if isinstance(e, subprocess.CalledProcessError):
            failure["code"] = e.returncode
        if isinstance(e, (subprocess.TimeoutExpired, subprocess.CalledProcessError)):
            stderr = e.stderr or ""
            if isinstance(stderr, bytes):
                stderr = stderr.decode(errors="replace")
            failure["stderr"] = stderr[-3000:]
        save(failure)
        raise SystemExit(failure["message"]) from e
    save({"event": "end", "finished": time.time()})


def phase_modes(phase, modes=None):
    """Only the two remaining implementations may run new trials."""
    if phase == "tune":
        raise ValueError("tuning is complete; reuse saved settings")
    allowed = FINALISTS
    if modes is None:
        return allowed
    if not modes or len(set(modes)) != len(modes) or set(modes) - set(allowed):
        raise ValueError(f"invalid {phase} slice; allowed modes: {', '.join(allowed)}")
    return modes


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("bin", type=Path)
    p.add_argument(
        "phase", choices=["pilot", "sync", "tune", "common", "long", "scale"]
    )
    p.add_argument("output", type=Path)
    p.add_argument("--scratch", type=Path, help="existing dedicated scratch root")
    p.add_argument("--width", type=int, choices=WIDTHS)
    p.add_argument("--modes", nargs="+", choices=FINALISTS)
    p.add_argument("--layout", choices=["shared", "independent", "both"])
    p.add_argument(
        "--settings", type=Path, help="selected group settings: mode -> [limit,wait_us]"
    )
    p.add_argument(
        "--resume-from",
        type=Path,
        action="append",
        default=[],
        help="previous JSONL with verified cells from the same phase and binary",
    )
    args = p.parse_args()
    try:
        args.modes = phase_modes(args.phase, args.modes)
    except ValueError as error:
        p.error(str(error))
    if (
        args.phase in ("common", "scale", "long")
        and set(args.modes) & set(GROUPS)
        and not args.settings
    ):
        p.error("group trials require this device's --settings")
    args.layout = {"both": [False, True], "shared": [False], "independent": [True]}[
        args.layout or ("shared" if args.phase in ("tune", "long") else "both")
    ]
    if args.phase in ("tune", "long") and args.layout != [False]:
        p.error(f"{args.phase} requires shared writers")
    if not list(trials(args)):
        p.error("no matching cells")
    with args.output.open("x") as f:

        def save(row):
            print(json.dumps(row, separators=(",", ":")), file=f, flush=True)

        collect(args, save)


if __name__ == "__main__":
    main()
