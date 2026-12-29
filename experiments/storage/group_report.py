"""Describe the saved tuning and direct controls; never select from the short screen."""

import argparse
import json
import statistics
from pathlib import Path

from choose_groups import choose, p95, read_trials, require
from selection import GROUPS


def details(row):
    spec = row["spec"]
    count = spec["steps"] * spec["w"]
    writers = row["writer_elapsed_ns"]
    samples = row["samples_ns"]
    require(count == row["records"] and len(writers) == len(samples) == spec["w"], spec)
    require(
        all(len(a) == spec["steps"] and sum(a) <= t for a, t in zip(samples, writers)),
        spec,
    )
    calls = row["meter"]["fullfsync"]["calls"]
    batches = None
    if spec["mode"] in GROUPS:
        stats = row["after"][0]
        sizes = stats["batch_sizes"]
        batches = stats["batches"]
        require(sum(sizes.values()) == batches and 0 < batches <= calls, spec)
        require(
            all(
                0 < int(n) <= min(spec["limit"], spec["w"]) and v > 0
                for n, v in sizes.items()
            ),
            spec,
        )
        require(
            sum(int(n) * v for n, v in sizes.items()) == count == stats["committed"],
            spec,
        )
        require(not stats["replays"] and not stats["errors"], spec)
    return {
        "rate": count * 1e9 / max(writers),
        "p95_ms": p95([ns for a in samples for ns in a]) / 1e6,
        "worst95_ms": max(map(p95, samples)) / 1e6,
        "skew": max(writers) / statistics.median(writers),
        "syncs": calls,
        "batch_mean": count / batches if batches else None,
        "writer_p95_ms": [p95(a) / 1e6 for a in samples],
        "writer_max_ms": [max(a) / 1e6 for a in samples],
        "writer_elapsed_ms": [ns / 1e6 for ns in writers],
    }


def report(folder):
    path = folder / "tune.jsonl"
    cells = read_trials([path])
    require(len(cells) == 198, "incomplete tuning")
    saved = json.loads((folder / "settings.json").read_text())
    selected = {m: choose(cells, m) for m in GROUPS}
    require(
        {m: result[0] for m, result in selected.items()} == saved, "settings mismatch"
    )
    with path.open() as stream:
        rows = [r for r in map(json.loads, stream) if r["event"] == "cell"]
    for mode in GROUPS:
        direct = mode.removesuffix("-group")
        for w in (1, 16, 32):
            outcomes = {}
            for r in rows:
                s = r["spec"]
                if s["mode"] not in (mode, direct) or s["w"] != w:
                    continue
                if [s["limit"], s["wait_us"]] != saved.get(s["mode"], [1, 0]):
                    continue
                outcomes[s["mode"], r["round"]] = details(r)
            pairs = [
                {"round": i, "direct": outcomes[direct, i], "group": outcomes[mode, i]}
                for i in (1, 2, 3)
            ]
            yield {
                "mode": mode,
                "width": w,
                "settings": saved[mode],
                "diagnostic_only": selected[mode][1]["diagnostic_only"],
                "pairs": pairs,
            }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    for result in report(parser.parse_args().folder):
        print(json.dumps(result))
