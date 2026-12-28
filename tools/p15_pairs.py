"""Independent stores. Preserve each execution's raw records, including failures."""

import argparse
import hashlib
import itertools
import json
import math
import os
import platform
import resource
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path


def pct(x, p=50):
    return sorted(x)[math.ceil(len(x) * p / 100) - 1]


def parse(path, n, k, w, rounds):
    data = [json.loads(line) for line in path.read_text().splitlines()]
    trial = data[-1]
    assert trial["op"] == "trial" and not trial["verification_errors"]
    assert trial["cell"] == {
        "api": "p9",
        "n": n,
        "k": k,
        "w": w,
        "rounds": rounds,
        "trials": 1,
    }
    rows = data[1:-1]
    assert {(r["who"], r["i"]) for r in rows} == set(
        itertools.product(range(w), range(rounds))
    )
    assert all(not r["error"] and r["stages"]["file_reads"] == 2 * k for r in rows)
    assert (
        len(rows) == trial["completed"] == w * rounds
        and trial["failed"] == trial["skipped"] == 0
    )
    stats = {
        key: trial[key]
        for key in ("completed", "skipped", "failed", "wall_us", "setup_us")
    }
    stats["rate"] = len(rows) * 1e6 / trial["wall_us"]
    for label in ("first", "steady"):
        part = [r for r in rows if r["first"] == (label == "first")]
        elapsed = [r["elapsed_us"] for r in part]
        metrics = {"p50": pct(elapsed), "p95": pct(elapsed, 95)}
        for group, keys in (
            (None, ["cpu_us"]),
            (
                "sqlite_vfs",
                [
                    "reads",
                    "read_bytes",
                    "read_ns",
                    "writes",
                    "write_bytes",
                    "write_ns",
                    "syncs",
                    "sync_ns",
                ],
            ),
            ("stats", ["lock_wait_us", "record_lock_us", "record_prepare_us"]),
            ("stages", ["read_us", "reread_us", "edit_us"]),
        ):
            for key in keys:
                values = [(r[group] if group else r)[key] for r in part]
                metrics[key] = pct(values)
                metrics["total_" + key] = sum(values)
        stats[label] = metrics
    return stats


def changes(rows):
    old, new = rows["base"], rows["new"]
    diff = {}
    for label in ("first", "steady"):
        for key in ("p50", "p95", "write_bytes", "writes", "cpu_us"):
            diff[label + "_" + key] = 100 * (1 - new[label][key] / old[label][key])
    diff["rate"] = 100 * (new["rate"] / old["rate"] - 1)
    return diff


def run(args, root, out):
    bins = {"base": args.base.resolve(), "new": args.new.resolve()}
    info = {
        "mode": args.mode,
        "platform": platform.platform(),
        "cpu": os.cpu_count(),
        "revision": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True
        ).strip(),
        "diff": subprocess.check_output(
            ["git", "diff", "HEAD", "--", "src", "Cargo.toml", "Cargo.lock"], text=True
        ),
        "binaries": {
            v: hashlib.sha256(p.read_bytes()).hexdigest() for v, p in bins.items()
        },
    }
    (out / "versions.json").write_text(json.dumps(info, indent=2))
    if args.mode == "matrix":
        cells = itertools.product((4000, 40000, 400000), (1, 2, 10), (1, 4, 16))
        rounds = 21
    elif args.mode == "followup":
        cells = [(4000, 2, 16), (40000, 1, 4), (400000, 10, 1)] * 7
        rounds = 21
    else:
        cells = [(40000, 2, 16)] * (7 if args.mode == "main" else 3)
        rounds = 41
    pairs = []
    for i, (n, k, w) in enumerate(cells):
        rows = {}
        for v in ("base", "new") if i % 2 == 0 else ("new", "base"):
            free = shutil.disk_usage(root).free
            assert free > 10 * 2**30
            path = out / f"{i:02}-{v}.jsonl"
            cmd = [
                bins[v],
                str(n),
                str(k),
                str(w),
                "--api",
                "p9",
                "--trials",
                "1",
                "--rounds",
                str(rounds),
            ]
            with path.open("x") as f, (out / "stderr.txt").open("a") as log:
                subprocess.run(
                    cmd,
                    cwd=root,
                    env={
                        **os.environ,
                        "P9_SEED": str(root / f"seed-{n}"),
                        "TMPDIR": str(root),
                    },
                    check=True,
                    timeout=240,
                    stdout=f,
                    stderr=log,
                )
            rows[v] = parse(path, n, k, w, rounds)
            rows[v].update(
                free=free,
                load=os.getloadavg(),
                max_child_rss=resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
            )
        delta = changes(rows)
        pair = {"n": n, "k": k, "w": w, **rows, "gain": delta}
        pairs.append(pair)
        (out / "pairs.json").write_text(json.dumps(pairs, indent=2))
        print(
            i,
            n,
            k,
            w,
            "p50 p95 rate writes gains%",
            *(
                round(delta[key], 1)
                for key in ("steady_p50", "steady_p95", "rate", "steady_writes")
            ),
            flush=True,
        )
    if args.mode == "followup":
        for offset in range(3):
            summary = {
                key: round(
                    statistics.median(p["gain"][key] for p in pairs[offset::3]), 2
                )
                for key in (
                    "first_p50",
                    "first_p95",
                    "first_write_bytes",
                    "first_cpu_us",
                    "steady_p50",
                )
            }
            print(offset, summary)
    if args.mode in ("main", "tune"):
        med = {
            key: statistics.median(p["gain"][key] for p in pairs)
            for key in pairs[0]["gain"]
        }
        wins = sum(
            1 for p in pairs if p["gain"]["steady_p50"] > 0 and p["gain"]["rate"] > 0
        )
        passed = (
            len(pairs) == 7
            and wins >= 5
            and med["steady_p50"] >= 15
            and med["rate"] >= 15
            and med["steady_p95"] >= -15
        )
        print(
            "paired medians",
            {k: round(v, 2) for k, v in med.items()},
            "wins",
            wins,
            "main passed" if passed else "not a pass",
        )
        if args.mode == "main":
            assert passed


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", choices=["tune", "main", "matrix", "followup"])
    ap.add_argument("out", type=Path)
    ap.add_argument("--base", type=Path, default=Path("target/p12-15/p11-record"))
    ap.add_argument(
        "--new", type=Path, default=Path("target/release/examples/p9_record")
    )
    args = ap.parse_args()
    args.out.mkdir(exist_ok=False)
    with tempfile.TemporaryDirectory(dir=args.out.resolve()) as d:
        run(args, Path(d), args.out)
    assert not Path(d).exists()
