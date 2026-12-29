"""Lose a synthetic candidate or proof at a read boundary; restore only its bytes."""

import argparse
import json
import select
import sqlite3
import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

from p19_candidate_read import attempt
from p19_remeasure import guard
from p19_resume import Probe


def lose(lab, key, kind, fault):
    with closing(sqlite3.connect(lab.root / "hub/repo")) as db:
        saved = db.execute(
            "SELECT data FROM objects WHERE id=? AND kind=?", (key, kind)
        ).fetchone()[0]
        sql = (
            "DELETE FROM objects WHERE id=?"
            if fault == "missing"
            else "UPDATE objects SET data=x'00' WHERE id=?"
        )
        assert db.execute(sql, (key,)).rowcount == 1
        db.commit()
    return saved


def restore(lab, key, kind, fault, saved):
    assert lab.server is None
    with closing(sqlite3.connect(lab.root / "hub/repo")) as db:
        if fault == "missing":
            db.execute("INSERT INTO objects VALUES(?,?,?)", (key, kind, saved))
        else:
            assert (
                db.execute(
                    "UPDATE objects SET data=? WHERE id=? AND data=x'00'", (saved, key)
                ).rowcount
                == 1
            )
        db.commit()


def local(lab, fault, gated, before, proof_object=False):
    def cli(*args, **kwargs):
        return lab.cli("hub", *args, **kwargs)

    seed = lab.seed({"check": b"ok", "x": b"old"})
    head = lab.save("hub", "work", "second", {"x": b"new"})
    receipt = cli("submit", "main", head, "one")
    cid = cli("batch", "main")["candidate"]
    rule = "../rule.json"
    proof = cli("verify-rule", cid, rule)["proof"]
    key, kind = (proof, "verified") if proof_object else (cid, "candidate")
    if proof_object:
        control = cli("propose", "main", head)
        assert control != cid
        assert cli("verify-rule", control, rule, "--prior", proof)["reused"]
    intact = cli("retry-batch", proof)
    assert not intact["recomposed_from_prior"] and intact["batch"]["candidate"] == cid
    assert attempt(lab, cid) == 1
    if gated:
        point = "retry-fallback"
        with subprocess.Popen(
            [lab.binary, "--db", "repo", "retry-batch", proof],
            cwd=lab.root / "hub",
            env={**lab.env, "TABULA_HUB_GATE": point},
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        ) as child:
            try:
                assert select.select([child.stdout], [], [], 8)[0]
                assert json.loads(child.stdout.readline()) == {"gate": point}
                saved = lose(lab, key, kind, fault)
                out, err = child.communicate(b"continue\n", timeout=10)
                assert child.returncode == 1 and not out and err
            finally:
                if child.poll() is None:
                    child.kill()
    else:
        saved = lose(lab, key, kind, fault)
        cli("retry-batch", proof, fail=True)
    observed = attempt(lab, cid)
    assert observed == (1 if before else 2)
    restore(lab, key, kind, fault, saved)
    other = cli("propose", "main", lab.save("hub", "work", "third", {"y": b"other"}))
    reused = cli("verify-rule", other, rule, "--prior", proof)["reused"]
    if proof_object:
        assert attempt(lab, other) == 1 and attempt(lab, control) == 1
    assert reused == before and cli("tip", "main") == seed
    assert cli("status", "main", "one") == receipt
    adopted = cli("adopt", proof, "done", fail=not before)
    if not before:
        assert attempt(lab, cid) == observed and cli("tip", "main") == seed
        fresh = cli("verify-rule", cid, rule, "--prior", proof)
        assert (
            not fresh["reused"] and fresh["proof"] != proof and attempt(lab, cid) == 3
        )
        cli("adopt", proof, "done", fail=True)
        adopted = cli("adopt", fresh["proof"], "done")
        assert cli("adopt", fresh["proof"], "done") == adopted
    assert adopted == {"head": head, "generation": seed["generation"] + 1}
    cli("send", head, "new.bundle")
    lab.cli("op", "receive", "../hub/new.bundle", "copy")
    audit(lab, seed, adopted)
    return {
        "fault": fault,
        "gated": gated,
        "observed": observed,
        "reused": reused,
        "old_adopted": before,
        "final_attempt": attempt(lab, cid),
        "restored": 2,
    }


def audit(lab, seed, adopted):
    for folder, tip, body in [("base", seed, b"old"), ("final", adopted, b"new")]:
        lab.cli("op", "audit", tip["head"])
        lab.cli("op", "restore-all", tip["head"], folder)
        root = lab.root / "op" / folder
        assert (root / "x").read_bytes() == body and (
            root / "check"
        ).read_bytes() == b"ok"
        assert not (root / "y").exists()


def marker(lab, cid):
    with closing(sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)) as db:
        return db.execute(
            "SELECT attempt,incomplete FROM hub_attempts WHERE candidate=?", (cid,)
        ).fetchone()


