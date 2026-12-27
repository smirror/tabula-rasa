"""Validate complete trial counts and produce a shareable aggregate (not raw inputs)."""

import itertools
import json
import math
import sys
from pathlib import Path


def percentile(values, fraction):
    return sorted(values)[math.ceil(len(values) * fraction) - 1]


def read(*filenames):
    for filename in filenames:
        with Path(filename).open() as stream:
            for line in stream:
                yield json.loads(line)


def rows(op, **dimensions):
    return [
        r
        for r in data
        if r["op"] == op and all(r[k] == v for k, v in dimensions.items())
    ]


def single(op, **dimensions):
    (result,) = rows(op, **dimensions)
    return result


data = list(read(*sys.argv[1:]))
sizes = sorted({r["n"] for r in data if r["op"] == "resources"})
assert sizes in ([4000], [4000, 40000, 400000]), "incomplete or invalid run"
assert len(rows("record")) == len(sizes) * 1323
print("# A12 集計（単位 µs、容量 byte）\n")
print(
    "N | K | W | view p50 | 初回 p50 | 継続 p50 | 継続 p95 | 最大 | ロック p95 | 最大索引読/新規 | 記録/s | 割当差 | 判定"
)
print("---|" * 12 + "---")
passed = 0
for n, k, w in itertools.product(sizes, [1, 2, 10], [1, 4, 16]):
    key = {"n": n, "k": k, "w": w}
    views = rows("view", **key)
    group = rows("record", **key)
    batch = single("batch", **key)
    assert len(group) == 21 * w and {(r["who"], r["i"]) for r in group} == set(
        itertools.product(range(w), range(21))
    )
    assert len(views) == w and {r["who"] for r in views} == set(range(w))
    assert all(v["stats"]["blob_bytes_read"] == k * 13 for v in views)
    warm = [r["us"] for r in group if r["i"]]
    cold = [r["us"] for r in group if not r["i"]]
    locks = [r["stats"]["lock_wait_us"] for r in group if r["i"]]
    reads = max(r["stats"]["node_reads"] for r in group)
    writes = max(r["stats"]["node_writes"] for r in group)
    blobs = max(r["stats"]["blob_bytes_read"] for r in group)
    p95 = percentile(warm, 0.95)
    ok = (
        p95 <= (25000 if w == 1 else 250000)
        and reads <= 60 * k
        and writes <= 13 * k
        and blobs == 0
    )
    passed += ok
    print(
        n,
        k,
        w,
        percentile([v["us"] for v in views], 0.5),
        percentile(cold, 0.5),
        percentile(warm, 0.5),
        p95,
        max(warm),
        percentile(locks, 0.95),
        f"{reads}/{writes}",
        round(21 * w * 1e6 / batch["us"], 2),
        batch["allocated_delta"],
        "達成" if ok else "未達",
        sep=" | ",
    )
print(
    f"\n達成 {passed}/{len(sizes) * 9}。記録 {len(rows('record'))} 件（各作業 初回1＋継続20）。\n"
)
print(
    "N | 初期化 | 初期割当 | 2パス取得 | 取得 byte (内容) | main採用 | 採用/s 換算 | CPU user/sys 秒 | 最大 RSS"
)
print("---|" * 8 + "---")
for n in sizes:
    seed, fetch, adopt, cpu = [
        single(op, n=n) for op in ["seed", "fetch", "adopt", "resources"]
    ]
    s = fetch["stats"]
    print(
        n,
        seed["us"],
        seed["allocated"],
        fetch["us"],
        f"{s['object_bytes_read']} ({s['blob_bytes_read']})",
        adopt["us"],
        round(1e6 / adopt["us"], 3),
        f"{cpu['user']}/{cpu['system']}",
        cpu["rss"],
        sep=" | ",
    )
if rows("control"):
    print(
        "\nCLI (N=4000 K=2 W=1) | 初期作業準備 | 展開件数 | 初回 | 継続 p50 | 継続 p95"
    )
    print("---|" * 5 + "---")
    for name in ["git-wt", "git-sparse", "jj-sparse", "tabula-cli"]:
        init = single("control-init", tool=name)
        times = rows("control", tool=name)
        assert [t["i"] for t in times] == list(range(21))
        warm = [r["us"] for r in times[1:]]
        print(
            name,
            init["us"],
            init["files"],
            times[0]["us"],
            percentile(warm, 0.5),
            percentile(warm, 0.95),
            sep=" | ",
        )
