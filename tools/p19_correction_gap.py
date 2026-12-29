"""mTLS correction: missing rejection or unverified replacement; replay the same receipt."""

import argparse
import json
import time
from pathlib import Path

from p17_flow import answer
from p19_remeasure import guard
from p19_resume import Probe, partial_copy

CASES = ("failed", "unchecked", "both", "repeat", "advanced", "revoked", "superseded")


def exercise(lab, case, before):
    lab.policy["members"]["c"]["grants"] = ["verify", "adopt"]  # no read
    lab.configure()
    seed = lab.seed({"check": b"valid", "other": b"old", "large": b"z" * 1048576})
    base = seed["head"]
    lab.start()
    h = lab.hub
    source = lab.work("a", base, {"check": b""})
    assert lab.rpc("a", "push", base, source, "work")["complete"]
    receipt = h("a", "submit", source, "job")
    peer = lab.work("b", base, {"other": b"peer"})
    assert lab.rpc("b", "push", base, peer, "work")["complete"]
    rival = h("b", "submit", peer, "job")
    other = h("op", "select", "hub/b/job")["candidate"]
    failed = h("op", "select", "hub/a/job")["candidate"]
    h("op", "check", failed, fail=True)
    assert lab.gap is None
    assert h("a", "inspect", "job")["scope"] == ["check"]
    original = failed
    if case == "repeat":
        # A changed mode and still empty content is a second real rule failure.
        failed = h("a", "correct", "job", original, answer("check", b"", True))[
            "candidate"
        ]
        h("op", "check", failed, fail=True)
        assert lab.gap is None
        failures = h("a", "inspect", "job")["failures"]
        assert {x["candidate"]: x["scope"] for x in failures} == {
            original: ["check"],
            failed: ["check"],
        }
    fix = answer("check", b"fixed")
    after = case not in ("failed", "repeat")
    if after:
        next_id = h("a", "correct", "job", failed, fix)["candidate"]
        assert next_id != failed
    missing = set()
    if case != "unchecked":
        missing.add(failed)
    if after:
        missing.add(next_id)
    tip = seed
    if case == "advanced":
        tip = h("op", "settle", "hub/b/job", "advance")["adopted"]
    if case == "revoked":
        lab.policy["members"]["a"]["grants"].remove("answer")
        lab.configure()
    lab.stop()
    if case == "superseded":
        # A later local rule attempt on the very same ID supersedes the
        # owner-facing failure but cannot create a new managed failure row.
        sql = f"SELECT attempt FROM check_attempts WHERE candidate='{failed}'"
        attempt = lab.scalar("hub", sql)
        lab.cli("hub", "verify-rule", failed, "../rule.json", fail=True)
        assert lab.scalar("hub", sql) == attempt + 1
    partial_copy(lab, missing)
    lab.start()
    needs = denied = refused = 0
    unknown = "f" * 64

    def opaque(who, *args):
        nonlocal denied
        h(who, *args, fail=True)
        assert lab.gap is None, (case, who, args[0])
        denied += 1

    def need(who, op, key, *args):
        nonlocal needs, refused
        h(who, op, *args, fail=True)
        wanted = {
            "operation": op,
            "boundary": key,
            "object": key,
            "kind": "candidate",
            "version": None,
            "prefix": None,
        }
        # Previously the original failed candidate could still be diagnosed by
        # an operator on check, but not by its owner on inspect or correct.
        old_gap = before and not (op == "check" and key == original)
        assert lab.gap == (None if old_gap else wanted), (
            case,
            op,
            who,
            "missing" if lab.gap is None else "scope",
        )
        if old_gap:
            refused += 1
        else:
            needs += 1

    def unchanged():
        assert h("op", "tip") == tip and h("a", "status", "job") == receipt
        assert h("b", "status", "job") == (
            {**rival, "adopted": tip} if case == "advanced" else rival
        )

    for who, key, choice in [
        ("a", unknown, fix),
        ("a", other, fix),
        ("b", failed, fix),
        ("op", failed, fix),
        ("a", failed, "{}"),
        ("a", failed, answer("other", b"invalid")),
        (
            "a",
            failed,
            json.dumps(json.loads(fix) | json.loads(answer("other", b"bad"))),
        ),
    ]:
        opaque(who, "correct", "job", key, choice)
    for key in sorted(missing):
        for who in ["a", "b", "c"]:
            opaque(who, "check", key)
        opaque("op", "publish", key, "wrong")
        opaque("op", "retry", key)
    opaque("op", "check", unknown)
    opaque("a", "inspect", "absent")
    unchanged()
    peer_view = h("b", "inspect", "job")
    assert "failures" not in peer_view and failed not in json.dumps(peer_view)
    if case == "superseded":
        opaque("a", "correct", "job", failed, fix)
        assert "failures" not in h("a", "inspect", "job")
        unchanged()
        return {
            "case": case,
            "opaque": denied,
            "stale_ignored": True,
            "needs": 0,
            "adopted": False,
            "restored": 0,
        }
    if case in ("advanced", "revoked"):
        for key in missing:
            opaque("op", "check", key)
        opaque("a", "correct", "job", failed, fix)
        assert "failures" not in h("a", "inspect", "job")
        unchanged()
        return {
            "case": case,
            "opaque": denied,
            "stale_ignored": True,
            "needs": 0,
            "adopted": False,
            "restored": 0,
        }
    if failed in missing:
        need("a", "inspect", failed, "job")
        need("a", "correct", failed, "job", failed, fix)
        lab.restart()
        need("a", "correct", failed, "job", failed, fix)
        for operator in ["op", "op2"]:
            need(operator, "check", failed, failed)
        unchanged()
        # Rebuild only from the same pending submission, or replay the exact
        # preceding correction. Do not re-check and supersede its failure.
        rebuilt = (
            h("op2", "select", "hub/a/job")
            if failed == original
            else h("a", "correct", "job", original, answer("check", b"", True))
        )
        assert rebuilt["candidate"] == failed
    if after:
        opaque("a", "correct", "job", next_id, fix)
        for operator in ["op", "op2"]:
            need(operator, "check", next_id, next_id)
        lab.restart()
        need("op", "check", next_id, next_id)
    unchanged()
    assert failed in {r["candidate"] for r in h("a", "inspect", "job")["failures"]}
    new = h("a", "correct", "job", failed, fix)["candidate"]
    if after:
        assert new == next_id
    assert h("a", "correct", "job", failed, fix)["candidate"] == new
    unchanged()
    proof = h("op2", "check", new)["proof"]
    unchanged()
    adopted = h("op", "publish", proof, "finish")
    assert h("op", "publish", proof, "finish") == adopted
    assert adopted["generation"] == seed["generation"] + 1
    assert h("a", "status", "job") == {**receipt, "adopted": adopted}
    assert h("b", "status", "job") == rival
    opaque("a", "correct", "job", failed, fix)
    assert lab.rpc("op2", "pull", adopted["head"], "restore")["complete"]
    lab.stop()
    versions = [(base, b"valid"), (source, b""), (adopted["head"], b"fixed")]
    if case == "repeat":
        versions.insert(
            -1, (lab.cli("op2", "show", adopted["head"])["parents"][0], b"")
        )
    for i, (version, expected) in enumerate(versions):
        folder = f"v{i}"
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, folder)
        out = lab.root / "op2" / folder
        assert (out / "check").read_bytes() == expected and (
            out / "other"
        ).read_bytes() == b"old"
        assert (out / "large").read_bytes() == b"z" * 1048576
        if i:
            assert lab.cli("op2", "show", version)["parents"] == [versions[i - 1][0]]
    for who in "ab":
        assert not lab.scalar(
            who, "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>16"
        )
    return {
        "case": case,
        "needs": needs,
        "refused": refused,
        "opaque": denied,
        "adopted": True,
        "restored": len(versions),
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--case", choices=CASES, action="append")
    p.add_argument("--before", action="store_true")
    args = p.parse_args()
    assert __debug__
    rows = []
    for case in args.case or CASES:
        guard()
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = exercise(lab, case, args.before)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
