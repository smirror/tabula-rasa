"""Summarize selection.py long JSONL, one result per audited cell.

Windows group equal writer steps, not simultaneous time intervals. ns dates
responses, not the subsequent stats/usage reads. Ranges are min/max snapshots
across writers, not increments. New highs locate observations, not event times.
Only the whole cell has a logical byte denominator for process-attributed I/O.
"""

import argparse
import json
from pathlib import Path

from choose_groups import require

WIDTH, STEPS, WINDOW = 4, 4096, 256
COUNTERS = (
    "flush_write_bytes",
    "compactions",
    "compactions_completed",
    "compaction_micros",
    "compaction_read_bytes",
    "compaction_write_bytes",
    "stall_micros",
)


def natural(value):
    return type(value) is int and value >= 0


def latency(samples):
    ordered = sorted(samples)
    return {
        f"p{p}_ns": ordered[(len(ordered) * p - 1) // 100] for p in (50, 95, 99)
    } | {"max_ns": ordered[-1]}


def counters(stats):
    if stats is None or "error" in stats:
        return {}
    result = {k: stats[k] for k in COUNTERS if stats.get(k) is not None}
    require(all(map(natural, result.values())), "invalid maintenance stats")
    return result


def details(row):
    spec = row["spec"]
    require(
        (spec["n"], spec["k"], spec["w"], spec["steps"]) == (40000, 2, WIDTH, STEPS)
        and spec["independent"] is False
        and row["verified"] is True
        and row["records"] == WIDTH * STEPS,
        "expected verified shared long cell",
    )
    samples = row["samples_ns"]
    elapsed = row["writer_elapsed_ns"]
    require(
        len(samples) == len(elapsed) == WIDTH
        and all(len(s) == STEPS and all(map(natural, s)) for s in samples)
        and all(map(natural, elapsed))
        and max(elapsed) == row["elapsed_ns"],
        "invalid writer samples or durations",
    )
    device = row.get("device_bytes")
    logical = row["logical_bytes"]
    require(device is None or natural(device), "invalid device bytes")
    require(natural(logical) and logical > 0, "invalid logical bytes")
    observations = {}
    for obs in row["windows"]:
        key = obs["writer"], obs["step"]
        require(
            all(map(natural, key)) and key not in observations, "invalid window key"
        )
        observations[key] = obs

    (initial,) = row["before"]
    (final,) = row["after"]
    before, after = counters(initial), counters(final)
    highs = before.copy()

    def new_highs(values):
        # Shared cumulative counters can overlap even in adjacent cohorts.
        changes = {}
        for key, value in values.items():
            if key in highs and value > highs[key]:
                changes[key] = [highs[key], value]
            highs[key] = max(highs.get(key, value), value)
        return changes

    last_ns = [0] * WIDTH
    last_device = [0] * WIDTH
    windows = []
    for step in range(WINDOW, STEPS + 1, WINDOW):
        chunks = [s[step - WINDOW : step] for s in samples]
        snapshots = []
        readings = []
        for writer, chunk in enumerate(chunks):
            obs = observations.pop((writer, step), None)
            require(obs is not None, f"missing window {writer}:{step}")
            ns = obs["ns"]
            require(
                natural(ns) and last_ns[writer] + sum(chunk) <= ns <= elapsed[writer],
                "inconsistent window time",
            )
            last_ns[writer] = ns
            value = obs.get("device_bytes")
            if value is not None:
                require(
                    natural(value)
                    and last_device[writer] <= value
                    and (device is None or value <= device),
                    "inconsistent process device counter",
                )
                last_device[writer] = value
                readings.append(value)
            snapshots.append(counters(obs["stats"]))
        ranges = {}
        for key in COUNTERS:
            values = [s[key] for s in snapshots if key in s]
            if values:
                ranges[key] = [min(values), max(values)]
        windows.append(
            {
                "step": step,
                "response_ns_range": [min(last_ns), max(last_ns)],
                "latency": latency(ns for chunk in chunks for ns in chunk),
                "writer_latency": [latency(chunk) for chunk in chunks],
                "process_device_bytes_range": [min(readings), max(readings)]
                if len(readings) == WIDTH
                else None,
                "maintenance_ranges": ranges,
                "new_highs": new_highs({k: high for k, (_, high) in ranges.items()}),
            }
        )
    require(not observations and last_ns == elapsed, "inconsistent window coverage")
    require(all(v >= highs.get(k, 0) for k, v in after.items()), "counter regression")
    return {
        "event": "cell",
        "spec": spec,
        "round": row["round"],
        "sha256": row["sha256"],
        "logical_bytes": logical,
        "process_device_bytes": device,
        "process_write_amplification": device / logical if device is not None else None,
        "maintenance_before": before,
        "windows": windows,
        "maintenance_after": after,
        "after_new_highs": new_highs(after),
    }


def report(lines):
    for row in map(json.loads, lines):
        if row["event"] == "cell":
            yield details(row)
        elif row["event"] in ("busy", "failure"):
            yield row


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    with parser.parse_args().path.open() as stream:
        for result in report(stream):
            print(json.dumps(result))
