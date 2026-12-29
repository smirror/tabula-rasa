"""Owner-scoped repair after a real managed answer fails a server-defined rule."""

import argparse
import json
import os
import shutil
import time
from pathlib import Path

from p17_flow import answer
from p19_resume import Probe


def exercise(lab, case):
    lab.policy["rule"]["required"] = ["check", "peer", "stable"]
    lab.configure()
    seed = lab.seed(
        {
            "check": b"base",
            "peer": b"old",
            "stable": b"protected",
            "doc": b"draft",
            "large": b"Z" * 1048576,
        }
    )
    base = seed["head"]
    lab.start()
    h = lab.hub
    heads = {}
    for who, data in [("b", b"left"), ("a", b"right")]:
        source = lab.work(who, base, {"check": data, "doc": data})
        heads[who] = source
        assert lab.rpc(who, "push", base, source, "send")["complete"]
        assert h(who, "submit", source, "job")["adopted"] is None
        if who == "b":
            prior = h("op", "settle", "hub/b/job", "first")["adopted"]
            assert prior["head"] == source
    view = h("a", "inspect", "job")
    assert view["state"] == "conflict"
    ticket = view["conflict"]["id"]
    assert set(view["conflict"]["paths"]) == {"check", "doc"}
    empty = answer("check", b"") if case != "delete" else json.dumps({"check": None})
    for body in [answer("doc", b"combined"), empty, empty]:
        assert h("a", "answer", "job", ticket, body) == {"accepted": True}
    member = case != "solo"
    if member:
        peer = lab.work("c", base, {"peer": b"new"})
        heads["c"] = peer
        assert lab.rpc("c", "push", base, peer, "send")["complete"]
        h("c", "submit", peer, "job", "--after", "hub/a/job")
    batch = h("op", "prepare")
    assert batch["reused"] == ["hub/a/job"]
    assert batch["included"] == ["hub/a/job"] + (["hub/c/job"] if member else [])
    candidate = batch["candidate"]

    def head_of(key):
        return json.loads(
            lab.scalar("hub", f"SELECT data FROM objects WHERE id='{key}'")
        )["head"]

    rejected = head_of(candidate)
    h("op", "check", candidate, fail=True)
    assert lab.gap is None
    assert h("op", "tip") == prior
    lab.restart()
    review = h("a", "inspect", "job")
    assert review["state"] == "failed" and review["candidate"] == candidate
    assert review["scope"] == ["check"], (
        case,
        "wrong correction scope",
        len(review["scope"]),
    )
    if member:
        assert h("c", "inspect", "job")["scope"] == ["peer"]
    denials = 0

    def deny(who, *args):
        nonlocal denials
        h(who, *args, fail=True)
        assert lab.gap is None
        denials += 1

    def command(key, path="check", data=b"resolved"):
        return ("correct", "job", key, answer(path, data))

    deny("a", "answer", "job", ticket, answer("check", b"overwrite"))
    deny("a", *command(candidate, "peer"))
    deny("a", *command(candidate, "stable"))
    deny("a", *command(candidate, "doc"))
    deny("a", *command("e" * 64))
    deny("c", *command(candidate))
    deny("b", *command(candidate))
    deny("op2", *command(candidate))
    deny(
        "a",
        *command(candidate, data=b"")
        if case != "delete"
        else ("correct", "job", candidate, empty),
    )
    assert h("a", "inspect", "job") == review and h("op", "tip") == prior
    failed_again = None
    if case == "twice":
        other = h("a", "correct", "job", candidate, json.dumps({"check": None}))[
            "candidate"
        ]
        assert other != candidate
        h("op", "check", other, fail=True)
        assert lab.gap is None
        failed_again = head_of(other)
        failures = h("a", "inspect", "job")["failures"]
        assert {r["candidate"] for r in failures} == {candidate, other}
        assert all(r["scope"] == ["check"] for r in failures)
        deny("c", *command(other))
        candidate = other
    fixed = h("a", *command(candidate))["candidate"]
    assert fixed != candidate and h("a", *command(candidate))["candidate"] == fixed
    assert h("op", "tip") == prior
    for who in ["a"] + (["c"] if member else []):
        assert h(who, "status", "job")["adopted"] is None
    deny("op", "publish", fixed, "no-proof")
    proof = h("op", "check", fixed)["proof"]
    assert h("op", "tip") == prior
    final = h("op", "publish", proof, "fixed")
    assert final["generation"] == prior["generation"] + 1
    assert h("op", "publish", proof, "fixed") == final
    deny("a", *command(candidate))
    for who, head in heads.items():
        status = h(who, "status", "job")
        assert status["submission"]["source"] == head and status["adopted"] == (
            prior if who == "b" else final
        )
    assert lab.rpc("op2", "pull", final["head"], "audit")["complete"]
    lab.stop()
    expected = [
        ("base", base, b"base", b"draft"),
        ("left", heads["b"], b"left", b"left"),
        ("right", heads["a"], b"right", b"right"),
        ("rejected", rejected, None if case == "delete" else b"", b"combined"),
        ("final", final["head"], b"resolved", b"combined"),
    ]
    if member:
        expected.append(("peer", heads["c"], b"base", b"draft"))
    if failed_again:
        expected.append(("second", failed_again, None, b"combined"))
    for name, head, check, doc in expected:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, name)
        out = lab.root / "op2" / name
        if check is None:
            assert not (out / "check").exists()
        else:
            assert (out / "check").read_bytes() == check
        assert (out / "doc").read_bytes() == doc and (
            out / "stable"
        ).read_bytes() == b"protected"
        assert (out / "peer").read_bytes() == (
            b"new"
            if member and name in ["peer", "rejected", "second", "final"]
            else b"old"
        )
        assert (out / "large").read_bytes() == b"Z" * 1048576
    assert lab.cli("op2", "show", final["head"])["parents"] == [
        failed_again or rejected
    ]
    for who in "abc":
        assert not lab.scalar(
            who, "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>16"
        )
    return {
        "case": case,
        "failed_checks": 1 + int(bool(failed_again)),
        "owner_scope": ["check"],
        "opaque_denials": denials,
        "rechecked": 1,
        "verified_adoption": 1,
        "restored": len(expected),
        "adopted_receipts": 1 + int(member),
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    assert __debug__
    rows = []
    for case in ["solo", "batch", "delete", "twice"]:
        assert (
            os.getloadavg()[0] < (os.cpu_count() or 1)
            and shutil.disk_usage(".").free > 10 * 2**30
        )
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = exercise(lab, case)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
