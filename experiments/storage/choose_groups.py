"""Validate each trial and choose Group Commit settings per the archived plan.

https://github.com/smirror/tabula-rasa/issues/28#issuecomment-8211249433
"""

import argparse
import itertools
import json
import math
import statistics
from pathlib import Path

from selection import GROUPS


def require(ok, message):
    if not ok:
        raise ValueError(message)


def p95(samples):
    return sorted(samples)[math.ceil(len(samples) * 0.95) - 1]


def read_trials(paths):
    cells = {}
    binaries = set()
    traces = {}
    for path in paths:
        with path.open() as stream:
            rows = [json.loads(line) for line in stream]
        require(
            rows[0]["phase"] == "tune" and rows[-1]["event"] == "end",
            f"incomplete tuning: {path}",
        )
        binaries.add(rows[0]["bin_sha256"])
        for row in rows:
            if row["event"] != "cell":
                continue
            s = row["spec"]
            w = s["w"]
            key = (s["mode"], s["limit"], s["wait_us"], w, row["round"])
            require(key not in cells and not s["independent"] and row["verified"], key)
            require((s["n"], s["k"], s["steps"]) == (40000, 2, 64), key)
            require(traces.setdefault(w, row["sha256"]) == row["sha256"], key)
            series = row["samples_ns"]
            require([len(a) for a in series] == [64] * w, key)
            syncs = row["meter"]["fullfsync"]["calls"]
            if s["mode"] in GROUPS:
                counters = row["after"][0]
                sizes = counters["batch_sizes"]
                require(
                    sum(int(k) * v for k, v in sizes.items())
                    == w * 64
                    == counters["committed"],
                    key,
                )
                require(
                    max(map(int, sizes)) <= s["limit"] and not counters["errors"], key
                )
                require(syncs >= counters["batches"], key)
            else:
                require(syncs >= w * 64, key)
            require(not any(v["errors"] for v in row["meter"].values()), key)
            total = row["writer_elapsed_ns"]
            require(len(total) == w and max(total) == row["elapsed_ns"], key)
            cells[key] = {
                "per_s": 1e9 * w * 64 / row["elapsed_ns"],
                "p95": p95(list(itertools.chain.from_iterable(series))),
                "worst95": max(map(p95, series)),
                "skew": max(total) / statistics.median(total),
            }
    require(len(binaries) == 1, "mixed executables")
    return cells


def choose(cells, mode):
    outcomes = []
    for limit, wait in itertools.product([4, 16, 32], [0, 100, 300]):
        ratios = {}
        fair = True
        for w in [1, 16, 32]:
            control = mode.removesuffix("-group")
            pairs = [
                (cells[mode, limit, wait, w, r], cells[control, 1, 0, w, r])
                for r in [1, 2, 3]
            ]
            ratios[w] = {
                k: statistics.median(a[k] / b[k] for a, b in pairs)
                for k in ("per_s", "p95", "worst95")
            }
            fair &= all(a["skew"] <= 2 for a, _ in pairs)
        eligible = fair and all(
            v["per_s"] >= 0.90 and max(v["p95"], v["worst95"]) <= 1.10
            for v in ratios.values()
        )
        score = math.sqrt(ratios[16]["per_s"] * ratios[32]["per_s"])
        outcomes.append(
            {
                "limit": limit,
                "wait_us": wait,
                "eligible": eligible,
                "score": score,
                "ratios": ratios,
            }
        )
    best = max(
        (x for x in outcomes if x["eligible"]),
        key=lambda x: (x["score"], -x["wait_us"], -x["limit"]),
        default=None,
    )
    settings = [best["limit"], best["wait_us"]] if best else [16, 0]
    return settings, {"diagnostic_only": best is None, "candidates": outcomes}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", nargs="+", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    cells = read_trials(args.input)
    require(len(cells) == 198, "expected 198 cells including standalone controls")
    config = {}
    report = {}
    for mode in GROUPS:
        config[mode], report[mode] = choose(cells, mode)
    with args.output.open("x") as f:
        json.dump(config, f)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
