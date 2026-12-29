"""Disposable mTLS cases for registered candidate and verification gaps."""

import argparse
import json
import os
import shutil
import sqlite3
import time
from contextlib import closing
from pathlib import Path

from p19_resume import Probe, partial_copy

CASES = (
    "candidate",
    "verified",
    "both",
    "reused-candidate",
    "reused-verified",
    "published-candidate",
    "published-verified",
)


def restore_proof(lab, proof, kind="verified"):
    # An offline control, NOT a way for a client to supply verification.
    # Copy only the original bytes, never registrations, attempts or refs.
    assert lab.server is None
    with (
        closing(
            sqlite3.connect(f"file:{lab.root}/offline-full/repo?mode=ro", uri=True)
        ) as src,
        closing(sqlite3.connect(lab.root / "hub/repo")) as dest,
    ):
        row = src.execute(
            "SELECT id,kind,data FROM objects WHERE id=? AND kind=?", [proof, kind]
        ).fetchone()
        assert row
        dest.execute("INSERT INTO objects VALUES(?,?,?)", row)
        dest.commit()


def exercise(lab, case, expect_refused):
    published = case.startswith("published-")
    lost_candidate = case.endswith("candidate") or case == "both"
    lost_proof = case.endswith("verified") or case == "both"
    lab.policy["members"]["c"]["grants"] = ["verify", "adopt"]  # no read
    lab.configure()
    files = {"check": b"ok", "x": b"old-x", "y": b"old-y"}
    seed = lab.seed(files)
    base = seed["head"]
    # Local admin objects are real, but neither is hub-registered.
    local, local_proof = (
        lab.scalar("hub", f"SELECT id FROM objects WHERE kind='{kind}'")
        for kind in ("candidate", "verified")
    )
    lab.start()
    h = lab.hub
    receipts = {}
    for who, path in [("a", "x"), ("b", "y")]:
        head = lab.work(who, base, {path: who.encode()})
        assert lab.rpc(who, "push", base, head, "job")["complete"]
        receipts[who] = h(who, "submit", head, "job")
    retired = h("op", "select", "hub/b/job")["candidate"]
    inactive = h("op", "check", retired)["proof"]
    lab.configure()  # identical rights, new revision
    one = h("op", "select", "hub/a/job")["candidate"]
    superseded = h("op", "check", one)["proof"]
    prior = h("op", "check", one)["proof"]
    batch = h("op", "prepare")
    assert batch["included"] == ["hub/a/job", "hub/b/job"]
    candidate = batch["candidate"]
    flags = ["--prior", prior] if case.startswith("reused-") else []
    checked = h("op", "check", candidate, *flags)
    assert checked["reused"] == bool(flags)
    proof = checked["proof"]
    joined = json.loads(
        lab.scalar("hub", f"SELECT data FROM objects WHERE id='{candidate}'")
    )["head"]
    expected = {"generation": seed["generation"] + 1, "head": joined}
    if published:
        assert h("op", "publish", proof, "done") == expected
    lab.stop()
    missing = {retired, inactive, superseded}
    if lost_candidate:
        missing.add(candidate)
    if lost_proof:
        missing.add(proof)
    partial_copy(lab, missing)
    lab.start()
    denials = needs = 0

    def deny(who, *args):
        nonlocal denials
        h(who, *args, fail=True)
        assert lab.gap is None, (case, who, args[0])
        denials += 1

    def need(who, kind, obj, op, key, *args):
        nonlocal needs
        h(who, op, key, *args, fail=True)
        wanted = {
            "operation": op,
            "boundary": key,
            "kind": kind,
            "object": obj,
            "version": None,
            "prefix": None,
        }
        assert lab.gap == (None if expect_refused else wanted), (case, who, op)
        needs += 1

    def unchanged(tip):
        assert h("op", "tip") == tip
        for who, receipt in receipts.items():
            assert h(who, "status", "job") == {
                **receipt,
                "adopted": None if tip == seed else tip,
            }

    # No grants, missing read, local-only, old revision, missing superseded
    # proof, unknown, and existing objects of a different type.
    for who in ("a", "c"):
        # A verify-only operator may run a complete check, not read a gap.
        if who == "a" or lost_candidate:
            deny(who, "check", candidate, *flags)
        deny(who, "retry", proof)
        deny(who, "publish", proof, "no")
    unknown = "e" * 64
    for key in (base, prior, local, retired, unknown):
        deny("op", "check", key)
    for key in (base, one, local_proof, inactive, superseded, unknown):
        deny("op", "retry", key)
        deny("op", "publish", key, "no")

    if published:
        # The ledger permits only the exact historical response. It must not
        # depend on intact evidence, a new key, or a different publisher.
        lab.restart()
        assert h("op", "publish", proof, "done") == expected
        deny("op", "publish", prior, "done")
        deny("op2", "publish", proof, "done")
        deny("op", "publish", proof, "again")
        deny("op", "check", candidate)
    else:
        for operator in ("op", "op2"):
            if lost_candidate:
                need(operator, "candidate", candidate, "check", candidate, *flags)
            kind, obj = ("verified", proof) if lost_proof else ("candidate", candidate)
            need(operator, kind, obj, "retry", proof)
            need(operator, kind, obj, "publish", proof, "done")
            unchanged(seed)
            lab.restart()
        # An optional prior remains a cache hint, not a required input. Use
        # a distinct first attempt with matching check inputs to prove a miss.
        extra = lab.work("a", base, {"x": b"extra"}, task="extra", request="extra")
        assert lab.rpc("a", "push", base, extra, "extra")["complete"]
        assert h("a", "submit", extra, "extra")["adopted"] is None
        side = h("op", "select", "hub/a/extra")["candidate"]
        assert not h("op", "check", side, "--prior", proof)["reused"]
        # Re-select exactly the original two jobs, not the unrelated work.
        assert h("op2", "prepare", "--limit", "2")["candidate"] == candidate
        # Some cases regenerate entirely over TLS. In the others, even
        # restoring the exact prior bytes may only help recalculate a batch.
        supplement_first = case == "reused-verified"
        if supplement_first:
            lab.stop()
            restore_proof(lab, proof)
            lab.start()
        if not lost_proof or supplement_first:
            assert h("op", "retry", proof)["candidate"] == candidate
            lab.restart()
            if not expect_refused:
                deny("op", "publish", proof, "done")
        unchanged(seed)
        fresh = h("op2", "check", candidate, "--prior", proof)
        assert not fresh["reused"] and fresh["proof"] != proof
        deny("op", "retry", proof)
        deny("op", "publish", proof, "done")
        if case == "both":
            # A late supplement cannot revive a superseded attempt either.
            lab.stop()
            restore_proof(lab, proof)
            lab.start()
            deny("op", "retry", proof)
            deny("op", "publish", proof, "done")
        unchanged(seed)
        proof = fresh["proof"]
        assert h("op", "publish", proof, "done") == expected
        assert h("a", "status", "extra")["adopted"] is None
    unchanged(expected)
    assert h("op", "publish", proof, "done") == expected
    lab.policy["members"]["op"]["grants"] = ["read"]
    lab.configure()
    lab.restart()
    deny("op", "publish", proof, "done")
    deny("op2", "retry", proof)
    deny("op2", "publish", proof, "again")
    deny("op2", "check", candidate)
    unchanged(expected)
    assert lab.rpc("op2", "pull", joined, "restore")["complete"]
    lab.stop()
    for name, version, contents in [
        ("base", base, files),
        ("final", joined, {**files, "x": b"a", "y": b"b"}),
    ]:
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, name)
        for path, body in contents.items():
            assert (lab.root / "op2" / name / path).read_bytes() == body
    return {
        "case": case,
        "needs": 0 if expect_refused else needs,
        "refused_gaps": needs if expect_refused else 0,
        "opaque_controls": denials,
        "fresh_checks": int(not published),
        "verified_publications": 1,
        "restored": 2,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument(
        "--case", action="append", choices=CASES, help="repeatable; default: all"
    )
    parser.add_argument(
        "--expect-refused",
        action="store_true",
        help="assert the pre-fix opaque refusals",
    )
    args = parser.parse_args()
    assert __debug__
    rows = []
    for case in args.case or CASES:
        assert (
            os.getloadavg()[0] < (os.cpu_count() or 1)
            and shutil.disk_usage(".").free > 10 * 2**30
        )
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = exercise(lab, case, args.expect_refused)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
