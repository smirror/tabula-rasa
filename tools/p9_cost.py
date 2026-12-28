"""Paired durable recording comparisons. Keep request traces inside target/p9."""
import argparse
import hashlib
import itertools
import json
import math
import os
import signal
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target/p9"
APIS = ("p8", "p9")


def rank(values, fraction=0.5):
    return sorted(values)[math.ceil(fraction * len(values)) - 1]


def sample(directory, api, cell, pair, rounds, seed, binary, revision):
    n, k, w = cell
    path = directory / f"{api}-{n}-{k}-{w}-{pair}.jsonl"
    env = {**os.environ, "TMPDIR": str(directory), "P9_REVISION": revision}
    env.pop("P9_SEED", None)
    if seed:
        env["P9_SEED"] = str(seed)
    with path.open("x") as log:
        subprocess.run([binary, str(n), str(k), str(w), "--api", api, "--trials", "1", "--rounds", str(rounds)],
                       cwd=ROOT, stdout=log, env=env, check=True)
    data = list(map(json.loads, path.read_text().splitlines()))
    trial = data[-1]
    assert trial["op"] == "trial" and trial["completed"] == w * rounds
    assert not (trial["failed"] or trial["skipped"] or trial["verification_errors"])
    assert trial["fetched_versions"] == 1 and trial["hub_history"] == 32
    rows = data[1:-1]
    assert len(rows) == w * rounds and sum(r["first"] for r in rows) == w
    assert all(r["api"] == api and (r["n"], r["k"], r["w"]) == cell and not r["error"] for r in rows)
    assert all(r["stages"]["file_reads"] == 2 * k and r["sqlite_vfs"]["syncs"] >= 1 for r in rows)
    return rows, trial["wall_us"]


def measures(pairs, api, first):
    runs = [[r for r in pair[api][0] if r["first"] == first] for pair in pairs]
    rows = list(itertools.chain.from_iterable(runs))
    times = [r["elapsed_us"] for r in rows]
    result = {"count": len(rows), "p50": rank(times), "p95": rank(times, .95), "max": max(times),
              "sum_us": sum(times), "cpu_us": rank([r["cpu_us"] for r in rows]),
              "medians": [rank([r["elapsed_us"] for r in run]) for run in runs]}
    for group in ("stats", "sqlite_vfs", "stages"):
        for key in rows[0][group]:
            values = [r[group][key] for r in rows]
            result[key] = rank(values)
            if key in ("write_bytes", "read_bytes", "syncs", "object_bytes_written"):
                result[f"sum_{key}"] = sum(values)
    return result


def summarize(cell, pairs):
    stats = {api: {"first": measures(pairs, api, True), "steady": measures(pairs, api, False),
                   "records_s": round(1e6 * sum(len(p[api][0]) for p in pairs) / sum(p[api][1] for p in pairs))}
             for api in APIS}
    a, b = (stats[api]["steady"] for api in APIS)
    wins = sum(x > y for x, y in zip(a["medians"], b["medians"], strict=True))
    passed = (len(pairs) == 5 and wins >= 4 and b["p50"] * 100 <= a["p50"] * 85
              and b["p95"] * 100 <= a["p95"] * 115 and b["write_bytes"] * 100 <= a["write_bytes"] * 110)
    return {"cell": cell, "wins": wins, "primary_pass": passed if cell == (4000, 2, 1) and len(pairs) == 5 else None,
            **stats}


def compare(directory, suite):
    matrix = suite != "primary"
    if suite == "followup":
        # Repeat every cell where the original matrix exceeded the 15% warning.
        cells = [(4000, 2, 16), (40000, 1, 4), (40000, 1, 16), (40000, 2, 16),
                 (40000, 10, 16), (400000, 1, 1), (400000, 1, 16)]
    elif matrix:
        cells = itertools.product((4000, 40000, 400000), (1, 2, 10), (1, 4, 16))
    else:
        cells = [(4000, 2, 1), (4000, 2, 4)]
    controls = {"p8": OUT / ("reference-extra" if matrix else "reference-record"),
                "p9": ROOT / "target/release/examples/p9_record"}
    revision = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, check=True, capture_output=True, text=True).stdout.strip()

    def fingerprints():
        return {key: hashlib.sha256(binary.read_bytes()).hexdigest() for key, binary in controls.items()}

    before = fingerprints()
    results = []
    with tempfile.TemporaryDirectory(dir=directory) as scratch:
        for i, cell in enumerate(cells):
            pairs = []
            seed = Path(scratch) / str(cell[0]) if matrix else None
            for pair in range(1 if suite == "matrix" else 5):
                order = APIS if (pair + i) % 2 == 0 else APIS[::-1]
                pairs.append({api: sample(directory, api, cell, pair, 21 if matrix else 51, seed, controls[api],
                                          revision if api == "p9" else "2ef86a48") for api in order})
            results.append(summarize(cell, pairs))
    assert before == fingerprints() and not Path(scratch).exists()
    (directory / "summary.json").write_text(json.dumps({"revision": revision, "binary": before, "results": results}, indent=2))
    return results


def table(results):
    print("N/K/W | 初回 p50/p95 | 継続 p50/p95 | 継続CPU | 要求合計 µs | 件/秒 | 継続書込 B | 継続同期")
    print("---|---|---|---|---|---|---|---")
    for item in results:
        row = ["/".join(map(str, item["cell"]))]
        for stage in ("first", "steady"):
            row.append("→".join(f"{item[api][stage]['p50']}/{item[api][stage]['p95']}" for api in APIS))
        for key in ("cpu_us", "sum_us", "records_s", "write_bytes", "syncs"):
            row.append("→".join(str(item[api]["records_s"] if key == "records_s" else item[api]["steady"][key]) for api in APIS))
        print(" | ".join(row))


def stop(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    signal.signal(signal.SIGTERM, stop)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=("primary", "matrix", "followup", "table"))
    parser.add_argument("label")
    args = parser.parse_args()
    destination = OUT / Path(args.label).name
    if args.suite == "table":
        table(json.loads((destination / "summary.json").read_text())["results"])
    else:
        destination.mkdir()
        rows = compare(destination, args.suite)
        print(len(rows), "verified cells; primary gate:", rows[0]["primary_pass"])
