"""Paired P16 report. No substitution for missing or incomplete trials."""

import json
import math
import sys
from pathlib import Path
from statistics import median


def load(path):
    out = {}
    for line in path.read_text().splitlines():
        x = json.loads(line)
        cell = x["mode"] if "mode" in x else str(x["n"])
        group = out.setdefault(cell, [])
        assert x["trial"] == len(group)
        if "mode" in x:
            chosen = [r for r in x["requests"] if not r["shared"]]
            assert all(r["adopted"] for r in chosen)
            assert len(chosen) == (8 if cell == "mixed" else 16)
            times = sorted(r["elapsed_us"] for r in chosen)
            row = {
                f"p{q}": times[math.ceil(q * len(times) / 100) - 1]
                for q in [50, 95, 100]
            }
            row["wall"] = x["wall_us"]
            if cell == "race":
                retry = x["attempts"][1]
                phase = x["stages"][4]
                assert phase["phase"] == "prepare"
                row.update(
                    retry=retry["batch_us"],
                    check=retry["verify_us"],
                    publish=retry["adopt_us"],
                    cpu=phase["cpu_ns"] / 1000,
                    write=phase["io"]["write_bytes"],
                    syncs=phase["io"]["syncs"],
                    total=sum(retry.values()),
                    stale=sum(pair[1] for pair in x["stale"].values()),
                    waste=sum(x["stale"].get(k, [0, 0])[1] for k in ["commit", "node"]),
                    commits=x["generated"]["commit"][0],
                    nodes=x["generated"]["node"][0],
                    saved=x.get("strategy", {}).get("checks_saved", 0),
                )
        else:
            row = {
                "elapsed": x["elapsed_us"],
                "prepare": x["batch"]["wall_ns"] / 1000,
                "reevaluated": x["conflicts_reevaluated"],
            }
        group.append(row)
    assert len(out) == 4
    return out


def report(root):
    groups = {f.stem: load(f) for f in root.glob("*.jsonl") if f.stem != "resources"}
    comparisons = {}
    for key, cells in groups.items():
        ref = (
            "depth"
            if "0" in cells
            else ("closed-full" if key.startswith("closed-") else "base")
        )
        for cell, rows in cells.items():
            baseline = groups[ref][cell]
            assert len(rows) == len(baseline) == 12
            summary = {}
            for metric in rows[0]:
                values = [r[metric] for r in rows]
                reference = [r[metric] for r in baseline]
                summary[metric] = median(values)
                if all(reference):
                    ratios = [x / y for x, y in zip(values, reference, strict=True)]
                    summary[f"{metric}_ratio"] = median(ratios)
                    summary[f"{metric}_wins"] = sum(v < 1 for v in ratios)
            comparisons.setdefault(key, {})[cell] = summary
    return comparisons


if __name__ == "__main__":
    print(json.dumps(report(Path(sys.argv[1])), indent=2, sort_keys=True))
