"""Read-only reduction for the fixed P19 trial directory (no imputation)."""

import json
import sys
from pathlib import Path
from statistics import median


def read(path):
    return json.loads(path.read_text())


def trial(d):
    stats = d["summary"]
    total = stats["all"]
    n = total["adopted"]
    assert total["pending"] == 0 and total["submitted"] == n == d["width"]
    assert d["full_restore"] and n == len(d["rows"])
    assert sum(r["answers"] for r in d["rows"]) == max(0, n // 2 - 1)
    assert all(r["confirmed"] >= r["adopted"] for r in d["rows"])
    assert all("cpu_ns" in e for e in d["server"])
    vals = {
        "rate": stats["rate"],
        "within": total["within_deadline"],
        "hub_bytes": max(m["hub_bytes"] for m in d["marks"]),
        "peer_peak": max(d["peer_peak"].values()),
        "calls": len(d["server"]),
    }
    for k in ["all", "independent", "contended", "answer"]:
        for stage in ["successful_us", "from_record_us", "reply_to_adopt_us"]:
            if stats[k][stage]:
                for q, t in zip([50, 95, 100], stats[k][stage], strict=True):
                    vals[f"{k}_{stage}_{q}"] = t
    for k in ["sent", "received"]:
        vals[k] = sum(r.get(k, 0) for r in d["calls"])
    for k in [
        "cpu_ns",
        "write_bytes",
        "syncs",
        "object_bytes_read",
        "object_bytes_written",
    ]:
        vals[k] = (
            sum(r.get(k, r["vfs"].get(k, r["stats"].get(k, 0))) for r in d["server"])
            / n
        )
    for k, (count, size) in d["growth"].items():
        vals[k + "_objects"] = count
        vals[k + "_bytes"] = size
    return vals


def summarize(path):
    report = {}
    for width in (1, 4, 16):
        rows = {
            k: [
                trial(read(path / "mixed-main" / f"{width}-{i}-{k}.json"))
                for i in range(7)
            ]
            for k in ["initial", "fast"]
        }
        out = {}
        for k in rows["fast"][0]:
            left, right = ([r[k] for r in series] for series in rows.values())
            out[k] = {
                "initial": median(left),
                "fast": median(right),
                "ratio": median(b / a for a, b in zip(left, right, strict=True))
                if all(left)
                else None,
                "shorter": sum(a > b for a, b in zip(left, right, strict=True)),
            }
        report[width] = out
    job = read(path / "hold-main.json")
    waves = job["waves"][1:]
    assert len(waves) == 448 and all(w["initially_published"] == 4 for w in waves)
    assert job["full_restore"] and job["summary"]["all"]["pending"] == 7
    working = [r for r in job["rows"] if r["phase"]]
    groups = {
        who: [(r["adopted"] - r["start_submit"]) for r in working if r["who"] == who]
        for who in sorted({r["who"] for r in working})
    }
    assert all(len(v) == 224 for v in groups.values())

    def bucket(rows):
        return median(w["first_commit_us"] for w in rows)

    prepare = [r for r in job["server"] if r["op"] == "prepare"]
    assert len(prepare) == 449
    report["hold"] = {
        "summary": job["summary"],
        "first32": bucket(waves[:32]),
        "last32": bucket(waves[-32:]),
        "growth": job["growth"],
        "per_peer": {k: [len(v), median(v), max(v)] for k, v in groups.items()},
        "prepare_ns": [
            median(z["wall_ns"] for z in part)
            for part in [prepare[1:33], prepare[-32:]]
        ],
        "peak_rss": max(m["server_rss"] for m in job["marks"]),
        "elapsed_us": job["marks"][-2]["elapsed_us"],
    }
    scales = []
    for i in range(6):
        samples = []
        for j in range(1, 4):
            cell = read(path / f"scale-{j}.json")["cases"][i]
            assert cell["status_lookup"] and cell["identity_lookup"]
            stages = cell["stages"]
            answers = [
                s
                for s in stages
                if s["stage"] in ["inspect", "answer", "settle", "status"]
            ]
            assert len(answers) == 4
            client = [s for s in stages if s["who"] == "a" and s["exit"] == 0]
            samples.append(
                {
                    **cell["responder"],
                    "answer_us": sum(s["elapsed_us"] for s in answers),
                    "answer_read": sum(
                        s["hub"]["stats"]["object_bytes_read"] for s in answers
                    ),
                    "client_received": sum(s["received"] for s in client),
                    "fetch_received": next(
                        s["received"] for s in stages if s["stage"] == "base_fetch"
                    ),
                    "attempts": len(stages),
                    "failed": sum(s["exit"] != 0 for s in stages),
                    "elapsed_us": sum(s["elapsed_us"] for s in stages),
                    "cached": cell["cached_body_bytes_after_cut"],
                }
            )
        scales.append({k: median(v[k] for v in samples) for k in samples[0]})
    report["scale"] = scales
    return report


if __name__ == "__main__":
    print(json.dumps(summarize(Path(sys.argv[1])), indent=2))
