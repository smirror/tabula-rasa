"""mTLS regression for overlapping ancestry and move proof gaps on either branch."""

import argparse
import json
import os
import shutil
import time
from pathlib import Path

from p17_cases import change, file
from p19_resume import Probe, partial_copy


def exercise(lab, side, holes, competing):
    seed = lab.seed(
        {"old": b"seed", "other": b"original", "check": b"ok", "large": b"Z" * 1048576}
    )
    base = seed["head"]
    # Operator rights without read must not expose comparison dependencies.
    lab.policy["members"]["op2"]["grants"].remove("read")
    lab.configure()
    lab.start()
    h = lab.hub
    amended = "intent" in holes
    extra = "patch" in holes
    lab.rpc("a", "fetch", base, "old", "new", *(["extra"] if extra else []))
    lab.cli("a", "branch", "job", base)
    grand = lab.save("a", "job", "grand", {"old": b"grand"})
    changes = {"old": b"parent"}
    if extra:
        changes["extra"] = b"follow"
    parent = lab.save("a", "job", "parent", changes)
    if amended:
        parent = lab.cli(
            "a", "rewrite", "job", parent, "2", "revise", "amend", "changed"
        )["head"]
    moved = lab.cli(
        "a",
        "record-fast",
        "job",
        parent,
        "3" if amended else "2",
        ".",
        "move",
        "move",
        "--rename",
        "old:new",
    )["head"]
    peer = (
        change(lab, "b", base, "delete", "--delete", "old")
        if competing
        else lab.work("b", base, {"other": b"independent"})
    )
    heads = {"a": moved, "b": peer}
    first, owner = ("a", "b") if side == "left" else ("b", "a")
    for who in [first, owner]:
        assert lab.rpc(who, "push", base, heads[who], "deliver")["complete"]
        assert h(who, "submit", heads[who], "job")["adopted"] is None
        if who == first:
            prior = h("op", "settle", f"hub/{first}/job", "first")["adopted"]
            assert prior["head"] == heads[first]
    lab.stop()

    def raw(key):
        return json.loads(
            lab.scalar("hub", f"SELECT data FROM objects WHERE id='{key}'")
        )

    node = raw(moved)["snapshot"]
    for b in b"ne":
        node = raw(node)["children"][str(b)]
    inputs = {"ancestor": (grand, base, grand), "index": (node, parent, moved)}
    if amended:
        inputs["intent"] = (
            lab.scalar("hub", "SELECT id FROM objects WHERE kind='rewrite'"),
            grand,
            parent,
        )
    if extra:
        assert competing and side == "right"
        leaf = raw(parent)["snapshot"]
        for b in b"extra":
            leaf = raw(leaf)["children"][str(b)]
        inputs["patch"] = (raw(leaf)["file"]["data"], grand, parent)
    if holes:
        partial_copy(lab, {inputs[gap][0] for gap in holes})
    lab.start()
    key = f"hub/{owner}/job"
    checks = []
    for kind in holes:
        obj, start, end = inputs[kind]
        category, prefix = {
            "ancestor": ("commit", None),
            "index": ("node", "ne"),
            "intent": ("rewrite-intent", None),
            "patch": ("blob", "extra"),
        }[kind]
        expected = {
            "operation": "compare",
            "object": raw(parent)["origin"]["Rewrite"] if kind == "intent" else obj,
            "kind": category,
            "boundary": moved,
            "version": moved if prefix else None,
            "prefix": prefix,
        }
        # A different owner, or a non-operator with the fully qualified
        # name, cannot use the missing state to learn anything.
        for args in [("inspect", "job"), ("select", key)]:
            h("c", *args, fail=True)
            assert lab.gap is None
        h("op2", "select", key, fail=True)
        assert lab.gap is None
        for who, args in [
            (owner, ["inspect", "job"]),
            ("op", ["select", key]),
            ("op", ["prepare"]),
        ]:
            h(who, *args, fail=True)
            assert lab.gap == expected, (
                side,
                kind,
                args[0],
                "refused" if not lab.gap else lab.gap["kind"],
            )
        assert h("op", "tip") == prior and h(owner, "status", "job")["adopted"] is None
        delivered = lab.rpc("a", "push", start, end, "repair-" + kind)
        assert delivered["complete"] and delivered["blob_bytes"] == (
            6 if kind == "patch" else 0
        )
        checks.append(
            {
                "kind": kind,
                "scope_checked": True,
                "owner_inspect": 1,
                "operator_checks": 2,
                "opaque_denials": 3,
                "operator_without_read": 1,
                "body_bytes": delivered["blob_bytes"],
            }
        )
        lab.restart()
    # Resume exactly the same operation, not a fresh submission. Check that
    # the incomplete attempts created neither an adoption nor a choice.
    result = h(owner, "inspect", "job")
    assert result["status"]["submission"]["source"] == heads[owner]
    assert result["main"] == prior
    if competing:
        assert result["state"] == "conflict"
        ticket = result["conflict"]
        assert set(ticket["paths"]) == {"old", "new"}
        assert ticket[side + "_moves"] == [["old", "new"]]
        assert all(not v["answered"] for v in result["evidence"]["paths"].values())
        response = json.dumps({"old": None, "new": file(b"parent")})
        assert h(owner, "answer", "job", ticket["id"], response)["accepted"]
    else:
        assert result["state"] == "ready" and result["conflict"] is None
    selected = h("op", "select", key)
    assert selected["included"] == [key] and selected["reused"] == (
        [key] if competing else []
    )
    batch = h("op", "prepare")
    assert batch["included"] == [key]
    proof = h("op", "check", batch["candidate"])["proof"]
    assert h("op", "tip") == prior
    final = h("op", "publish", proof, "final")
    assert (
        final["generation"] == prior["generation"] + 1
        and h("op", "publish", proof, "final") == final
    )
    assert h(owner, "status", "job")["adopted"] == final
    assert h(first, "status", "job")["adopted"] == prior
    lab.policy["members"]["op2"]["grants"].append("read")
    lab.configure()
    assert lab.rpc("op2", "pull", final["head"], "restore")["complete"]
    lab.stop()
    for name, head in [
        ("grand", grand),
        ("parent", parent),
        ("move", moved),
        ("peer", peer),
        ("final", final["head"]),
    ]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, name)
    out = lab.root / "op2"
    assert (out / "grand/old").read_bytes() == b"grand" and (
        out / "parent/old"
    ).read_bytes() == b"parent"
    for name in ("move", "final"):
        assert (out / name / "new").read_bytes() == b"parent" and not (
            out / name / "old"
        ).exists()
    assert (out / "peer/old").exists() != competing
    assert (out / "final/other").read_bytes() == (
        b"original" if competing else b"independent"
    )
    assert (out / "final/large").read_bytes() == b"Z" * 1048576
    if extra:
        assert (out / "final/extra").read_bytes() == b"follow"
    for who in ["a", "b", "c"]:
        assert (
            lab.scalar(
                who,
                "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>16",
            )
            == 0
        )
    assert lab.cli("op2", "show", final["head"])["parents"] == [
        prior["head"],
        heads[owner],
    ]
    assert lab.cli("op2", "show", moved)["renames"] == [["old", "new"]]
    return {
        "side": side,
        "competing": competing,
        "steps": checks,
        "restarts": len(holes),
        "answers": int(competing),
        "verified_adoption": 1,
        "restored": 5,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    assert __debug__
    rows = []
    for side in ["left", "right"]:
        for holes, competing in [
            ((), False),
            (("ancestor",), True),
            (("index",), True),
            (("ancestor", "index"), False),
            (("ancestor", "index"), True),
            (("ancestor", "intent", "index"), True),
            *([(("ancestor", "patch"), True)] if side == "right" else []),
        ]:
            assert (
                os.getloadavg()[0] < (os.cpu_count() or 1)
                and shutil.disk_usage(".").free > 10 * 2**30
            )
            start = time.monotonic()
            with Probe.open(args.binary) as lab:
                row = exercise(lab, side, holes, competing)
            row["seconds"] = time.monotonic() - start
            assert row["seconds"] < 60
            rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
