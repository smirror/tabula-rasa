"""mTLS retry of a verified fan-in after an independent main advance."""

import argparse
import json
import os
import shutil
import time
from pathlib import Path

from p16_service import keys
from p19_managed_gap import restore_proof
from p19_resume import Probe, partial_copy

# (version read, radix prefix); a commit read has no prefix or version field.
CASES = {
    "base-commit": [("base", None)],
    "base-node": [("base", "docs/ma")],
    "tip-commit": [("tip", None)],
    "tip-node": [("tip", "docs/ma")],
    "source-commit": [("source", None)],
    "source-node": [("source", "docs/tw")],
    "join-commit": [("join", None)],
    "join-node": [("join", "docs/")],
    "multiple": [("base", None), ("tip", "docs/ma"), ("source", "docs/tw")],
    "complete": [],
    "verified": [("verified", None)],
    "candidate": [("candidate", None)],
    "evidence-pair": [("verified", None), ("candidate", None)],
}


def exercise(lab, case, expect_refused):
    for who in ("hub", "a", "b"):
        (lab.root / who / "docs").mkdir()
    lab.policy["members"]["c"]["grants"] = ["verify"]
    lab.configure()
    initial = lab.cli("hub", "tip", "main")["head"]
    files = {"check": b"ok", "docs/main": b"zero", "docs/one": b"1", "docs/two": b"2"}
    seed = lab.seed(files)
    base = seed["head"]
    lab.start()
    h = lab.hub

    # Explicit backup in a separate store under A's author grants. Never
    # preload A's working replica or mix submit and operator permissions.
    def backup_rpc(op, *args):
        return lab.cli(
            "backup",
            "remote",
            "--addr",
            f"{lab.endpoint[0]}:{lab.endpoint[1]}",
            "--name",
            "localhost",
            *keys("a"),
            "--peer",
            "../hub.pem",
            op,
            *args,
            remote=op,
        )

    if any(side == "base" for side, _ in CASES[case]):
        (lab.root / "backup").mkdir()
        lab.cli("backup", "init")
        assert backup_rpc("pull", base, "seed")["complete"]

    def submit(who, name, path, data):
        head = lab.work(who, base, {path: data}, task=name, request=name)
        assert lab.rpc(who, "push", base, head, name)["complete"]
        receipt = h(who, "submit", head, name)
        assert receipt["adopted"] is None
        return head, receipt

    def raw(key):
        return json.loads(
            lab.scalar("hub", f"SELECT data FROM objects WHERE id='{key}'")
        )

    one, a = submit("a", "job", "docs/one", b"one")
    two, b = submit("b", "job", "docs/two", b"two")
    earlier = h("op", "select", "hub/a/job")["candidate"]
    inactive = h("op", "check", earlier)["proof"]
    lab.configure()  # identical grants, new revision; the earlier proof is not current
    old = h("op", "prepare")
    assert old["included"] == ["hub/a/job", "hub/b/job"]
    candidate = old["candidate"]
    joined = raw(candidate)["head"]
    assert raw(joined)["parents"] == [one, two]
    superseded = h("op", "check", candidate)["proof"]
    proof = h("op", "check", candidate)["proof"]
    assert proof != superseded
    if case == "evidence-pair":
        unchecked = h("op", "select", "hub/b/job")["candidate"]
        assert unchecked != candidate
    tip, advance = submit("a", "advance", "docs/main", b"new")
    prior = h("op", "settle", "hub/a/advance", "first")["adopted"]
    assert prior == {"head": tip, "generation": seed["generation"] + 1}
    h("op", "publish", proof, "late", fail=True)
    assert lab.gap is None
    if case.startswith("join-"):
        # A two-parent internal join isn't a single-parent push series.
        assert lab.rpc("op2", "pull", joined, "backup")["complete"]
    lab.stop()

    heads = {"base": base, "tip": tip, "source": two, "join": joined}
    holes = []
    for side, prefix in CASES[case]:
        if side in ("verified", "candidate"):
            holes.append(
                (
                    side,
                    {
                        "operation": "retry",
                        "boundary": proof,
                        "kind": side,
                        "object": proof if side == "verified" else candidate,
                        "version": None,
                        "prefix": None,
                    },
                )
            )
            continue
        version = heads[side]
        obj = version
        if prefix is not None:
            obj = raw(version)["snapshot"]
            for edge in prefix.encode():
                obj = raw(obj)["children"][str(edge)]
        holes.append(
            (
                side,
                {
                    "operation": "retry",
                    "boundary": version,
                    "kind": "commit" if prefix is None else "node",
                    "object": obj,
                    "version": None if prefix is None else version,
                    "prefix": prefix,
                },
            )
        )
    if holes:
        missing = {need["object"] for _, need in holes}
        if case == "evidence-pair":
            missing.add(unchecked)
        partial_copy(lab, missing)
    lab.start()
    if case == "evidence-pair":
        h("op", "check", unchecked, fail=True)
        assert lab.gap is None, "stale unchecked candidate disclosed"

    def unchanged():
        assert h("op", "tip") == prior
        assert h("a", "status", "job") == a and h("b", "status", "job") == b
        assert h("a", "status", "advance") == {**advance, "adopted": prior}

    controls = [
        ("a", proof),  # read, no verify
        ("c", proof),  # verify, no read
        ("op", inactive),
        ("op", superseded),
        ("op", candidate),  # real object, wrong kind
        ("op", "e" * 64),
    ]
    series = {"base": ("backup", initial), "tip": ("a", base), "source": ("b", base)}
    for side, expected in holes:
        for who, key in controls:
            h(who, "retry", key, fail=True)
            assert lab.gap is None, (case, side, who)
        for operator in ("op", "op2"):
            h(operator, "retry", proof, fail=True)
            assert lab.gap == (None if expect_refused else expected), (
                case,
                side,
                "retry",
                operator,
            )
        unchanged()
        if side in ("verified", "candidate"):
            h("op", "publish", proof, "stale", fail=True)
            assert lab.gap is None
            lab.stop()
            restore_proof(lab, expected["object"], side)
            lab.start()
        elif side == "join":
            lab.stop()
            repair = lab.cli("hub", "sync", "../op2/repo", joined, "restore-join")
            assert repair["complete"] and repair["transferred"] == 1
            lab.start()
        else:
            who, start = series[side]
            args = ("push", start, heads[side], "repair-" + side)
            repair = backup_rpc(*args) if who == "backup" else lab.rpc(who, *args)
            assert repair["complete"] and repair["blob_bytes"] == 0
            lab.restart()

    unchanged()
    retry = h("op", "retry", proof)
    assert retry["included"] == old["included"] and retry["candidate"] != candidate
    assert h("op2", "retry", proof) == retry  # complete retries remain shareable
    head = raw(retry["candidate"])["head"]
    assert raw(head)["parents"] == [tip, joined]
    h("op", "publish", proof, "late", fail=True)
    assert lab.gap is None
    fresh = h("op", "check", retry["candidate"])["proof"]
    assert fresh != proof
    unchanged()
    final = h("op", "publish", fresh, "last")
    assert final == {"head": head, "generation": prior["generation"] + 1}
    assert h("op", "publish", fresh, "last") == final
    for who, receipt in [("a", a), ("b", b)]:
        assert h(who, "status", "job") == {**receipt, "adopted": final}
    assert lab.rpc("op", "pull", head, "audit")["complete"]
    lab.stop()
    pending = {**files, "docs/one": b"one", "docs/two": b"two"}
    for name, version, want in [
        ("base", base, files),
        ("prior", tip, {**files, "docs/main": b"new"}),
        ("joined", joined, pending),
        ("final", head, {**pending, "docs/main": b"new"}),
    ]:
        lab.cli("op", "audit", version)
        lab.cli("op", "restore-all", version, name)
        for path, body in want.items():
            assert (lab.root / "op" / name / path).read_bytes() == body
    return {
        "case": case,
        "retry_needs": 0 if expect_refused else 2 * len(holes),
        "retry_refused": 2 * len(holes) if expect_refused else 0,
        "opaque_controls": len(controls) * len(holes),
        "verified_publications": 2,
        "restored": 4,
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
        help="assert the pre-fix opaque refusal for authorized gaps",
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
