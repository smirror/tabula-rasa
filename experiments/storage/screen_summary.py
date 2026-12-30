"""Summarize one external drive's short qualifier. Never pool drives or 448 trials."""

import argparse
import json
import statistics as stats
from pathlib import Path

from selection import MODES, WIDTHS

CONTROLS = {"sqlite", "sqlite-full"}
FSYNC = {"sqlite", "rocksdb", "lmdb"}
ROUNDS = (1, 2, 3)


def check(value, key):
    if not value:
        raise ValueError(key)


def read(folder):
    config = json.loads((folder / "settings.json").read_text())
    series, hashes, errors = {}, {}, []
    elapsed = 0
    binary = None
    names = ["sync", "sync-screen"]
    if (folder / "sync-screen-cont.jsonl").exists():
        names.extend(["sync-screen-cont", "sync-screen-tail"])
    for name in names:
        rows = list(
            map(json.loads, (folder / f"{name}.jsonl").read_text().splitlines())
        )
        guard = list(
            map(json.loads, (folder / f"{name}.guard.jsonl").read_text().splitlines())
        )
        run = rows[0]
        binary = binary or run["bin_sha256"]
        check(run["bin_sha256"] == binary and run["phase"] == "sync", name)
        if name != "sync":
            elapsed += rows[-1].get("finished", guard[-1]["time"]) - run["started"]
        for r in rows:
            if r["event"] in ("failure", "busy"):
                errors.append(
                    (r["spec"]["mode"], r["round"], r.get("stderr", "").strip())
                )
                continue
            if r["event"] != "cell":
                continue
            spec = r["spec"]
            m, w = spec["mode"], spec["w"]
            if [spec["limit"], spec["wait_us"]] != config.get(m, [1, 0]):
                check(name == "sync" and m in config and w == 1, spec)
                continue
            key = m, w, spec["independent"], r["round"]
            check(key not in series and r["verified"], key)
            check((spec["n"], spec["k"]) == (40000, 2), key)
            check((w, spec["steps"]) in ((1, 32), (16, 8)), key)
            check(hashes.setdefault(w, r["sha256"]) == r["sha256"], key)
            check(
                len(r["samples_ns"]) == w
                and all(len(a) == spec["steps"] for a in r["samples_ns"]),
                key,
            )
            samples = sorted(ns for a in r["samples_ns"] for ns in a)
            check(
                len(samples) == r["records"]
                and samples[(95 * len(samples) - 1) // 100] == r["p95_ns"],
                key,
            )
            check(max(r["writer_elapsed_ns"]) == r["elapsed_ns"], key)
            check(not any(v["errors"] for v in r["meter"].values()), key)
            kind = "fsync" if m in FSYNC else "fullfsync"
            check(r["meter"][kind]["calls"] > 0, key)
            series[key] = (
                len(samples) * 1e9 / r["elapsed_ns"],
                r["p95_ns"] / 1e6,
                r["wall_s"] - r["elapsed_ns"] / 1e9,
            )
    return series, hashes, errors, elapsed


def summary(series, mode, independent):
    # W1 has one database. It is a common baseline, not an independent parallel run.
    def paired(m):
        return [
            series.get((m, w, independent and w > 1, rnd))
            for w in (1, 16)
            for rnd in ROUNDS
        ]

    mine = paired(mode)
    if None in mine:
        return {"incomplete": True, "valid": sum(x is not None for x in mine)}
    ratios = {}
    for other in MODES:
        if other == mode or (other in FSYNC) != (mode in FSYNC):
            continue
        theirs = paired(other)
        if None in theirs:
            continue
        slowest_margin = max(a[0] / b[0] for a, b in zip(mine, theirs))
        smallest_tail = min(a[1] / b[1] for a, b in zip(mine, theirs))
        if slowest_margin <= 0.8 and smallest_tail >= 1.25:
            ratios[other] = (slowest_margin, smallest_tail)
    return {
        "w1": list(map(stats.median, zip(*mine[:3]))),
        "w16": list(map(stats.median, zip(*mine[3:]))),
        "screen_flags": ratios if mode not in CONTROLS else {},
    }


def projection(row, steps):
    # Planning estimate only. Hold W16 throughput for W4/8/16/32; do not extrapolate failed cells.
    if "incomplete" in row:
        return None
    seconds = 0
    for w in WIDTHS if steps == 448 else (4,):
        rate, _, overhead = row["w1" if w == 1 else "w16"]
        seconds += 3 * (w * steps / rate + overhead)
    return seconds


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    series, hashes, errors, elapsed = read(parser.parse_args().folder)
    print(json.dumps({"hashes": hashes, "failed_attempts": errors, "seconds": elapsed}))
    for independent in (False, True):
        for mode in MODES:
            row = summary(series, mode, independent)
            print(
                json.dumps(
                    dict(
                        mode=mode,
                        independent=independent,
                        **row,
                        common_seconds=projection(row, 448),
                        long_seconds=None if independent else projection(row, 4096),
                    )
                )
            )


if __name__ == "__main__":
    main()
