"""Reduce chronological B traces: base working working base base working ...

Performance gates only. Keep continuation, binary provenance, fresh-store and
correctness evidence separately; the trace does not contain original receipts.
"""

import argparse
import hashlib
import json
import re
from collections import Counter
from pathlib import Path
from statistics import median

from p20_hold_report import INDEPENDENT, require, summarize

BASE = "310193c9591b691e2b775a9a5a25e043d9d203ef5a8eb971122731049463ad11"
LIMITS = {
    "working_prepare_late_over_early": 2,
    "prepare_early_over_base": 1.10,
    "prepare_late_over_cap": 1,
    "first_commit_late_over_cap": 1,
    "independent_p95_over_base": 1,
}


def check_measurement(data):
    require(data["strategy"] == "fast" and data["deadline_ms"] == 1100, "settings")
    require(not {"diagnostic", "continuation"}.intersection(data), "not main run")
    require(all("prepare_detail" not in m for m in data["server"]), "detail enabled")
    for m in data["marks"]:
        require(
            0 <= m["load"][0] < 14
            and m["free"] > 10 * 2**30
            and 0 <= m["server_rss"] < 768 * 2**20
            and 0 <= m["peak_child_rss"] < 2**31
            and 0 < m["hub_bytes"] < 2**30
            and 0 < m["elapsed_us"] < 600_000_000,
            "resource stop limit",
        )
    rpc = []
    for c in data["calls"]:
        if c["op"] == "serve-hub":
            continue
        require(c["exit"] == 0 and 0 <= c["elapsed_us"] < 30_000_000, "failed CLI")
        if c["op"].startswith("hub ") or c["op"] in ("fetch", "push"):
            require(c["sent"] > 0 and c["received"] > 0, "missing traffic")
            rpc.append(c)
    require(
        Counter(c["op"].removeprefix("hub ") for c in rpc)
        == Counter(m["op"] for m in data["server"]),
        "RPC counts",
    )
    pending = sorted(r["who"] for r in data["rows"] if "adopted" not in r)
    require(
        sorted(data["pending_controls"])
        == sorted(r["key"] for r in data["rows"] if "adopted" not in r),
        "pending alternatives",
    )
    require(
        all(c["op"] == "hub status" for c in rpc[-7:])
        and sorted(c["who"] for c in rpc[-7:]) == pending,
        "pending status",
    )
    return {key: sum(c[key] for c in rpc) for key in ("sent", "received")}


def reduce_run(data):
    report = summarize(data)
    report["rpc_bytes"] = check_measurement(data)
    rows = data["rows"]
    previous = -1
    maxima = dict.fromkeys(INDEPENDENT, 0)
    offset = 0
    for n, wave in enumerate(data["waves"]):
        batch = rows[offset : offset + wave["accepted"]]
        offset += len(batch)
        starts = [r["start_submit"] for r in batch]
        overlap = min(r["accepted"] for r in batch) - max(starts)
        require(
            wave["launch"] == "thread"
            and wave["submit_cli_overlap_us"] is None
            and wave["submit_overlap_us"] == overlap > 0
            and wave["submit_start_skew_us"] == max(starts) - min(starts)
            and min(starts) > previous,
            f"wave {n} launch/overlap/order",
        )
        previous = max(r["first_confirmed"] for r in batch)
        require(wave["created"]["hub-conflict-v1"][0] == 7, f"wave {n} conflicts")
        for r in batch:
            who = r["who"]
            path = f"file-{who}" if who in maxima else "shared"
            require(
                r["path"] == path and r["body"] == f"{who}-{n}" and r["edits"] == 1,
                f"wave {n} input",
            )
            if "adopted" in r:
                require(r["candidate_group"] == n + 1, f"wave {n} candidate")
            if who in maxima:
                maxima[who] = max(maxima[who], r["adopted"] - r["start_submit"])
    require(data["growth"]["hub-conflict-v1"][0] == 449 * 7, "conflict growth")
    report.update(
        first_submit_us=min(r["start_submit"] for r in rows),
        last_confirmation_us=previous,
        full_restore=data["full_restore"],
        final_pending_keys=sorted(r["key"] for r in rows if "adopted" not in r),
        independent_peer_max_us=maxima,
    )
    return report


def compare(base, working):
    def endpoints(run, key):
        blocks = run["medians_excluding_initial"]["blocks"]
        return blocks["1-32"][key], blocks["417-448"][key]

    def cap(early, late, fraction):
        return late if late <= early else max(early, late * fraction)

    early, late = endpoints(base, "prepare_wall_ns")
    new_early, new_late = endpoints(working, "prepare_wall_ns")
    prepare_cap = cap(early, late, 0.2)
    commit_cap = cap(*endpoints(base, "first_commit_us"), 0.5)
    return {
        "prepare_cap_ns": prepare_cap,
        "first_commit_cap_us": commit_cap,
        "ratios": {
            "working_prepare_late_over_early": new_late / new_early,
            "prepare_early_over_base": new_early / early,
            "prepare_late_over_cap": new_late / prepare_cap,
            "first_commit_late_over_cap": endpoints(working, "first_commit_us")[1]
            / commit_cap,
            "independent_p95_over_base": working["independent"]["p95_all_us"]
            / base["independent"]["p95_all_us"],
        },
    }


def aggregate(paths):
    require(len(paths) >= 6 and len(paths) % 2 == 0, "need >=3 complete pairs")
    pairs = []
    working_sha = None
    previous = -1
    seen = set()
    for i, path in enumerate(paths):
        role = "base" if i % 4 in (0, 3) else "working"
        try:
            raw = path.read_bytes()
            digest = hashlib.sha256(raw).hexdigest()
            require(digest not in seen, "duplicate input")
            seen.add(digest)
            data = json.loads(raw)
            sha = data["sha256"]
            if i == 1:
                require(
                    re.fullmatch("[0-9a-f]{64}", sha) and sha != BASE, "working SHA"
                )
                working_sha = sha
            require(sha == (BASE if role == "base" else working_sha), "binary/order")
            run = reduce_run(data)
            require(run["first_submit_us"] > previous, "nonchronological runs")
            previous = run["last_confirmation_us"]
        except (
            OSError,
            ValueError,
            KeyError,
            TypeError,
            IndexError,
            AttributeError,
        ) as e:
            raise ValueError(f"run {i + 1} ({role}) {path}: {e}") from e
        if i % 2 == 0:
            pairs.append({"order": []})
        pair = pairs[-1]
        pair["order"].append(role)
        pair[role] = {"path": str(path), "input_sha256": digest, **run}
        if i % 2:
            pair.update(compare(pair["base"], pair["working"]))
    gates = {}
    for key, limit in LIMITS.items():
        value = median(p["ratios"][key] for p in pairs)
        gates[key] = {"median": value, "limit": limit, "pass": value <= limit}
    return {
        "pairs": pairs,
        "gates": gates,
        "performance_pass": all(g["pass"] for g in gates.values()),
        "external_evidence_required": [
            "binary provenance, same host/clock, fresh stores, complete attempt log",
            "separate continuation and second detached restore",
            "no shortcuts or deferred work; full recomputation equivalence",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", type=Path, nargs="+")
    args = parser.parse_args()
    try:
        print(json.dumps(aggregate(args.paths), indent=2, allow_nan=False))
    except (ValueError, ArithmeticError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
