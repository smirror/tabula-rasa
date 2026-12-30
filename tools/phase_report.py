"""Summarize the matched --phases trials, never the source or object IDs."""

import itertools
import json
import sys
from pathlib import Path

cases = [json.loads(s) for s in Path(sys.argv[1]).read_text().splitlines()]
expected = {(4000, 1), (4000, 32), (4000, 128), (40000, 1), (400000, 1)}
assert len(cases) == len(expected) and {(c["n"], c["h"]) for c in cases} == expected
print(
    "# P6 工程別集計\n\n[条件と単位](https://github.com/smirror/tabula-rasa/issues/28#issuecomment-8211245239)。時間はµs、本文と新規オブジェクト、展開はbyte、DBは変更行数。"
)
for phase, label in [
    ("proposal", "候補計算"),
    ("verify", "検証"),
    ("complete", "完全性検査"),
    ("publish", "先端更新"),
]:
    print(f"\n## {label}\n")
    print(
        "N | H | 回 | 方式 | 列挙パス | パス照会 | 参照先ファイル | 版読取 | ノード読取 | 本文読取 | 新規オブジェクト | 展開 | DB | 時間"
    )
    print("|".join(["---"] * 14))
    for case in cases:
        assert case["matched"] and len(case["rows"]) == 4
        for stage, full in itertools.product(("cold", "warm"), (False, True)):
            (row,) = [
                r for r in case["rows"] if r["round"] == stage and r["full"] == full
            ]
            s = row[phase]["stats"]
            values = [
                case["n"],
                case["h"],
                "初回" if stage == "cold" else "継続",
                "全件" if full else "増分",
            ]
            values.extend(
                s[k]
                for k in [
                    "paths_enumerated",
                    "path_lookups",
                    "closure_files",
                    "commit_reads",
                    "node_reads",
                    "blob_bytes_read",
                    "object_bytes_written",
                    "materialized_bytes",
                    "rows_written",
                ]
            )
            print(" | ".join(map(str, [*values, row[phase]["us"]])))
