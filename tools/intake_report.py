"""Summarize a complete, matched pair per cell. No interpolation of failed cells."""

import itertools
import json
import math
import sys
from pathlib import Path


def percentile(values, p):
    return sorted(values)[math.ceil(len(values) * p) - 1] / 1000


seen = set()
for path in sys.argv[1:]:
    for line in Path(path).read_text().splitlines():
        trial = json.loads(line)
        cell, rows = trial["cell"], trial["rows"]
        n, k, w = (cell[i] for i in ("n", "k", "w"))
        identity = (n, k, w, cell["target"], cell["prebuilt"], cell["queued"])
        assert identity not in seen
        seen.add(identity)
        assert len(rows) == w * 21 and {(r["who"], r["round"]) for r in rows} == set(
            itertools.product(range(w), range(1, 22))
        )
        assert not trial["failed"] and not trial["pending"]
        warm = [r["submit_us"] for r in rows if r["round"] > 1]
        cold = [r["submit_us"] for r in rows if r["round"] == 1]
        total = [r["total_us"] for r in rows if r["round"] > 1]
        receipt = [
            r["receipt_us"]
            for r in rows
            if r["round"] > 1 and r["receipt_us"] is not None
        ]
        if len(seen) == 1:
            print(
                "N | K | W | 先端 | 入力 | 方式 | 初回p50 | p50 | p95 | 最大 | 記録込p95 | 受理p95 | 集合/s | 検証 | 再検証 | ロック計 | 候補計 | 検証計 | 失敗/残"
            )
            print("---|" * 18 + "---")
        values = [
            n,
            k,
            w,
            cell["target"],
            "済" if cell["prebuilt"] else "記録",
            "一括" if cell["queued"] else "単件",
            percentile(cold, 0.5),
            percentile(warm, 0.5),
            percentile(warm, 0.95),
            max(warm) / 1000,
            "-" if cell["prebuilt"] else percentile(total, 0.95),
            percentile(receipt, 0.95) if receipt else "-",
            round(len(rows) * 1e6 / trial["wall_us"], 2),
            trial["checks"],
            trial["retries"],
            trial["lock_us"] / 1000,
            trial["prepare_us"] / 1000,
            trial["verify_us"] / 1000,
            "0/0",
        ]
        print(" | ".join(map(str, values)))
assert seen and all((*cell[:-1], not cell[-1]) in seen for cell in seen)
