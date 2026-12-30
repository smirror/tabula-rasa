"""Read-only historical five-mode comparison; never schedule controls or choose adoption."""

import argparse
import json
from pathlib import Path
from statistics import median

from selection import GROUPS, WIDTHS

# Historical evidence predates the two-engine cut. Not selection.FINALISTS.
FINALISTS = ("sqlite", "sqlite-full", *GROUPS, "rocksdb")

CONTROLS = {"rocksdb": "sqlite", **dict.fromkeys(GROUPS, "sqlite-full")}
COSTS = (
    "p99_ns",
    "reopen_sum_us",
    "write_amp",
    "peak_rss_bytes",
    "bytes",
    "allocated_bytes",
)
ROUNDS = (1, 2, 3)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def settings(choice):
    result = {}
    for mode in GROUPS:
        entry = choice[mode]
        best = max(
            (c for c in entry["candidates"] if c["eligible"]),
            key=lambda c: (c["score"], -c["wait_us"], -c["limit"]),
            default=None,
        )
        require(entry["diagnostic_only"] is (best is None), f"invalid choice: {mode}")
        result[mode] = (best["limit"], best["wait_us"]) if best else (16, 0)
    return result


def percentile(ordered, p):
    return ordered[(len(ordered) * p - 1) // 100]


def metrics(row):
    s = row["spec"]
    w, mode = s["w"], s["mode"]
    samples, times = row["samples_ns"], row["writer_elapsed_ns"]
    require(row["verified"] is True and row["records"] == w * 448, "unverified")
    require(len(samples) == len(times) == w, "missing writer")
    for series, elapsed in zip(samples, times):
        require(
            len(series) == 448
            and all(type(n) is int and n >= 0 for n in series)
            and elapsed >= sum(series) > 0,
            "invalid writer samples",
        )
    require(max(times) == row["elapsed_ns"], "elapsed mismatch")
    meter = row["meter"]
    strong = mode in (*GROUPS, "sqlite-full")
    require(
        not any(v["errors"] for v in meter.values())
        and meter["fullfsync" if strong else "fsync"]["calls"] > 0
        and (strong or not meter["fullfsync"]["calls"]),
        "sync mismatch",
    )
    if mode in CONTROLS.values():
        for stage in ("before", "after"):
            require(
                len(row[stage]) == (w if s["independent"] else 1)
                and all(
                    a["journal_mode"] == "wal"
                    and a["synchronous"] == 2
                    and a["fullfsync"] == int(strong)
                    for a in row[stage]
                ),
                "SQLite settings mismatch",
            )
    if mode in GROUPS:
        stores = w if s["independent"] else 1
        require(len(row["after"]) == stores, "missing group counters")
        for a in row["after"]:
            sizes = a["batch_sizes"]
            require(
                not a["errors"]
                and not a["replays"]
                and all(
                    0 < int(k) <= min(w // stores, s["limit"]) and v > 0
                    for k, v in sizes.items()
                )
                and sum(sizes.values()) == a["batches"]
                and sum(int(k) * v for k, v in sizes.items())
                == a["committed"]
                == w * 448 // stores,
                "group counters mismatch",
            )
        require(
            sum(a["batches"] for a in row["after"]) <= meter["fullfsync"]["calls"],
            "missing batch sync",
        )
    pooled = sorted(n for series in samples for n in series)
    result = {f"p{p}_ns": percentile(pooled, p) for p in (50, 95, 99)}
    result.update(
        max_ns=pooled[-1],
        worst95_ns=max(percentile(sorted(a), 95) for a in samples),
        elapsed_ns=max(times),
        per_s=len(pooled) * 1e9 / max(times),
        skew=max(times) / median(times),
        write_amp=row["device_bytes"] / row["logical_bytes"],
    )
    for name in (
        "reopen_sum_us",
        "load_sum_us",
        "peak_rss_bytes",
        "bytes",
        "allocated_bytes",
    ):
        result[name] = row[name]
    require(all(v >= 0 for v in result.values()), "negative metric")
    return result


def collect(runs, config):
    identity, hashes, cells, busy = None, {}, {}, []
    logical = {}
    incomplete = []
    for name, rows in runs:
        rows = iter(rows)
        run = next(rows, {})
        require(run.get("event") == "run" and run["phase"] == "common", name)
        source = {
            k: run[k]
            for k in (
                "os",
                "commit",
                "bin_sha256",
                "meter_sha256",
                "meter_path",
                "lock_sha256",
            )
        }
        require(identity is None or identity == source, "mixed drive or build")
        identity = source
        fixture = pending = None
        ended = False
        for row in rows:
            event = row["event"]
            require(not ended, f"event after end: {name}")
            if event == "end":
                ended = True
                continue
            s = row["spec"]
            mode, w, independent = s["mode"], s["w"], s["independent"]
            require(
                mode in FINALISTS
                and type(w) is int
                and w in WIDTHS
                and type(independent) is bool
                and (s["n"], s["k"], s["steps"]) == (40000, 2, 448)
                and (s["limit"], s["wait_us"]) == config.get(mode, (1, 0)),
                f"unexpected spec: {s}",
            )
            if event == "fixture":
                fixture = w
                require(
                    not pending
                    and row["sha256"]
                    and hashes.setdefault(w, row["sha256"]) == row["sha256"],
                    "fixture mismatch",
                )
                continue
            key = mode, independent, w, row["round"]
            require(
                w == fixture and type(row["round"]) is int and row["round"] in ROUNDS,
                key,
            )
            if event == "start":
                require(
                    not pending and key not in cells,
                    f"duplicate or overlapping trial: {key}",
                )
                pending = key
                continue
            require(
                pending == key and event in ("cell", "busy"),
                f"unexpected {event}: {key}",
            )
            pending = None
            if event == "busy":
                busy.append(
                    {
                        "spec": s,
                        "round": row["round"],
                        "reason": row.get("stderr", row.get("message")),
                    }
                )
                continue
            require(row["sha256"] == hashes[w], "input hash mismatch")
            try:
                values = metrics(row)
                require(
                    logical.setdefault(w, row["logical_bytes"]) == row["logical_bytes"],
                    "logical input mismatch",
                )
                cells[key] = {"status": "ok", "metrics": values}
            except (ValueError, KeyError, TypeError, ZeroDivisionError) as error:
                cells[key] = {"status": "invalid", "reason": str(error)}
        if not ended or pending or fixture is None:
            incomplete.append(name)
    for attempt in busy:
        s = attempt["spec"]
        cells.setdefault(
            (s["mode"], s["independent"], s["w"], attempt["round"]), {"status": "busy"}
        )
    return cells, busy, incomplete, hashes


def compare(cells, mode, independent, diagnostic, incomplete):
    control = CONTROLS[mode]
    widths, holds = {}, []
    complete = not incomplete
    for w in WIDTHS:
        pairs = []
        for rnd in ROUNDS:
            a, b = (
                cells.get((m, independent, w, rnd), {"status": "missing"})
                for m in (mode, control)
            )
            ratios = None
            if a["status"] == b["status"] == "ok":
                x, y = a["metrics"], b["metrics"]
                ratios = {k: v / y[k] if y[k] else None for k, v in x.items()}
                # Equal record counts: avoid rounding twice at the 1.20/0.90 cutoffs.
                ratios["per_s"] = y["elapsed_ns"] / x["elapsed_ns"]
                if max(x["skew"], y["skew"]) > 2:
                    holds.append(f"W{w} round {rnd}: writer skew")
            pairs.append({"round": rnd, "candidate": a, "control": b, "ratios": ratios})
        medians = {}
        if all(p["ratios"] for p in pairs):
            for k in pairs[0]["ratios"]:
                values = [p["ratios"][k] for p in pairs]
                if None not in values:
                    medians[k] = median(values)
            for k in COSTS:
                if medians.get(k, 0) > 2:
                    holds.append(f"W{w}: {k} > 2x")
        complete &= all(k in medians for k in (*COSTS, "per_s", "p95_ns", "worst95_ns"))
        widths[w] = {"pairs": pairs, "median_ratios": medians}
    main = widths[16]["median_ratios"]
    performance = (
        complete
        and (main["per_s"] >= 1.2 or main["p95_ns"] <= 0.8)
        and all(
            m["per_s"] >= 0.9 and max(m["p95_ns"], m["worst95_ns"]) <= 1.1
            for m in (widths[w]["median_ratios"] for w in (1, 16, 32))
        )
    )
    return {
        "candidate": mode,
        "control": control,
        "layout": "independent" if independent else "shared",
        "diagnostic_only": diagnostic,
        "complete": complete,
        "performance_pass": performance,
        "holds": holds,
        "qualifies": performance and not diagnostic and not holds,
        "widths": widths,
    }


def report(runs, choice):
    config = settings(choice)
    cells, busy, incomplete, hashes = collect(runs, config)
    return {
        "matrix_complete": not incomplete
        and len(cells) == len(FINALISTS) * 2 * len(WIDTHS) * len(ROUNDS)
        and all(c["status"] == "ok" for c in cells.values()),
        "settings": config,
        "fixtures": hashes,
        "busy": busy,
        "incomplete_runs": incomplete,
        "comparisons": [
            compare(
                cells,
                m,
                i,
                choice[m]["diagnostic_only"] if m in GROUPS else False,
                incomplete,
            )
            for m in CONTROLS
            for i in (False, True)
        ],
    }


def read(paths):
    for path in paths:
        with path.open() as stream:
            yield path.name, map(json.loads, stream)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", nargs="+", type=Path)
    parser.add_argument("--choice", required=True, type=Path)
    args = parser.parse_args()
    try:
        require(
            len({p.stat().st_dev for p in [args.choice, *args.input]}) == 1,
            "mixed drives",
        )
        result = report(read(args.input), json.loads(args.choice.read_text()))
        print(json.dumps(result, indent=2, allow_nan=False))
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
