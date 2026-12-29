"""Read-only reduction of the P19 448-wave mTLS hold trace. No lab required."""

import argparse
import json
from collections import Counter
from pathlib import Path
from statistics import median

PEERS = ["a", "b", "c"] + [f"p{i:02}" for i in range(3, 16)]
INDEPENDENT = PEERS[8:]


def require(ok, context):
    if not ok:
        raise ValueError(context)


def p95(values):
    # Same nearest-rank rule as p19_mixed.quantiles, not interpolated.
    return sorted(values)[(95 * len(values) - 1) // 100]


def check_wave(n, wave, rows):
    start = 4 * (n % 2)
    peers = INDEPENDENT[start : start + 4] if n else PEERS
    label = f"wave {n}"
    require(Counter(r["who"] for r in rows) == Counter(peers), label + " peers")
    adopted = sum("adopted" in r for r in rows)
    require(wave["accepted"] == len(rows), label + " accepted")
    require(
        wave["initially_published"] == adopted == (4 if n else 9), label + " adopted"
    )
    published = rows[0]["first_result"]
    first = min(r["start_submit"] for r in rows)
    require(wave["first_commit_us"] == published - first, label + " first commit")
    for r in rows:
        who = r["who"]
        independent = who in INDEPENDENT
        require(r["key"] == f"hub/{who}/job-{n}" and r["phase"] == n, label + " key")
        require(
            r["kind"] == ("independent" if independent else "contended"),
            label + " kind",
        )
        require(r["answers"] == 0 and r["rechecks"] == 0, label + " answer or recheck")
        require(
            r["start_submit"]
            <= r["accepted"]
            <= r["first_formed"]
            <= r["first_checked"]
            <= r["first_result"]
            == published
            <= r["first_confirmed"],
            label + " timing",
        )
        if "adopted" in r:
            require(
                r["adopted"] == published
                and r["confirmed"] == r["first_confirmed"]
                and r["checks"] == 1,
                label + " publication",
            )
        else:
            require(
                not independent
                and r.get("reason") == "awaiting answer"
                and not r.get("checks", 0)
                and "confirmed" not in r,
                label + " pending",
            )


def preparations(data):
    # The original server meters have no wave ID. Check both ordered streams,
    # allowing fetch/push interleaving within the parallel staging barrier.
    server = iter(data["server"])
    calls = iter(
        c for c in data["calls"] if c["op"] in {"serve-hub", "hub tip", "hub prepare"}
    )
    result = []
    for n in range(449):
        label = f"wave {n} RPC order"
        if n % 16 == 0:
            require(next(calls, {}).get("op") == "serve-hub", label)
            if n:
                tip = next(calls, {})
                require(tip.get("op") == "hub tip" and tip["exit"] == 0, label)
                require(next(server, {}).get("op") == "tip", label)
        size = 4 if n else 16
        stage = Counter(next(server, {}).get("op") for _ in range(size * 2))
        require(stage == {"fetch": size, "push": size}, label)
        require(all(next(server, {}).get("op") == "submit" for _ in range(size)), label)
        call = next(calls, {})
        prepare = next(server, {})
        require(
            call.get("op") == "hub prepare"
            and call["exit"] == 0
            and prepare.get("op") == "prepare"
            and 0 < prepare["wall_ns"] <= (call["elapsed_us"] + 1) * 1000,
            f"wave {n} prepare",
        )
        result.append(prepare)
        for op in ["check", "publish"] + ["status"] * size:
            require(next(server, {}).get("op") == op, label)
    for _ in range(7):
        require(next(server, {}).get("op") == "status", "final pending status")
    require(next(server, None) is None and next(calls, None) is None, "extra RPC")
    return result


def counters(event):
    return {
        "cpu_ns": event["cpu_ns"],
        "vfs_read_bytes": event["vfs"]["read_bytes"],
        "vfs_write_bytes": event["vfs"]["write_bytes"],
        "object_bytes_read": event["stats"]["object_bytes_read"],
        "object_bytes_written": event["stats"]["object_bytes_written"],
    }


def timings(waves, prepare):
    def bucket(indices):
        samples = [counters(prepare[i]) for i in indices]
        return {
            "waves": len(indices),
            "prepare_wall_ns": median(prepare[i]["wall_ns"] for i in indices),
            "first_commit_us": median(waves[i]["first_commit_us"] for i in indices),
            "prepare": {k: median(s[k] for s in samples) for k in samples[0]},
        }

    blocks = {f"{i}-{i + 31}": bucket(range(i, i + 32)) for i in range(1, 449, 32)}
    return {
        "blocks": blocks,
        "after_restart": bucket(range(16, 449, 16)),
        "ordinary": bucket([i for i in range(1, 449) if i % 16]),
    }


def summarize(data):
    waves = data["waves"]
    require(
        data["width"] == 16 and data["cycles"] == 448 and len(waves) == 449, "shape"
    )
    require(data["restarts"] == 28 and data["full_restore"] is True, "restart/restore")
    rows = data["rows"]
    require(len(rows) == 1808, "row count")
    groups = {who: [] for who in INDEPENDENT}
    prepare = preparations(data)
    offset = 0
    for n, wave in enumerate(waves):
        batch = rows[offset : offset + (4 if n else 16)]
        check_wave(n, wave, batch)
        formed = batch[0]["first_formed"]
        window_us = formed - max(r["accepted"] for r in batch)
        require(
            all(r["first_formed"] == formed for r in batch)
            and prepare[n]["wall_ns"] <= (window_us + 1) * 1000,
            f"wave {n} prepare outside submission/formation window",
        )
        offset += len(batch)
        for r in batch:
            if r["kind"] == "independent":
                groups[r["who"]].append(r["adopted"] - r["start_submit"])
    latencies = [t for group in groups.values() for t in group]
    adopted = sum("adopted" in r for r in rows)
    require(len(latencies) == 1800 and adopted == 1801, "adoption totals")
    totals = {
        "all": {
            "submitted": len(rows),
            "adopted": adopted,
            "pending": len(rows) - adopted,
            "p95_all_us": None,
        },
        "independent": {
            "submitted": len(latencies),
            "adopted": len(latencies),
            "pending": 0,
            "p95_all_us": p95(latencies),
        },
    }
    for kind, fields in totals.items():
        for key, value in fields.items():
            require(data["summary"][kind][key] == value, f"summary {kind}.{key}")
    peer_p95 = {who: p95(times) for who, times in groups.items()}
    marks = data["marks"][:-1]  # exclude the separate full audit and restore
    require(len(marks) == 450, "measurement marks")
    resources = Counter()
    for event in data["server"]:
        resources.update(counters(event))
    return {
        "recorded_commit": data["commit"],
        "binary_sha256": data["sha256"],
        "initial": {"independent": 8, "contended": 8, "adopted": 9, "pending": 7},
        "restarts": data["restarts"],
        "prepare_count": len(prepare),
        **totals,
        "independent_peer_p95_us": peer_p95,
        "max_independent_peer_p95_us": max(peer_p95.values()),
        "medians_excluding_initial": timings(waves, prepare),
        "server_rpc_totals": dict(resources),
        "sampled_bytes": {
            "server_rss_max": max(m["server_rss"] for m in marks),
            "child_peak_rss_max": max(m["peak_child_rss"] for m in marks),
            "hub_before": marks[0]["hub_bytes"],
            "hub_after_initial": marks[1]["hub_bytes"],
            "hub_final": marks[-1]["hub_bytes"],
            "hub_max": max(m["hub_bytes"] for m in marks),
            "peer_max": max(data["peer_peak"].values()),
        },
        "object_growth_count_bytes": data["growth"],
        "unavailable": [
            "overall p95: seven unanswered requests",
            "direct prepare-to-wave IDs (ordered RPC correspondence only)",
            "full restart downtime, whole-process CPU, physical disk I/O and instantaneous RSS peak",
            "prepare time by internal stage (history, conflict and identity checks)",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "trace", type=Path, nargs="?", default=Path("target/p19/hold-main.json")
    )
    args = parser.parse_args()
    try:
        report = summarize(json.loads(args.trace.read_text()))
    except (OSError, ValueError, KeyError, TypeError, IndexError) as error:
        parser.error(f"{args.trace}: {error}")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
