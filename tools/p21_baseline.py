"""Run one local RocksDB trial and emit raw timings plus summaries as JSON."""

import argparse
import hashlib
import json
import os
import platform
import signal
import subprocess
import tempfile
from contextlib import suppress
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parents[1]
TMP = Path("/private/tmp" if platform.system() == "Darwin" else "/tmp")


def stats(samples, wall_ns=None):
    values = sorted(samples)
    n = len(values)
    if not n:
        return {"count": 0, "p50_ms": None, "p95_ms": None, "ops_per_s": None}
    elapsed = sum(values) if wall_ns is None else wall_ns
    return {
        "count": n,
        "p50_ms": median(values) / 1e6,
        "p95_ms": values[(95 * n - 1) // 100] / 1e6,
        "ops_per_s": n * 1e9 / elapsed if elapsed else None,
    }


def summarize(raw):
    summary = {}
    for layout in ("independent", "shared"):
        group = raw[layout]
        summary[layout] = stats(
            (ns for worker in group["worker_ns"] for ns in worker), group["wall_ns"]
        )
    rows = raw["pipeline"]
    summary["pipeline"] = {
        phase: stats(row[phase] for row in rows)
        for phase in ("send", "receive", "submit", "batch", "verify", "adopt")
    }
    summary["pipeline"]["total_bundle_bytes"] = sum(r["bytes"] for r in rows)
    for separate, mode in ((False, "same_process"), (True, "separate_process")):
        probes = [row for row in raw["probes"] if row["separate"] == separate]
        summary[mode] = {"gc_plan": stats(row["gc_plan"] for row in probes)}
        for phase in ("receive", "gc_apply"):
            attempts = [p[phase] for p in probes]
            during = [a for a in attempts if a["started_during"]]
            summary[mode][phase] = {
                "work": stats(a["work"] for a in attempts),
                "open": stats(a["open"] for a in during),
                "open_tip": stats(a["open_tip"] for a in during),
                "tip_started_during": stats(
                    a["tip"] for a in during if a["tip_started_during"]
                ),
            }
    return summary


def run(binary, load):
    with (
        tempfile.TemporaryDirectory(prefix="p21-", dir=TMP) as work,
        subprocess.Popen(
            [binary, load, work],
            cwd=work,
            env=dict(os.environ, TMPDIR=work, TMP=work, TEMP=work),
            stdout=subprocess.PIPE,
            start_new_session=True,
        ) as proc,
    ):
        try:
            output, _ = proc.communicate(timeout=300)
            if proc.returncode:
                raise subprocess.CalledProcessError(proc.returncode, proc.args)
        except BaseException:
            # Include any active reader child before removing the trial DBs.
            with suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
            raise
    return json.loads(output)


def sha256(path):
    with path.open("rb") as source:
        digest = hashlib.sha256()
        for chunk in iter(lambda: source.read(1 << 20), b""):
            digest.update(chunk)
        return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("load", choices=("small", "modest"))
    parser.add_argument("--debug", action="store_true", help="debug smoke only")
    parser.add_argument("--label", help="local revision/build label")
    args = parser.parse_args()
    profile = "debug" if args.debug else "release"
    binary = ROOT / "target" / profile / "examples" / "p21"
    environment = {
        "platform": platform.platform(),
        "arch": platform.machine(),
        "logical_cpus": os.cpu_count(),
        "python": platform.python_version(),
        "tmp_parent": str(TMP),
        "profile_dir": profile,
        "label": args.label,
        "binary_sha256": sha256(binary),
        "cargo_lock_sha256": sha256(ROOT / "Cargo.lock"),
    }
    raw = run(binary, args.load)
    if raw["debug_assertions"] != args.debug or raw["inputs"]["load"] != args.load:
        raise ValueError("unexpected build or workload; rebuild the p21 example")
    print(
        json.dumps({"environment": environment, "summary": summarize(raw), "raw": raw})
    )


if __name__ == "__main__":
    main()