def managed(lab, op, reader, fault, before, proof_object=False):
    lab.policy["members"]["c"]["grants"] = ["adopt" if op == "publish" else "verify"]
    lab.configure()
    seed = lab.seed({"check": b"ok", "x": b"old"})
    lab.start()
    h = lab.hub
    receipts = {}
    for who, path in [("a", "x"), ("b", "y")]:
        head = lab.work(who, seed["head"], {path: b"new"})
        assert lab.rpc(who, "push", seed["head"], head, "work")["complete"]
        receipts[who] = h(who, "submit", head, "job")
    cid = h("op", "select", "hub/a/job")["candidate"]
    proof = h("op", "check", cid)["proof"]
    other = h("op", "select", "hub/b/job")["candidate"]
    joined = h("op", "prepare")["candidate"]
    assert len({cid, other, joined}) == 3 and marker(lab, cid) == (1, 0)
    key, kind = (proof, "verified") if proof_object else (cid, "candidate")
    caller = "op" if reader else "c"
    if proof_object:
        # Keep both joined and other on their first attempt for the race and
        # the post-repair probe. Only a first attempt can reuse a prior.
        base = seed["head"]
        extra = lab.work("a", base, {"x": b"extra"}, task="extra", request="extra")
        assert lab.rpc("a", "push", base, extra, "extra")["complete"]
        assert h("a", "submit", extra, "extra")["adopted"] is None
        control = h("op", "select", "hub/a/extra")["candidate"]
        assert control not in (cid, joined, other)
        assert h("op", "retry", proof)["candidate"] == cid
        verifier = caller if op == "reuse" else "op"
        assert h(verifier, "check", control, "--prior", proof)["reused"]
        assert marker(lab, cid) == (1, 0)
    args = {
        "check": ("check", cid),
        "publish": ("publish", proof, "done"),
        "retry": ("retry", proof),
        "reuse": ("check", joined, "--prior", proof),
    }[op]
    lab.stop()
    point = "check-reread" if op == "check" else "proof-reread"
    lab.start(gate=point)
    with ThreadPoolExecutor(1) as pool:
        blocked = pool.submit(h, caller, *args, fail=True)
        try:
            lab.gated(point)
            assert not blocked.done()
            assert attempt(lab, cid) == (2 if op == "check" else 1)
            saved = lose(lab, key, kind, fault)
        finally:
            lab.release()
        blocked.result(timeout=10)
    # The old publish path attributed a missing candidate to the head,
    # not to the proof requested by the operator.
    need = (
        reader
        and fault == "missing"
        and (op == "publish" or (not before and op in ("check", "retry")))
    )
    boundary = cid if op == "check" else proof
    if before and op == "publish":
        boundary = receipts["a"]["submission"]["source"]
    expected = {
        "operation": op,
        "boundary": boundary,
        "kind": kind,
        "object": key,
        "version": None,
        "prefix": None,
    }
    assert lab.gap == (expected if need else None), (op, reader, fault, "response")
    if proof_object and op == "retry":
        # Retry requires read before preflight, so a verify-only caller
        # cannot reach the gate or be credited with retiring the attempt.
        assert marker(lab, cid) == (1, 1)
        h("c", *args, fail=True)
        assert lab.gap is None
    lab.stop()
    observed = attempt(lab, cid)
    state = marker(lab, cid)
    assert observed == (2 if op == "check" or before else 1)
    assert state == ((1, 0) if before else (observed, 1)), (op, state)
    restore(lab, key, kind, fault, saved)
    lab.start()
    assert h("op", "tip") == seed and all(
        h(w, "status", "job") == r for w, r in receipts.items()
    )
    if proof_object:
        # The restored proof is readable for calculation, not authorization.
        assert h("op", "retry", proof)["candidate"] == cid
        assert marker(lab, cid) == state
    assert not h("op2", "check", other, "--prior", proof)["reused"]
    if proof_object:
        assert attempt(lab, other) == 1 and marker(lab, control) == (1, 0)
    h("op", "publish", proof, "done", fail=True)
    assert lab.gap is None and h("op", "tip") == seed
    fresh = h("op", "check", cid, "--prior", proof)
    assert not fresh["reused"] and fresh["proof"] != proof
    assert marker(lab, cid) == (observed + 1, 0)
    assert attempt(lab, cid) == observed + 1
    h("op", "publish", proof, "done", fail=True)
    assert lab.gap is None
    publisher = caller if proof_object and op == "publish" else "op"
    adopted = h(publisher, "publish", fresh["proof"], "done")
    assert h(publisher, "publish", fresh["proof"], "done") == adopted
    assert adopted["generation"] == seed["generation"] + 1
    assert adopted["head"] == receipts["a"]["submission"]["source"]
    assert h("a", "status", "job") == {**receipts["a"], "adopted": adopted}
    assert h("b", "status", "job") == receipts["b"]
    assert lab.rpc("op", "pull", adopted["head"], "restore")["complete"]
    lab.stop()
    audit(lab, seed, adopted)
    return {
        "op": op,
        "read": reader,
        "fault": fault,
        "need": need,
        "boundary": ("head" if before else "candidate" if op == "check" else "proof")
        if need
        else None,
        "observed": observed,
        "marker": state,
        "reused": False,
        "old_adopted": False,
        "final_attempt": observed + 1,
        "restored": 2,
    }


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("mode", choices=["normal", "fallback", "tls"])
    p.add_argument("--before", action="store_true")
    p.add_argument(
        "--proof-object",
        action="store_true",
        help="fault verified bytes instead of the candidate; --before applies only to CLI",
    )
    args = p.parse_args()
    assert __debug__ and (args.proof_object or args.mode != "normal" or not args.before)
    cases = (
        [
            ("check", True),
            ("check", False),
            ("publish", True),
            ("publish", False),
            ("retry", True),
            ("reuse", True),
        ]
        if args.mode == "tls"
        else [(None, None)]
    )
    if args.proof_object and args.mode == "tls":
        cases = [(op, read) for op, read in cases if op != "check"]
        cases.append(("reuse", False))
    rows = []
    for op, reader in cases:
        for fault in ("missing", "corrupt"):
            guard()
            with Probe.open(args.binary) as lab:
                if op:
                    row = managed(
                        lab,
                        op,
                        reader,
                        fault,
                        before=args.before and not args.proof_object,
                        proof_object=args.proof_object,
                    )
                else:
                    row = local(
                        lab,
                        fault,
                        args.mode == "fallback",
                        args.before,
                        args.proof_object,
                    )
                if args.proof_object:
                    row["kind"] = "verified"
                rows.append(row)
    print(json.dumps(rows))
