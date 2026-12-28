"""Compare matched cells. Each win is strictly better, not a significance test."""

import itertools
import json
import sys
from pathlib import Path


def samples(paths):
    cells = {}
    for path in paths:
        for line in Path(path).read_text().splitlines():
            trial = json.loads(line)
            cfg = trial["cell"]
            key = tuple(cfg[k] for k in ("target", "prebuilt", "n", "k", "w", "queued"))
            assert key not in cells
            w = cfg["w"]
            rows = trial["rows"]
            assert len(rows) == 21 * w and {
                (x["who"], x["round"]) for x in rows
            } == set(itertools.product(range(w), range(1, 22)))
            assert trial["pending"] == trial["failed"] == 0
            assert all(
                0 < r["submit_us"] <= r["total_us"]
                and ((r["receipt_us"] is not None) == cfg["queued"])
                for r in rows
            )
            warm = sorted(r["submit_us"] for r in rows if r["round"] > 1)
            cells[key] = (
                warm[19 * w - 1],
                trial["wall_us"],
                trial["checks"],
                trial["retries"],
            )
    return cells


cells = samples(sys.argv[1:])
assert len(cells) == 216
print("先端 | 入力 | p95短縮 | 処理量増 | 両方改善 | 検証 単件→一括 | 再検証 単件→一括")
print("---|---|---|---|---|---|---")
for target, prebuilt in itertools.product(("feature", "main"), (True, False)):
    pairs = [
        [cells[target, prebuilt, n, k, w, q] for q in (False, True)]
        for n, k, w in itertools.product((4000, 40000, 400000), (1, 2, 10), (1, 4, 16))
    ]
    wins = [
        sum(all(b[i] < a[i] for i in indexes) for a, b in pairs)
        for indexes in ([0], [1], [0, 1])
    ]
    counts = [
        "→".join(str(sum(pair[q][i] for pair in pairs)) for q in range(2))
        for i in (2, 3)
    ]
    print(
        " | ".join(
            [
                target,
                "済" if prebuilt else "記録",
                *(f"{win}/27" for win in wins),
                *counts,
            ]
        )
    )
