"""Run one-factor RocksDB comparisons; stdout includes raw samples and totals."""

import argparse
import json
import os
import platform
import subprocess
import tempfile
from pathlib import Path

from p21_baseline import ROOT, sha256, stats


def run(binary, files, history, workers, rounds):
    inputs = {
        "files": files,
        "seed_commits": history,
        "workers": workers,
        "rounds_per_branch": rounds,
    }
    with (
        tempfile.TemporaryDirectory(prefix="p23-", dir=ROOT / "target") as work,
        tempfile.TemporaryFile(dir=work) as out,
        subprocess.Popen(
            [binary, *map(str, (files, history, workers, rounds))],
            cwd=work,
            env=dict(os.environ, TMPDIR=work, TMP=work, TEMP=work),
            stdout=out,
        ) as proc,
    ):
        # wait4 reports this child alone, not the maximum across previous cells.
        _, status, usage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        if proc.returncode:
            raise subprocess.CalledProcessError(proc.returncode, proc.args)
        out.seek(0)
        raw = json.load(out)
    rows = raw["rows"]
    if raw["debug_assertions"] or len(rows) != rounds * 2:
        raise ValueError("expected a complete release trial")
    latency = {}
    for phase in rows[0]["ns"]:
        s = stats(row["ns"][phase] for row in rows)
        latency[phase] = {k: s[k] for k in ("count", "p50_ms", "p95_ms")}
    return {
        "inputs": inputs,
        "peak_rss_bytes": usage.ru_maxrss
        * (1 if platform.system() == "Darwin" else 1024),
        "latency": latency,
        "records": latency["record"]["count"],
        "adoptions": latency["adopt"]["count"],
        "delta_totals": {
            key: sum(row["delta"][key] for row in rows)
            for key in ("transferred", "reused", "payload_bytes", "manifest_bytes")
        },
        "work_totals": {
            phase: {
                key: sum(row["work"][phase][key] for row in rows)
                for key in (
                    "closure_files",
                    "commit_reads",
                    "node_reads",
                    "object_bytes_read",
                )
            }
            for phase in rows[0]["work"]
        },
        "raw": raw,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary", type=Path, default=ROOT / "target/release/examples/p23"
    )
    parser.add_argument("--label", required=True)
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve()
    cells = [(32, 2, 1), (256, 2, 1), (32, 32, 1), (32, 2, 2)]
    rounds = 1 if args.smoke else 10
    print(
        json.dumps(
            {
                "label": args.label,
                "platform": platform.platform(),
                "binary_sha256": sha256(binary),
                "changed_files": 1,
                "file_bytes": 1024,
                "cells": [run(binary, *cell, rounds) for cell in cells],
            }
        )
    )


if __name__ == "__main__":
    main()
