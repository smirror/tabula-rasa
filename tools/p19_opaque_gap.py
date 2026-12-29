"""A single non-reader encounters a gap; no other operator observes it before repair."""

import argparse
import json
import sqlite3
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

from p18_faults import interrupt
from p19_candidate_read import damage, repair
from p19_managed_gap import restore_proof
from p19_remeasure import guard
from p19_resume import Probe, partial_copy

CASES = (
    "check",
    "check-original",
    "publish",
    "publish-proof",
    "ungranted",
    "unknown",
    "intact",
)


READ_CASES = (
    "check-corrupt",
    "check-reader-corrupt",
    "publish-corrupt",
    "retry-corrupt",
    "check-reader-missing",
    "unknown-corrupt",
    "ungranted-corrupt",
    "wrong-proof-corrupt",
)

RACE_CASES = (
    "register-race-missing",
    "register-race-corrupt",
)


def exercise(lab, case, before, intermediate):
    publishing = case.startswith("publish")
    corrupt = case.endswith("-corrupt")
    must_retire = (
        publishing or case.startswith(("check", "retry")) or case in RACE_CASES
    )
    lab.policy["members"]["c"]["grants"] = ["adopt" if publishing else "verify"]
    if "reader" in case or case.startswith("retry"):
        lab.policy["members"]["c"]["grants"].append("read")
    lab.configure()
    seed = lab.seed({"check": b"ok", "x": b"old", "y": b"old"})
    base = seed["head"]
    lab.start()
    h = lab.hub
    receipts = {}
    for who, path in [("a", "x"), ("b", "y")]:
        head = lab.work(who, base, {path: who.encode()})
        assert lab.rpc(who, "push", base, head, "work")["complete"]
        receipts[who] = h(who, "submit", head, "job")
    first = h("op", "select", "hub/a/job")["candidate"]
    proof = h("op", "check", first)["proof"]
    joined = h("op", "prepare")["candidate"]
    assert joined != first
    lab.stop()
    missing = proof if case == "publish-proof" else first
    if case not in ("intact", *RACE_CASES):
        if corrupt:
            damage(lab, first, True)
        else:
            partial_copy(lab, {missing})
    marker = None
    gate = "before-register-proof" if case in RACE_CASES else None
    lab.start(gate=gate)
    if case == "check-race":
        with interrupt(lab, "observed-gap", "c", "check", first):
            if intermediate:
                assert h("op", "select", "hub/a/job")["candidate"] == first
            else:
                # Prove that no other connection can restore evidence between
                # observing absence and committing the invalidation.
                with closing(sqlite3.connect(lab.root / "hub/repo", timeout=0)) as db:
                    try:
                        db.execute("BEGIN IMMEDIATE")
                    except sqlite3.OperationalError as err:
                        assert err.sqlite_errorcode == sqlite3.SQLITE_BUSY
                    else:
                        raise AssertionError("unfenced candidate gap")
        assert lab.gap is None
        assert h("op", "select", "hub/a/job")["candidate"] == first
        lab.restart()
    elif case in RACE_CASES:
        raced_proof = None
        with ThreadPoolExecutor(1) as pool:
            blocked = pool.submit(h, "op", "check", first, fail=not before)
            try:
                lab.gated(gate)
                assert not blocked.done()
                with closing(sqlite3.connect(lab.root / "hub/repo")) as db:
                    saved = db.execute(
                        "SELECT data FROM objects WHERE id=? AND kind='candidate'",
                        (first,),
                    ).fetchone()[0]
                    assert (
                        db.execute(
                            "SELECT attempt FROM check_attempts WHERE candidate=?",
                            (first,),
                        ).fetchone()[0]
                        == 2
                    )
                    if gate == "before-register-proof":
                        rows = db.execute(
                            "SELECT id,data FROM objects WHERE kind='verified'"
                        ).fetchall()
                        matches = [
                            oid
                            for oid, raw in rows
                            if json.loads(raw).get("candidate") == first
                            and json.loads(raw).get("attempt") == 2
                        ]
                        assert len(matches) == 1
                        raced_proof = matches[0]
                    if corrupt:
                        db.execute(
                            "UPDATE objects SET data=x'00' WHERE id=? AND kind='candidate'",
                            (first,),
                        )
                    else:
                        db.execute(
                            "DELETE FROM objects WHERE id=? AND kind='candidate'",
                            (first,),
                        )
                    db.commit()
                h("c", "check", first, fail=True)
                assert lab.gap is None
                with closing(
                    sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)
                ) as db:
                    assert db.execute(
                        "SELECT attempt,incomplete FROM hub_attempts WHERE candidate=?",
                        (first,),
                    ).fetchone() == (2, 1)
                if corrupt:
                    with closing(sqlite3.connect(lab.root / "hub/repo")) as db:
                        db.execute(
                            "UPDATE objects SET data=? WHERE id=? AND kind='candidate'",
                            (saved, first),
                        )
                        db.commit()
                else:
                    assert h("op", "select", "hub/a/job")["candidate"] == first
            finally:
                lab.release()
            res = blocked.result(timeout=10)
        if before:
            raced_proof = res["proof"]
        else:
            assert res is None and lab.gap is None
        with closing(
            sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)
        ) as db:
            marker = db.execute(
                "SELECT attempt,incomplete FROM hub_attempts WHERE candidate=?",
                (first,),
            ).fetchone()
            registered = (
                db.execute(
                    "SELECT count(*) FROM hub_proofs WHERE id=?", (raced_proof,)
                ).fetchone()[0]
                if raced_proof
                else 0
            )
        assert marker == (2, int(not before)), (case, marker)
        assert registered == int(before)
        lab.restart()
        if not before:
            h("op", "publish", proof, "stale1", fail=True)
            assert lab.gap is None and h("op", "tip") == seed
        if raced_proof:
            proof = raced_proof
    elif case == "intact":
        # No read is needed for a complete authorized verification.
        current = h("c", "check", first)["proof"]
        assert current != proof
    else:
        if case.startswith("retry"):
            h("c", "retry", proof, fail=True)
        elif case == "wrong-proof-corrupt":
            h("op", "publish", first, "wrong", fail=True)
        elif publishing:
            h("c", "publish", proof, "private", fail=True)
        else:
            h(
                "a" if case.startswith("ungranted") else "c",
                "check",
                "f" * 64 if case.startswith("unknown") else first,
                fail=True,
            )
        if case == "check-reader-missing":
            assert lab.gap["object"] == first and lab.gap["kind"] == "candidate"
        else:
            assert lab.gap is None
        lab.stop()
        if case in READ_CASES:
            with closing(
                sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)
            ) as db:
                marker = db.execute(
                    "SELECT attempt,incomplete FROM hub_attempts WHERE candidate=?",
                    (first,),
                ).fetchone()
            assert marker == (1, int(must_retire and (not before or not corrupt))), (
                case,
                marker,
            )
        if corrupt:
            repair(lab, first, True)
        if case in ("check-original", "publish-proof"):
            restore_proof(lab, missing, "verified" if missing == proof else "candidate")
        lab.start()
        if case not in ("check-original", "publish-proof"):
            assert h("op", "select", "hub/a/job")["candidate"] == first
        lab.restart()
    assert h("op", "tip") == seed and all(
        h(w, "status", "job") == r for w, r in receipts.items()
    )
    if case == "check-local":
        lab.stop()
        lab.cli("hub", "adopt", proof, "local", fail=True)
        fresh = lab.cli("hub", "verify-rule", first, "../rule.json")["proof"]
        reused = lab.cli(
            "hub", "verify-rule", joined, "../rule.json", "--prior", fresh
        )["reused"]
        assert reused == (not intermediate)
        result = lab.cli("hub", "adopt", fresh, "local", fail=intermediate)
        if not intermediate:
            assert result["generation"] == seed["generation"] + 1
        else:
            assert lab.cli("hub", "tip", "main") == seed
        return {
            "case": case,
            "fresh_local_reuse": reused,
            "fresh_local_adopted": not intermediate,
        }
    # First eligible attempt on a different candidate with identical rule inputs.
    reused = h("op2", "check", joined, "--prior", proof)["reused"]
    expect_old = (not must_retire or before or intermediate) and case != "intact"
    if case == "check-reader-missing":
        expect_old = False
    assert reused == expect_old, (case, "reuse")
    if expect_old:
        adopted = h("op", "publish", proof, "done")
    else:
        h("op", "publish", proof, "done", fail=True)
        assert lab.gap is None and h("op", "tip") == seed
        if case != "intact":
            new = h("op2", "check", first, "--prior", proof)
            assert not new["reused"] and new["proof"] != proof
            current = new["proof"]
        assert h("a", "status", "job") == receipts["a"]
        h("op", "publish", proof, "done", fail=True)
        assert lab.gap is None
        adopted = h("op", "publish", current, "done")
        assert h("op", "publish", current, "done") == adopted
    assert adopted["generation"] == seed["generation"] + 1
    assert h("a", "status", "job") == {**receipts["a"], "adopted": adopted}
    assert h("b", "status", "job") == receipts["b"]
    assert lab.rpc("op2", "pull", adopted["head"], "restore")["complete"]
    lab.stop()
    if case in RACE_CASES and not before:
        with closing(
            sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)
        ) as db:
            assert db.execute(
                "SELECT attempt,incomplete FROM hub_attempts WHERE candidate=?",
                (first,),
            ).fetchone() == (3, 0)
    for i, (version, body) in enumerate([(base, b"old"), (adopted["head"], b"a")]):
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, f"v{i}")
        folder = lab.root / "op2" / f"v{i}"
        assert (folder / "x").read_bytes() == body and (
            folder / "y"
        ).read_bytes() == b"old"
    return {
        "case": case,
        "marker": marker,
        "opaque": case not in ("intact", "check-reader-missing"),
        "must_retire": must_retire,
        "old_reused": reused,
        "old_published": expect_old,
        "fresh_only": not expect_old,
        "restored": 2,
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--before", action="store_true")
    p.add_argument(
        "--intermediate",
        action="store_true",
        help="expect the review regressions before locking and attempt scoping",
    )
    p.add_argument(
        "--case",
        choices=(*CASES, *READ_CASES, *RACE_CASES, "check-local", "check-race"),
        action="append",
    )
    p.add_argument("--candidate-reads", action="store_true")
    p.add_argument("--same-attempt-races", action="store_true")
    args = p.parse_args()
    assert __debug__
    default = (
        RACE_CASES
        if args.same_attempt_races
        else READ_CASES
        if args.candidate_reads
        else CASES
    )
    rows = []
    for case in args.case or default:
        guard()
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = exercise(lab, case, args.before, args.intermediate)
        assert time.monotonic() - start < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
