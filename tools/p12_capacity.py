"""P11-compatible real CLI seed. Never opens an existing user store."""

import argparse
import json
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path


def size(db):
    with sqlite3.connect(f"file:{db}?mode=ro&immutable=1", uri=True) as cx:
        result = dict(
            cx.execute("SELECT kind,sum(length(data)) FROM objects GROUP BY kind")
        )
        result["certificates"], result["certificate_payload"] = cx.execute(
            "SELECT count(*),coalesce(sum(length(id)+length(kind)+length(prefix)),0) FROM certified"
        ).fetchone()
        result["freelist"] = cx.execute("PRAGMA freelist_count").fetchone()[0]
    cx.close()
    for suffix in ["", "-wal", "-shm"]:
        path = Path(str(db) + suffix)
        result["db" + suffix] = path.stat().st_size if path.exists() else 0
        result["allocated" + suffix] = (
            path.stat().st_blocks * 512 if path.exists() else 0
        )
    return result


def run(binary, root, baseline):
    def call(db, *args):
        out = subprocess.check_output([binary, "--db", db, *args], cwd=root, timeout=90)
        return json.loads(out) if out else None

    db = root / "hub"
    tip = call(db, "init")
    paths = [f"f{i:04d}" for i in range(4000)]
    for p in paths:
        (root / p).write_bytes(p.encode())
    start = time.monotonic()
    tip = call(db, "record-fast", "work", tip["head"], "0", ".", "seed", "seed", *paths)
    call(db, "submit", "main", tip["head"], "pending")
    before = size(db)
    print(
        json.dumps({"seed_s": time.monotonic() - start, "before": before}), flush=True
    )
    assert before["certificates"] >= 4000
    if baseline:
        return
    start = time.monotonic()
    plan = call(db, "gc")
    assert before == size(db)
    planned = time.monotonic()
    call(db, "gc", "--apply", plan["token"])
    finished = time.monotonic()
    after = size(db)
    print(
        json.dumps(
            {
                "plan_ms": (planned - start) * 1000,
                "apply_ms": (finished - planned) * 1000,
                "plan": plan,
                "after": after,
            }
        ),
        flush=True,
    )
    assert after["certificates"] == 0
    assert all(after[k] == before[k] for k in ("blob", "commit", "node"))
    assert after["db"] < before["db"] and after["allocated"] < before["allocated"]
    call(db, "send", tip["head"], "bundle")
    other = root / "other"
    call(other, "init")
    call(other, "receive", "bundle", "restore")
    call(other, "audit", tip["head"])
    with sqlite3.connect(other) as cx:
        assert {
            x[0] for x in cx.execute("SELECT data FROM objects WHERE kind='blob'")
        } == {p.encode() for p in paths}
    cx.close()
    print("restored 4000 bodies, complete history audit passed")
    for request in ("cold", "warm"):
        start = time.monotonic()
        call(db, "submit", "main", tip["head"], request)
        print(
            request,
            "submit ms",
            (time.monotonic() - start) * 1000,
            "cache rows",
            size(db)["certificates"],
        )


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("binary", type=Path)
    ap.add_argument("--baseline", action="store_true")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(dir=Path("target/p12-15").resolve()) as tmp:
        run(args.binary.resolve(), Path(tmp), args.baseline)
    assert not Path(tmp).exists()
