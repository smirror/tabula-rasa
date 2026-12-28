"""Local P9 record only. Run on an otherwise idle host; never build or retry.

python3 -B tools/p19_record.py target/p19/record-pilot --pilot
python3 -B tools/p19_record.py target/p19/record-pairs [--reps 9]

Nearest ranks within each trial, then medians and sample CV (%) across trials.
Paired ratios are working/base (higher is faster only for records_s). Null for
undefined CV or ratios; never drop individual pairs. CPU and stage times overlap;
shares divide summed times by summed request elapsed, not trial wall. Editor
writes are outside request timing. SQLite VFS counters are not device I/O.
"""

import argparse
import hashlib
import json
import math
import os
import resource
import shutil
import signal
import statistics as stats
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TARGET = Path(__file__).resolve().parents[1] / "target"
ROOT = TARGET / "p19"
BINS = {
    "base": ROOT / "base/p9_record",
    "working": TARGET / "release/examples/p9_record",
}
WORKERS = (16, 1)
ROUNDS = 41
DEADLINE = 240
MIN_FREE = 10 * 2**30


class Invalid(Exception):
    """Only fixed, non-payload diagnostics go into evidence."""


def require(ok, reason):
    if not ok:
        raise Invalid(reason)


def metrics(rows):
    result = {}
    elapsed = sum(r["elapsed_us"] for r in rows)
    for group, names in (
        (None, "elapsed_us cpu_us"),
        ("stages", "read_us reread_us record_us edit_us file_read_bytes edit_bytes"),
        (
            "stats",
            (
                "record_prepare_us lock_wait_us record_lock_us "
                "object_bytes_read object_bytes_written"
            ),
        ),
        (
            "sqlite_vfs",
            "read_ns write_ns sync_ns reads writes syncs read_bytes write_bytes",
        ),
    ):
        for name in names.split():
            values = [(r[group] if group else r)[name] for r in rows]
            require(all(type(v) is int and v >= 0 for v in values), "invalid meter")
            key = name
            if group == "sqlite_vfs":
                key = "vfs_" + name
                if name.endswith("_ns"):
                    key = key[:-3] + "_us"
                    values = [v / 1000 for v in values]
            result[key + ".per_record"] = stats.mean(values)
            values.sort()
            for p in (50, 95):
                result[f"{key}.p{p}"] = values[math.ceil(len(values) * p / 100) - 1]
            result[key + ".max"] = values[-1]
            if key.endswith("_us") and key not in ("elapsed_us", "edit_us"):
                result[key + ".share"] = sum(values) / elapsed
    return result


def parse(data, w, trials=1, rounds=ROUNDS):
    cell = {"api": "p9", "n": 40000, "k": 2, "w": w, "trials": trials, "rounds": rounds}
    size = w * rounds
    require(len(data) == 1 + trials * (size + 1), "incomplete trace")
    seed = data[0]
    require(
        seed["op"] == "seed" and seed["cell"] == cell and seed["hub_history"] == 32,
        "unexpected seed",
    )
    results = []
    for trial in range(1, trials + 1):
        end = trial * (size + 1)
        rows, t = data[end - size : end], data[end]
        require(
            t["op"] == "trial"
            and t["trial"] == trial
            and t["cell"] == cell
            and t["completed"] == size
            and t["failed"] == t["skipped"] == 0
            and t["verification_errors"] == []
            and t["wall_us"] > 0
            and type(t["setup_us"]) is int
            and t["setup_us"] >= 0
            and t["hub_history"] == 32
            and t["fetched_versions"] == 1,
            "invalid or unverified trial",
        )
        # The example emits worker-major order after joining and checks every history.
        for j, r in enumerate(rows):
            who, i = divmod(j, rounds)
            require(
                r["op"] == "record"
                and r["trial"] == trial
                and r["error"] is None
                and all(r[k] == cell[k] for k in ("api", "n", "k", "w"))
                and (r["who"], r["i"]) == (who, i)
                and r["first"] is (i == 0)
                and r["cpu_scope"] == "thread"
                and r["elapsed_us"] > 0
                and r["stages"]["file_reads"] == 4
                and r["stages"]["edit_writes"] == 2
                and r["stages"]["file_read_bytes"] == 120
                and r["stages"]["edit_bytes"] == 60
                and r["sqlite_vfs"]["syncs"] >= 1,
                "invalid record, input or durability counters",
            )
        run = {
            k: t[k] for k in ("completed", "failed", "skipped", "wall_us", "setup_us")
        }
        run["records_s"] = size * 1e6 / t["wall_us"]
        for label, first in (("first", True), ("continuation", False)):
            part = [r for r in rows if r["first"] == first]
            if part:
                run.update({label + "." + k: v for k, v in metrics(part).items()})
        results.append(run)
    return results


def distribution(values):
    mean = stats.mean(values)
    cv = 100 * stats.stdev(values) / mean if len(values) > 1 and mean else None
    return {"median": stats.median(values), "cv_pct": cv}


