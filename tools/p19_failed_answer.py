"""Owner-scoped repair after a real managed answer fails a server-defined rule."""

import argparse
import json
import os
import shutil
import time
from pathlib import Path

from p17_flow import answer
from p19_resume import Probe, partial_copy


def exercise(lab, case):
    stage_gap = case == "stage"
    delete = case == "delete" or stage_gap
    lab.policy["rule"]["required"] = (
        ["check"] if stage_gap else ["check", "peer", "stable"]
    )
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
    empty = json.dumps({"check": None}) if delete else answer("check", b"")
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
    if stage_gap:

        def raw(id):
            return json.loads(
                lab.scalar("hub", f"SELECT data FROM objects WHERE id='{id}'")
            )

        stage = raw(rejected)["parents"][0]
        assert raw(stage)["parents"] == [heads["b"], heads["a"]]
        root = raw(stage)["snapshot"]
        assert root != raw(rejected)["snapshot"]
        lab.stop()
        partial_copy(lab, {root})
        lab.start()
        h("op", "check", candidate, fail=True)
        assert lab.gap == {
            "operation": "check",
            "boundary": rejected,
            "object": root,
            "kind": "node",
            "version": stage,
            "prefix": "",
        }, ("stage", lab.gap and lab.gap["prefix"])
        assert h("op", "tip") == prior and h("a", "status", "job")["adopted"] is None
        # Rebuild only the intermediate join using the unchanged decision.
        assert h("op", "select", "hub/a/job")["reused"] == ["hub/a/job"]
        assert lab.scalar("hub", f"SELECT count(*) FROM objects WHERE id='{root}'") == 1
        lab.restart()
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
        assert h("c", "inspect", "job")["scope"] == ([] if stage_gap else ["peer"])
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
        if not delete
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
        ("rejected", rejected, None if delete else b"", b"combined"),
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
        "stage_notices": int(stage_gap),
        "owner_scope": ["check"],
        "opaque_denials": denials,
        "rechecked": 1,
        "verified_adoption": 1,
        "restored": len(expected),
        "adopted_receipts": 1 + int(member),
    }


def competing(lab):
    # Two different explicit answers touch the same rule input. Refuse
    # correction of the combined candidate; isolate the failure instead.
    base = lab.seed({"check": b"base"})["head"]
    lab.start()
    h = lab.hub
    heads = {}
    for who in ["b", "a", "c"]:
        head = lab.work(who, base, {"check": who.encode()})
        heads[who] = head
        assert lab.rpc(who, "push", base, head, "deliver")["complete"]
        h(who, "submit", head, "job")
        if who == "b":
            first = h("op", "settle", "hub/b/job", "first")["adopted"]
            continue
        ticket = h(who, "inspect", "job")["conflict"]["id"]
        assert h(
            who, "answer", "job", ticket, answer("check", b"b" if who == "a" else b"")
        )["accepted"]
    batch = h("op", "prepare")
    assert batch["included"] == batch["reused"] == ["hub/a/job", "hub/c/job"]
    joint = batch["candidate"]
    h("op", "check", joint, fail=True)
    assert lab.gap is None
    for who in "ac":
        assert h(who, "inspect", "job")["scope"] == []
        h(who, "correct", "job", joint, answer("check", b"invalid"), fail=True)
        assert lab.gap is None
    solo = h("op", "select", "hub/c/job")["candidate"]
    assert solo != joint
    h("op", "check", solo, fail=True)
    assert lab.gap is None
    failures = h("c", "inspect", "job")["failures"]
    assert {f["candidate"]: f["scope"] for f in failures} == {
        joint: [],
        solo: ["check"],
    }
    h("c", "correct", "job", joint, answer("check", b"bad"), fail=True)
    assert lab.gap is None
    fixed = h("c", "correct", "job", solo, answer("check", b"fixed"))["candidate"]
    proof = h("op", "check", fixed)["proof"]
    assert h("op", "tip") == first
    adopted = h("op", "publish", proof, "solo")
    assert h("c", "status", "job")["adopted"] == adopted
    current = h("a", "inspect", "job")
    assert current["state"] == "conflict"
    assert h(
        "a", "answer", "job", current["conflict"]["id"], answer("check", b"fixed+a")
    )["accepted"]
    final = h("op", "settle", "hub/a/job", "last")["adopted"]
    assert (
        final["generation"] == first["generation"] + 2
        and h("a", "status", "job")["adopted"] == final
    )
    assert lab.rpc("op2", "pull", final["head"], "restore")["complete"]
    lab.stop()
    for name, head, body in [
        ("a", heads["a"], b"a"),
        ("b", heads["b"], b"b"),
        ("c", heads["c"], b"c"),
        ("fixed", adopted["head"], b"fixed"),
        ("final", final["head"], b"fixed+a"),
    ]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, name)
        assert (lab.root / "op2" / name / "check").read_bytes() == body
    return {
        "case": "competing",
        "failed_checks": 2,
        "stage_notices": 0,
        "owner_scope": [],
        "isolated_scope": ["check"],
        "opaque_denials": 3,
        "rechecked": 1,
        "verified_adoption": 2,
        "restored": 5,
        "adopted_receipts": 2,
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    assert __debug__
    rows = []
    for case in ["solo", "batch", "delete", "twice", "stage", "competing"]:
        assert (
            os.getloadavg()[0] < (os.cpu_count() or 1)
            and shutil.disk_usage(".").free > 10 * 2**30
        )
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = competing(lab) if case == "competing" else exercise(lab, case)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
