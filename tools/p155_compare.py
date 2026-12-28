"""Rotate representation order. Keep raw request timings and derive paired summaries."""

import argparse
import hashlib
import json
import math
import os
import resource
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

MODES = ["tree", "cp8", "cp32", "lazy", "patch", "append"]
METRICS = ["wall_ns", "cpu_ns", "read_bytes", "write_bytes", "syncs"]


def stage_totals(stages):
    return [
        sum(s["wall_ns"] for s in stages),
        sum(s["cpu_ns"] for s in stages),
        *(
            sum(s["sqlite_vfs"][key] + s["append_io"][i] for s in stages)
            for i, key in [(1, "read_bytes"), (3, "write_bytes"), (4, "syncs")]
        ),
    ]


def summarize(data):
    cell = data["cell"]
    w = cell["width"]
    workers = data["workers"]
    assert len(workers) == w
    assert data["verified_per_worker"]["versions"] == cell["history"] + 4
    stages = [stage for worker in workers for stage in worker["stages"]]
    records = [s for s in stages if s["op"] == "record"]
    assert len(records) == cell["history"] * w == data["recording"]["count"]
    assert all(s["sqlite_vfs"]["syncs"] + s["append_io"][4] >= 1 for s in records)
    elapsed = sorted(s["wall_ns"] for s in records)
    row = {
        "p50": elapsed[(len(elapsed) - 1) // 2],
        "p95": elapsed[math.ceil(len(elapsed) * 0.95) - 1],
        "rate": data["recording"]["records_per_second"],
        "sparse_bytes": sum(x["sparse_bytes"] for x in workers) / w,
        "span": max(s["start_ns"] + s["wall_ns"] for s in stages)
        - min(s["start_ns"] for s in stages),
        "full_snapshots": data["verified_per_worker"]["full_snapshots"],
    }
    for key in ("history_bytes", "merged_bytes", "rebuilt_bytes"):
        row[key] = sum(sum(x[key].values()) for x in workers) / w
    groups = {
        "all": stages,
        "post_seed": [s for s in stages if s["op"] not in ("create", "seed")],
        "combine": [s for s in stages if s["op"].startswith(("compare_", "merge"))],
        "cold": [s for s in stages if s["op"].startswith("cold_")],
    }
    for s in stages:
        groups.setdefault(s["op"], []).append(s)
    for name, steps in groups.items():
        for key, v in zip(METRICS, stage_totals(steps), strict=True):
            row[f"{name}_{key}"] = v / w
    return row


def compare(binary, out, n, h, w, reps):
    out.mkdir(exist_ok=False)
    info = {
        "revision": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True
        ).strip(),
        "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "cell": [n, h, w],
        "repetitions": reps,
    }
    (out / "version.json").write_text(json.dumps(info, indent=2))
    trials = []
    for i in range(reps):
        order = MODES[i % len(MODES) :] + MODES[: i % len(MODES)]
        rows = {}
        for mode in order:
            assert shutil.disk_usage(out).free > 10 * 2**30
            raw = out / f"{i}-{mode}.json"
            with (
                tempfile.TemporaryDirectory(dir=out.resolve()) as scratch,
                raw.open("x") as log,
                (out / "stderr.txt").open("a") as err,
            ):
                subprocess.run(
                    [binary, mode, str(n), str(h), str(w)],
                    check=True,
                    timeout=180,
                    env={**os.environ, "TMPDIR": scratch},
                    cwd=scratch,
                    stdout=log,
                    stderr=err,
                )
            assert not Path(scratch).exists()
            data = json.loads(raw.read_text())
            assert data["cell"] == {"mode": mode, "n": n, "history": h, "width": w}
            rows[mode] = summarize(data)
        assert len({row["sparse_bytes"] for row in rows.values()}) == 1
        trials.append(rows)
        with (out / "resources.jsonl").open("a") as stats:
            print(
                json.dumps(
                    {
                        "trial": i,
                        "load": os.getloadavg(),
                        "max_child_rss": resource.getrusage(
                            resource.RUSAGE_CHILDREN
                        ).ru_maxrss,
                        "free": shutil.disk_usage(out).free,
                    }
                ),
                file=stats,
            )
        (out / "trials.json").write_text(json.dumps(trials, indent=2))
    result = {}
    for mode in MODES:
        summary = {}
        for key in trials[0][mode]:
            vals = [t[mode][key] for t in trials]
            summary[key] = statistics.median(vals)
            if len(vals) > 1 and statistics.mean(vals):
                summary[key + "_cv"] = (
                    statistics.stdev(vals) / statistics.mean(vals) * 100
                )
            if all(t["tree"][key] for t in trials):
                ratios = [t[mode][key] / t["tree"][key] for t in trials]
                summary[key + "_ratio"] = statistics.median(ratios)
                summary[key + "_wins"] = sum(
                    (x > 1 if key == "rate" else x < 1) for x in ratios
                )
        result[mode] = summary
        print(
            mode,
            *(
                round(summary[key] / 1000, 1)
                for key in [
                    "p50",
                    "p95",
                    "cold_wall_ns",
                    "post_seed_wall_ns",
                    "all_wall_ns",
                ]
            ),
            round(summary["rate"]),
            flush=True,
        )
    (out / "summary.json").write_text(json.dumps(result, indent=2))


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("out", type=Path)
    for name in ["n", "history", "width", "trials"]:
        p.add_argument(name, type=int)
    args = p.parse_args()
    compare(
        Path("target/release/examples/p155").resolve(),
        args.out,
        args.n,
        args.history,
        args.width,
        args.trials,
    )
