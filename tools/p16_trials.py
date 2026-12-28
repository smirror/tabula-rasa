"""Serial P16 comparison with a fresh disposable hub per workload."""

import argparse
import hashlib
import json
import os
import resource
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path


def run(binary, args, out):
    with tempfile.TemporaryDirectory(dir=out) as scratch:
        result = subprocess.run(
            [binary, *args],
            cwd=scratch,
            env={**os.environ, "TMPDIR": scratch},
            stdout=subprocess.PIPE,
            check=True,
            timeout=90,
            text=True,
        )
    assert not Path(scratch).exists()
    return [json.loads(row) for row in result.stdout.splitlines()]


def measure(out, reps, cases):
    out.mkdir(exist_ok=False)
    setup = {
        "revision": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True
        ).strip(),
        "cases": {
            key: [str(binary), args, hashlib.sha256(binary.read_bytes()).hexdigest()]
            for key, (binary, args) in cases.items()
        },
    }
    (out / "version.json").write_text(json.dumps(setup, indent=2))
    samples = {}
    for i in range(reps):
        keys = list(cases)
        for key in keys[i % len(keys) :] + keys[: i % len(keys)]:
            assert shutil.disk_usage(out).free > 10 * 2**30
            rows = run(*cases[key], out)
            with (out / f"{key}.jsonl").open("a") as log:
                for row in rows:
                    print(json.dumps({"trial": i, **row}), file=log)
                    if "attempts" not in row:
                        continue
                    n = sum(t["adopted"] for t in row["requests"])
                    assert n == (9 if row["mode"] == "mixed" else 16)
                    assert len(row["attempts"]) == 1 + (row["mode"] == "race")
                    vals = {"wall": row["wall_us"]}
                    for j, attempt in enumerate(row["attempts"]):
                        for k, v in attempt.items():
                            vals[f"{j}_{k}"] = v
                    for k, v in vals.items():
                        samples.setdefault((key, row["mode"], k), []).append(v)
            with (out / "resources.jsonl").open("a") as stats:
                print(
                    json.dumps(
                        {
                            "trial": i,
                            "case": key,
                            "load": os.getloadavg(),
                            "max_child_rss": resource.getrusage(
                                resource.RUSAGE_CHILDREN
                            ).ru_maxrss,
                            "free": shutil.disk_usage(out).free,
                        }
                    ),
                    file=stats,
                )
    for key, values in samples.items():
        assert len(values) == reps
        if key[2] != "wall" and key[1] != "race":
            continue
        print(
            *key,
            statistics.median(values),
            round(100 * statistics.stdev(values) / statistics.mean(values), 2)
            if len(values) > 1 and statistics.mean(values)
            else None,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("out", type=Path)
    parser.add_argument("reps", type=int)
    parser.add_argument("cases", nargs="+", help="label=binary[:arg...]")
    args = parser.parse_args()
    runs = {}
    for arg in args.cases:
        label, command = arg.split("=", 1)
        executable, *params = command.split(":")
        assert label.replace("-", "").isalnum() and label not in runs
        runs[label] = Path(executable).resolve(), params
    measure(args.out.resolve(), args.reps, runs)
