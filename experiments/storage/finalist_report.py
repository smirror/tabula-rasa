"""Collect verified RocksDB/Fjall cells, preserving each original, not a cross-tier rank."""

import argparse
import csv
import hashlib
import itertools
import json
import sys
from pathlib import Path
from statistics import median

import long_report
from paired_report import percentile, require
from selection import FINALISTS, WIDTHS


def expected(modes=FINALISTS):
    for mode in modes:
        for w, independent in itertools.product(WIDTHS, (False, True)):
            yield "common", mode, 40000, 2, w, independent
        for n, k, independent in itertools.product(
            (4000, 400000), (1, 10), (False, True)
        ):
            yield "scale", mode, n, k, 1, independent
        yield "long", mode, 40000, 2, 4, False
    yield "maintenance", "rocksdb", 40000, 2, 4, False


def observe(row, phase):
    spec = row["spec"]
    w, steps = spec["w"], spec["steps"]
    require(steps == (4096 if phase in ("long", "maintenance") else 448), spec)
    times, samples = row["writer_elapsed_ns"], row["samples_ns"]
    require(
        row["verified"]
        and len(times) == len(samples) == w
        and max(times) == row["elapsed_ns"],
        spec,
    )
    require(
        all(
            len(a) == steps and 0 < sum(a) <= t and min(a) >= 0
            for a, t in zip(samples, times)
        ),
        spec,
    )
    pooled = sorted(itertools.chain.from_iterable(samples))
    require(len(pooled) == row["records"] == w * steps, spec)
    meter = row["meter"]
    grouped = spec["mode"] == "fjall-group"
    sync = meter["fullfsync" if grouped else "fsync"]
    require(sync["calls"] > 0 and not any(x["errors"] for x in meter.values()), spec)
    stores = w if spec["independent"] else 1
    require(len(row["after"]) == len(row["before"]) == stores, spec)
    if not grouped:
        wal = [
            end["wal_syncs"] - start["wal_syncs"]
            for start, end in zip(row["before"], row["after"])
        ]
        require(wal == [w * steps // stores] * stores, "WAL coverage mismatch")
        require(sync["calls"] >= sum(wal), "insufficient fsync calls")
    else:
        for stat in row["after"]:
            hist = stat["batch_sizes"]
            require(
                sum(int(k) * v for k, v in hist.items())
                == stat["committed"]
                == w * steps // stores
                and sum(hist.values()) == stat["batches"]
                and max(map(int, hist)) <= min(w // stores, spec["limit"])
                and not stat["errors"]
                and not stat["replays"],
                spec,
            )
        require(sum(x["batches"] for x in row["after"]) <= sync["calls"], spec)
    result = {f"p{p}_ns": percentile(pooled, p) for p in (50, 95, 99)} | {
        "max_ns": pooled[-1]
    }
    require(all(row[k] == v for k, v in result.items()), spec)
    result.update(
        {
            k: row[k]
            for k in (
                "cpu_us",
                "peak_rss_bytes",
                "logical_bytes",
                "device_bytes",
                "bytes",
                "allocated_bytes",
                "reopen_sum_us",
                "load_sum_us",
                "setup_us",
            )
        }
    )
    result.update(
        rate=len(pooled) * 1e9 / max(times),
        worst95_ns=max(percentile(sorted(a), 95) for a in samples),
        skew=max(times) / median(times),
        amp=row["device_bytes"] / row["logical_bytes"],
        sync_calls=sync["calls"],
        sync_ns=sync["ns"],
    )
    if steps == 4096:
        detail = long_report.details(row)
        field = "compactions_completed" if grouped else "compactions"
        result["worker_passes" if grouped else "compactions"] = (
            detail["maintenance_after"][field] - detail["maintenance_before"][field]
        )
    if not grouped:
        result["wal_syncs"] = sum(wal)
    return result


def collect(paths, settings, modes=FINALISTS):
    data, fixtures, bins, manifest = {}, {}, {}, {}
    valid = set(expected(modes))
    for path in paths:
        with path.open("rb") as stream:
            manifest[path.name] = hashlib.file_digest(stream, "sha256").hexdigest()
        with path.open() as stream:
            run = json.loads(next(stream))
            require(run["event"] == "run", path)
            probe = run["build"].get("rocks_maintenance", False)
            phase = "maintenance" if probe else run["phase"]
            require(not probe or run["phase"] == "long", path)
            ident = (
                run["bin_sha256"],
                run["lock_sha256"],
                run["meter_sha256"],
                run["os"],
            )
            require(bins.setdefault(probe, ident) == ident, "mixed builds")
            for row in map(json.loads, stream):
                if row["event"] != "cell" or row["spec"]["mode"] not in modes:
                    continue
                spec = row["spec"]
                key = (
                    phase,
                    *(spec[k] for k in ("mode", "n", "k", "w", "independent")),
                )
                rnd = row["round"]
                require(
                    key in valid
                    and rnd in (1, 2, 3)
                    and rnd not in data.setdefault(key, {}),
                    key,
                )
                require(
                    [spec["limit"], spec["wait_us"]]
                    == settings.get(spec["mode"], [1, 0]),
                    key,
                )
                shape = key[2:5] + (spec["steps"],)
                identity = (row["sha256"], row["logical_bytes"])
                require(fixtures.setdefault(shape, identity) == identity, "mixed input")
                data[key][rnd] = observe(row, phase)
    require(all(set(data.get(k, {})) == {1, 2, 3} for k in valid), "incomplete drive")
    return {
        "manifest": manifest,
        "cells": [
            {
                "key": key,
                "rounds": data[key],
                "median": {
                    k: median(r[k] for r in data[key].values()) for k in data[key][1]
                },
            }
            for key in expected(modes)
        ],
    }


def write_csv(result, output):
    # Allowlist only numeric metrics and public conditions, never local paths.
    keys = sorted({name for cell in result["cells"] for name in cell["median"]})
    writer = csv.writer(output, lineterminator="\n")
    writer.writerow(
        ["phase", "mode", "files", "changes", "writers", "independent", "round", *keys]
    )
    for cell in result["cells"]:
        for rnd, metrics in sorted(cell["rounds"].items()):
            writer.writerow([*cell["key"], rnd, *(metrics.get(k) for k in keys)])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--rocks-only", action="store_true", help="HDD follow-up")
    parser.add_argument("--csv", action="store_true")
    args = parser.parse_args()
    folder = args.folder
    paths = sorted(
        p
        for pattern in ("common-w*", "scale*", "long*")
        for p in folder.glob(pattern + ".jsonl")
        if not p.name.endswith(".guard.jsonl")
    )
    modes = ("rocksdb",) if args.rocks_only else FINALISTS
    settings = (
        {} if args.rocks_only else json.loads((folder / "settings.json").read_text())
    )
    result = collect(paths, settings, modes)
    if args.csv:
        write_csv(result, sys.stdout)
    else:
        print(json.dumps(result, allow_nan=False))


if __name__ == "__main__":
    main()