def summarize(runs, pilot):
    result = {}
    for w in WORKERS:
        pairs = [p for p in runs if p["w"] == w]
        report = {}
        for key in pairs[0]["base"]:
            base = [p["base"][key] for p in pairs]
            row = {"base": distribution(base)}
            if not pilot:
                working = [p["working"][key] for p in pairs]
                row["working"] = distribution(working)
                row["paired_working_over_base"] = (
                    distribution([x / y for x, y in zip(working, base)])
                    if all(base)
                    else None
                )
            report[key] = row
        result[w] = report
    return result


def launch(name, w, root, log, seed_only=False):
    rounds = 1 if seed_only else ROUNDS
    cmd = [
        BINS[name],
        "40000",
        "2",
        str(w),
        "--api",
        "p9",
        "--trials",
        "1",
        "--rounds",
        str(rounds),
    ]
    log.update(load=os.getloadavg(), free_bytes=shutil.disk_usage(root).free)
    require(log["free_bytes"] >= MIN_FREE, "less than 10 GiB free")
    require(log["load"][0] < (os.cpu_count() or 1), "host busy")
    # p9_record creates target/p9 relative to cwd, including one DB/view per worker.
    # Copy the closed seed so schema installation in one build cannot affect another.
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        seed = Path(tmp) / "seed"
        if not seed_only:
            shutil.copyfile(root / "seed", seed)
        start = time.monotonic()
        try:
            child = subprocess.run(
                cmd,
                cwd=tmp,
                check=False,  # record the status before enforcing success
                env={"TMPDIR": tmp, "P9_SEED": str(seed)},
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                timeout=DEADLINE,
            )
        finally:
            log["duration_s"] = time.monotonic() - start
            log["max_child_rss_to_date"] = resource.getrusage(
                resource.RUSAGE_CHILDREN
            ).ru_maxrss
        log["exit"] = child.returncode
        require(child.returncode == 0, "record process failed")
        require(log["duration_s"] <= DEADLINE, "deadline exceeded")
        data = [json.loads(line) for line in child.stdout.splitlines()]
        run = parse(data, w, rounds=rounds)[0]
        if seed_only:
            require(not Path(str(seed) + "-wal").exists(), "seed not checkpointed")
            seed.rename(root / "seed")
    require(not Path(tmp).exists(), "worker scratch remains")
    return run


def fingerprints():
    return {
        name: hashlib.sha256(path.read_bytes()).hexdigest()
        for name, path in BINS.items()
    }


def paired(report, reps):
    report.update(
        sha256=fingerprints(),
        cpu_count=os.cpu_count(),
        deadline_s=DEADLINE,
        platform=sys.platform,
        rss_unit="bytes" if sys.platform == "darwin" else "KiB",
        seed_setup={},
        resources=[],
    )
    with tempfile.TemporaryDirectory(dir=ROOT, prefix="record-") as scratch:
        root = Path(scratch)
        launch("base", 1, root, report["seed_setup"], seed_only=True)
        for i in range(reps):
            for w in WORKERS:
                order = list(BINS) if i % 2 == 0 else list(reversed(BINS))
                pair = {"w": w, "trial": i + 1, "order": order}
                report["runs"].append(pair)
                for name in order:
                    log = {"w": w, "trial": i + 1, "binary": name}
                    report["resources"].append(log)
                    pair[name] = launch(name, w, root, log)
    require(not Path(scratch).exists(), "seed scratch remains")
    require(fingerprints() == report["sha256"], "binary changed")


def stop(*_):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "out", type=Path, help="new directory directly under target/p19"
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--pilot", action="store_true", help="only calculate the seven saved trials"
    )
    mode.add_argument("--reps", type=int, default=9, help="pairs per W (default 9)")
    args = parser.parse_args()
    out = args.out.absolute()
    if out.parent.resolve() != ROOT or args.reps < 1:
        parser.error("use a new target/p19/NAME and positive repetitions")
    out.mkdir(mode=0o700, exist_ok=False)
    signal.signal(signal.SIGTERM, stop)
    reps = 7 if args.pilot else args.reps
    report = {
        "pilot": args.pilot,
        "n": 40000,
        "k": 2,
        "api": "p9",
        "rounds": ROUNDS,
        "reps": reps,
        "runs": [],
    }
    try:
        if args.pilot:
            for w in WORKERS:
                with (ROOT / f"base/pilot-{w}.jsonl").open() as source:
                    trials = parse([json.loads(line) for line in source], w, reps)
                for i, run in enumerate(trials, 1):
                    report["runs"].append({"w": w, "trial": i, "base": run})
        else:
            paired(report, reps)
        report["summary"] = summarize(report["runs"], args.pilot)
    except (Invalid, OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt) as e:
        report["failure"] = str(e) if isinstance(e, Invalid) else type(e).__name__
        (out / "failure.json").write_text(json.dumps(report, indent=2, allow_nan=False))
        raise SystemExit(f"{report['failure']}; see {out}/failure.json") from None
    path = out / "report.json"
    path.write_text(json.dumps(report, indent=2, allow_nan=False))
    print(path)


if __name__ == "__main__":
    main()
