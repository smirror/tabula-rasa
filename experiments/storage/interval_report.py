"""Export synchronized RocksDB maintenance intervals from one selection.py run."""

import argparse
import csv
import json
import sys
from pathlib import Path

from choose_groups import p95, require
from long_report import STEPS, WIDTH, WINDOW, natural

COUNT = WIDTH * WINDOW
COUNTERS = (
    "compactions",
    "compaction_read_bytes",
    "compaction_write_bytes",
    "flush_write_bytes",
)
TOTALS = ("logical_bytes", "device_bytes", "elapsed_ns")


def snapshot(stats):
    require(
        isinstance(stats, dict)
        and "error" not in stats
        and stats.keys() >= {*COUNTERS, "wal_syncs"}
        and all(map(natural, stats.values())),
        "invalid RocksDB counters",
    )
    return stats


def intervals(cell):
    spec = cell["spec"]
    require(
        spec["mode"] == "rocksdb"
        and spec["independent"] is False
        and (spec["n"], spec["k"], spec["w"], spec["steps"]) == (40000, 2, WIDTH, STEPS)
        and (spec["limit"], spec["wait_us"]) == (1, 0)
        and all(natural(spec[k]) for k in ("n", "k", "w", "steps", "limit", "wait_us"))
        and cell["verified"] is True
        and natural(cell["records"])
        and cell["records"] == WIDTH * STEPS
        and "windows" not in cell
        and "writer_elapsed_ns" not in cell,
        "expected verified shared RocksDB interval cell",
    )
    meter = cell["meter"]
    require(
        all(natural(m["errors"]) and not m["errors"] for m in meter.values())
        and natural(meter["fsync"]["calls"])
        and meter["fsync"]["calls"] >= WIDTH * STEPS,
        "invalid sync meter",
    )
    samples = cell["samples_ns"]
    require(
        len(samples) == WIDTH
        and all(
            isinstance(s, list) and len(s) == STEPS and all(map(natural, s))
            for s in samples
        ),
        "invalid writer samples",
    )
    (before,) = cell["before"]
    (after,) = cell["after"]
    previous = snapshot(before)
    totals = dict.fromkeys(TOTALS, 0)
    rows = []
    for step, window in zip(
        range(WINDOW, STEPS + 1, WINDOW), cell["intervals"], strict=True
    ):
        require(natural(window["step"]) and window["step"] == step, "unexpected step")
        for key in TOTALS:
            require(natural(window[key]), f"invalid interval {key}")
            totals[key] += window[key]
        logical, device, elapsed = (window[k] for k in TOTALS)
        chunks = [s[step - WINDOW : step] for s in samples]
        require(
            logical and all(0 < sum(c) <= elapsed for c in chunks),
            "invalid interval bytes or timing",
        )
        current = snapshot(window["stats"])
        require(current.keys() == previous.keys(), "changed counter set")
        delta = {k: current[k] - previous[k] for k in current}
        require(min(delta.values()) >= 0, "counter regression")
        require(delta["wal_syncs"] == COUNT, "WAL coverage mismatch")
        previous = current
        rows.append(
            {
                "round": cell["round"],
                "step": step,
                "logical_bytes": logical,
                "device_bytes": device,
                "amp": device / logical,
                "elapsed_ns": elapsed,
                "rate": COUNT * 1e9 / elapsed,
                "p95_ns": p95([ns for chunk in chunks for ns in chunk]),
                **{k: delta[k] for k in COUNTERS},
            }
        )
    require(snapshot(after) == previous, "final snapshot mismatch")
    for key, total in totals.items():
        require(natural(cell[key]) and cell[key] == total, f"inconsistent {key}")
    for key in ("compactions", "flush_write_bytes"):
        require(
            any(r[key] for r in rows[1:-1]), f"missing pre/at/post evidence for {key}"
        )
    return rows


def report(lines, output):
    run, *events, end = map(json.loads, lines)
    require(
        run["event"] == "run"
        and run["phase"] == "long"
        and run["build"]["rocks_maintenance"] is True
        and run["build"].get("intervals") is True
        and end["event"] == "end",
        "expected complete long maintenance run",
    )
    rounds = {}
    identities = set()
    for cell in events:
        if cell["event"] in ("fixture", "start"):
            continue
        require(cell["event"] == "cell", "unexpected event")
        rnd = cell["round"]
        require(
            natural(rnd) and rnd in (1, 2, 3) and rnd not in rounds, "invalid round"
        )
        require(
            isinstance(cell["sha256"], str) and cell["sha256"], "missing input hash"
        )
        rounds[rnd] = intervals(cell)
        identities.add((cell["sha256"], cell["logical_bytes"]))
    require(len(rounds) == 3 and len(identities) == 1, "incomplete or mixed run")
    writer = csv.DictWriter(output, rounds[1][0].keys(), lineterminator="\n")
    writer.writeheader()
    for rnd in sorted(rounds):
        writer.writerows(rounds[rnd])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("file", type=Path)
    args = parser.parse_args()
    try:
        with args.file.open() as stream:
            report(stream, sys.stdout)
    except (KeyError, TypeError, ValueError, AttributeError, OverflowError) as exc:
        parser.error(f"invalid interval run: {exc}")


if __name__ == "__main__":
    main()
