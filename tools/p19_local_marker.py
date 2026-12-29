"""Recover an old hub's unchecked missing candidate locally or through real TLS."""

import argparse
import json
import sqlite3
import time
from contextlib import closing
from pathlib import Path

from p19_remeasure import guard
from p19_resume import Probe, partial_copy


def marker(lab, candidate):
    with closing(sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)) as db:
        return db.execute(
            "SELECT c.attempt, h.attempt, h.incomplete, h.proof FROM hub_attempts h "
            "LEFT JOIN check_attempts c USING(candidate) WHERE h.candidate=?",
            (candidate,),
        ).fetchone()


def exercise(lab, binary, before, managed):
    seed = lab.seed({"check": b"ok", "x": b"old"})
    base = seed["head"]
    lab.start()
    source = lab.work("a", base, {"x": b"new"})
    assert lab.rpc("a", "push", base, source, "work")["complete"]
    receipt = lab.hub("a", "submit", source, "job")
    assert receipt["adopted"] is None
    first = lab.hub("op", "select", "hub/a/job")["candidate"]
    lab.stop()
    partial_copy(lab, {first})
    lab.start()
    lab.hub("op", "check", first, fail=True)
    assert lab.gap and lab.gap["object"] == first
    assert lab.hub("op", "select", "hub/a/job")["candidate"] == first
    lab.stop()
    assert marker(lab, first) == (None, None, 1, None)
    # Switch executables only after stopping the old synthetic server.
    lab.binary = binary.resolve(strict=True)
    if managed:
        return recover_managed(lab, managed, before, seed, source, first, receipt)
    verified = lab.cli("hub", "verify-rule", first, "../rule.json")
    assert not verified["reused"]
    adopted = lab.cli("hub", "adopt", verified["proof"], "local", fail=before)
    tip = lab.cli("hub", "tip", "main")
    if before:
        assert tip == seed
    else:
        assert tip == adopted == {"generation": seed["generation"] + 1, "head": source}
        lab.cli("hub", "audit", source)
        lab.cli("hub", "restore-all", source, "out")
        assert (lab.root / "hub/out/x").read_bytes() == b"new"
    return {
        "legacy_unknown": True,
        "fresh_check": True,
        "adopted": not before,
        "restored": int(not before),
    }


def recover_managed(lab, operation, before, seed, source, first, receipt):
    h = lab.hub
    lab.start()
    # Wrong role, unknown ID and a valid conflicting candidate cannot scope
    # another candidate's unknown marker or advance its attempt counter.
    for who, target in [("a", first), ("op", "f" * 64)]:
        h(who, "check", target, fail=True)
        assert lab.gap is None
    conflict = lab.work("b", seed["head"], {"x": b"other"})
    assert lab.rpc("b", "push", seed["head"], conflict, "work")["complete"]
    other = h("b", "submit", conflict, "job")
    second = h("op", "select", "hub/b/job")["candidate"]
    assert first != second
    control = h("op", "check", second)
    assert marker(lab, second) == (1, 1, 0, control["proof"])
    assert marker(lab, first) == (None, None, 1, None)
    assert h("op", "tip") == seed and h("a", "status", "job") == receipt

    action = ("check", first) if operation == "check" else ("settle", "hub/a/job", "go")
    result = h("op", *action, fail=before)
    if before:
        for attempt in (1, 2):
            if attempt == 2:
                lab.restart()
                h("op", *action, fail=True)
            assert lab.gap is None and marker(lab, first) == (attempt, None, 1, None)
            assert h("op", "tip") == seed and h("a", "status", "job") == receipt
        return {"op": operation, "refused_attempts": [1, 2], "adopted": False}

    proof = result["proof"]
    assert marker(lab, first) == (1, 1, 0, proof)
    assert proof != control["proof"]
    lab.restart()
    if operation == "check":
        assert not result["reused"] and h("op", "tip") == seed
        assert h("a", "status", "job") == receipt
        adopted = h("op", "publish", proof, "go")
        assert h("op", "publish", proof, "go") == adopted
    else:
        assert not result["replay"] and h("op", *action) == {**result, "replay": True}
        adopted = result["adopted"]
    assert adopted == {"head": source, "generation": seed["generation"] + 1}
    assert h("op", "tip") == adopted
    assert h("a", "status", "job") == {**receipt, "adopted": adopted}
    assert h("b", "status", "job") == other
    assert marker(lab, second) == (1, 1, 0, control["proof"])
    assert lab.rpc("op2", "pull", source, "copy")["complete"]
    lab.stop()
    for folder, head, body in [("base", seed["head"], b"old"), ("new", source, b"new")]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, folder)
        root = lab.root / "op2" / folder
        assert (root / "x").read_bytes() == body
        assert (root / "check").read_bytes() == b"ok"
    return {
        "op": operation,
        "legacy_unknown": True,
        "controls": ["ungranted", "unknown", "conflict"],
        "marker": list(marker(lab, first)[1:3]),
        "adopted": True,
        "replayed": True,
        "restored": 2,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--managed", choices=("check", "settle"))
    parser.add_argument("--before", action="store_true")
    args = parser.parse_args()
    assert __debug__
    guard()
    start = time.monotonic()
    with Probe.open(args.old) as lab:
        result = exercise(lab, args.binary, args.before, args.managed)
    assert time.monotonic() - start < 60
    print(json.dumps(result))


if __name__ == "__main__":
    main()
