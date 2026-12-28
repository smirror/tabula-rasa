"""Read-side recovery: compare exact complete frames, never log values or object IDs."""

import argparse
import json
import os
import shutil
import sqlite3
import time
from contextlib import closing
from pathlib import Path

from p17_flow import connect
from p19_frames import Selection, encode, store, tag
from p19_resume import Probe, partial_copy


class Reader(Probe):
    def observe_frames(self, who, args, remote, result, metrics, stderr):
        super().observe_frames(who, args, remote, result, metrics, stderr)
        self.frames = [
            (int(n), h.decode())
            for _, _, n, h in (
                line.split()
                for line in stderr.splitlines()
                if line.startswith(b"trial-frame recv ")
            )
        ]

    def match(self, expected):
        if self.traced:
            assert self.frames == expected, (len(self.frames), len(expected))
        else:
            assert not self.frames

    def reader(self, who):
        return closing(
            sqlite3.connect(f"file:{self.root}/{who}/repo?mode=ro", uri=True)
        )

    def inventory(self):
        with self.reader("c") as db:
            return {
                key: (kind, len(raw))
                for key, kind, raw in db.execute("SELECT id,kind,data FROM objects")
            }


def fixture(lab, kind):
    lab.policy["members"]["b"]["grants"] = ["submit"]
    lab.policy["members"]["c"]["grants"] = ["read"]
    lab.configure()
    for i in range(3):
        lab.save("hub", "work", f"pre{i}", {"check": f"old{i}".encode()})
    seed = lab.seed({"check": b"ok", "doc": b"base", "large": b"Q" * 1048576})
    base = seed["head"]
    lab.start()
    one = lab.work("a", base, {"doc": b"first"})
    if kind == "intent":
        one = lab.cli("a", "rewrite", "job", one, "1", "revise", "amend", "edited")[
            "head"
        ]
    two = lab.save("a", "job", "next", {"doc": b"second"})
    if kind == "head-intent":
        two = lab.cli(
            "a", "rewrite", "job", two, "2", "amend-tip", "amend", "final edit"
        )["head"]
    for index, (left, right) in enumerate([(base, one), (one, two)]):
        assert lab.rpc("a", "push", left, right, f"part{index}")["complete"]
    lab.hub("a", "submit", two, "job")
    tip = lab.hub("op", "settle", "hub/a/job", "first")["adopted"]
    assert tip["head"] == two
    lab.stop()
    ancestor = kind in ("ancestor", "old-node", "intent")
    owner = one if ancestor else two
    with lab.reader("hub") as db:
        c = json.loads(store(db, owner, "commit"))
        version = prefix = None
        if kind in ("head", "ancestor"):
            missing = target = owner
            category = "commit"
        elif kind in ("intent", "head-intent"):
            category = "rewrite-intent"
            target = c["origin"]["Rewrite"]
            (missing,) = db.execute(
                "SELECT id FROM objects WHERE kind='rewrite'"
            ).fetchone()
            version, prefix = owner, "doc"
        else:
            node = c["snapshot"]
            for edge in b"do":
                node = json.loads(store(db, node, "node"))["children"][str(edge)]
            if kind in ("old-node", "node"):
                category = "node"
                missing = target = node
                version, prefix = owner, "do"
            else:
                assert kind == "blob"
                category = "blob"
                missing = target = Selection(db).file(owner, "doc")["data"]
                version, prefix = owner, "doc"
    partial_copy(lab, {missing})
    lab.start()
    expected = {
        "boundary": two,
        "object": target,
        "kind": category,
        "version": version,
        "prefix": prefix,
    }
    return tip, expected, (base, one) if ancestor else (one, two)


def exercise(lab, action, kind):
    tip, expected, repair = fixture(lab, kind)
    head = tip["head"]
    paths = ["check", "doc"]
    args = (action, head, *(["doc"] if action == "identity" else paths))
    expected["operation"] = action
    before = lab.inventory()
    # Submit-only B cannot use read gaps as an existence oracle.
    for op in ("fetch", "identity", "pull"):
        lab.rpc("b", op, head, "doc", fail=True)
        assert lab.gap is None
        lab.match([])
    # A well-formed unknown version has an actionable missing ID; malformed
    # addresses must not escape the diagnostic filter or look like absence.
    for unknown in ["not-a-version", "e" * 64]:
        lab.rpc("c", action, unknown, "doc", fail=True)
        if len(unknown) == 64:
            assert lab.gap == {
                "operation": action,
                "boundary": unknown,
                "kind": "commit",
                "object": unknown,
                "version": None,
                "prefix": None,
            }
            lab.match([tag(encode(lab.gap, ordered=True))])
        else:
            assert lab.gap is None
            lab.match([])
    # Malformed requests never qualify for recovery hints, even if their
    # head or an earlier selection would independently have been missing.
    invalid = [(action, "e" * 64, "../invalid")]
    if action == "fetch":
        invalid.append((action, head, "doc", "../invalid"))
    for bad in invalid:
        lab.rpc("c", *bad, fail=True)
        assert lab.gap is None
        lab.match([])
        assert lab.inventory() == before
    lab.rpc("c", *args, fail=True)
    assert lab.gap == expected, (action, kind, "wrong gap")
    lab.match([tag(encode(lab.gap, ordered=True))])
    failed = lab.inventory()
    assert failed == before
    if action == "fetch":
        # Pin uses two exchanges; even when the first path is available the
        # failed second path cannot leave a partial selection or working ref.
        connect(lab, "c")
        lab.cli("c", "pin", "origin", "fixed", *paths, remote="pin", fail=True)
        assert lab.gap == expected
        lab.match([tag(encode({"Success": tip})), tag(encode(lab.gap, ordered=True))])
        assert lab.inventory() == before
        lab.cli("c", "tip", "fixed", fail=True)
    # Full audit has a different header. It must not begin transferring data
    # when its manifest is incomplete, nor repair the working client's DB.
    lab.rpc("op2", "pull", head, "audit", fail=True)
    assert (
        lab.gap
        and lab.gap["operation"] == "pull"
        and lab.gap["object"] == expected["object"]
    )
    lab.match([tag(encode(lab.gap, ordered=True))])
    assert lab.hub("op", "tip") == tip
    supplement = lab.rpc("a", "push", *repair, "repair")
    assert supplement["complete"] and supplement["blob_bytes"] == (
        6 if kind == "blob" else 0
    )
    assert lab.hub("op", "tip") == tip
    # Same read, no fallback to a pull. Check even previously cached frames.
    report = lab.rpc("c", *args)
    with lab.reader("hub") as db:
        selection = Selection(db)
        wanted = (
            selection.identity(head, "doc")
            if action == "identity"
            else selection.fetch(head, paths)
        )
        lab.match(wanted)
        assert all(
            len(selection.objects[k])
            < db.execute("SELECT count(*) FROM objects WHERE kind=?", [k]).fetchone()[0]
            for k in ("node", "commit")
        )
        if action == "identity":
            assert report == lab.cli("c", "file-id", head, "doc")
            assert not selection.objects["blob"]
        else:
            assert report == {"head": head, "objects": len(wanted) - 1}
        after = lab.inventory()
        expected_ids = set(before).union(*selection.objects.values())
        assert set(after) == expected_ids
        if action == "identity":
            lab.rpc("c", "fetch", head, "doc")
            lab.match(Selection(db).fetch(head, ["doc"]))
        else:
            pin = lab.cli("c", "pin", "origin", "fixed", *paths, remote="pin")
            assert pin["head"] == head
            lab.match([tag(encode({"Success": tip})), *wanted])
    assert (
        lab.scalar(
            "c", "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>6"
        )
        == 0
    )
    # The read never requires a write grant. Explicitly grant it only for
    # the follow-up, keeping the original receipt and history unchanged.
    lab.hub("c", "submit", head, "offer", fail=True)
    assert lab.gap is None
    lab.policy["members"]["c"]["grants"].append("submit")
    lab.configure()
    lab.cli("c", "branch", "next", head)
    final = lab.save("c", "next", "third", {"doc": b"third"})
    assert lab.rpc("c", "push", head, final, "deliver")["complete"]
    assert lab.hub("c", "submit", final, "offer")["adopted"] is None
    candidate = lab.hub("op", "select", "hub/c/offer")["candidate"]
    proof = lab.hub("op", "check", candidate)["proof"]
    assert lab.hub("op", "tip") == tip
    adopted = lab.hub("op", "publish", proof, "last")
    assert adopted == {"head": final, "generation": tip["generation"] + 1}
    assert lab.hub("c", "status", "offer")["adopted"] == adopted
    assert lab.rpc("op2", "pull", head, "audit")["complete"]
    assert lab.rpc("op2", "pull", final, "last")["complete"]
    lab.stop()
    for version, folder, body in [
        (head, "before", b"second"),
        (final, "after", b"third"),
    ]:
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, folder)
        assert (lab.root / "op2" / folder / "doc").read_bytes() == body
        assert (lab.root / "op2" / folder / "large").read_bytes() == b"Q" * 1048576
    return {
        "operation": action,
        "fixture": kind,
        "missing": expected["kind"],
        "prefix": expected["prefix"],
        "address_checked": True,
        "opaque_denials": 3,
        "unknown_checked": True,
        "invalid_rejected": True,
        "bad_path_denials": len(invalid),
        "partial_imports": len(failed.keys() - before.keys()),
        "read_only_retry": True,
        "repair_body_bytes": supplement["blob_bytes"],
        "received": {
            k: [len(v), sum(map(len, v.values()))] for k, v in selection.objects.items()
        },
        "frame_count_checked": len(wanted) if lab.traced else None,
        "follow_up_adopted": 1,
        "restored": 2,
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--traced", action="store_true")
    args = p.parse_args()
    assert __debug__
    cases = []
    for action, kinds in [
        ("fetch", ["head", "node", "blob"]),
        ("identity", ["head", "ancestor", "node", "old-node", "intent", "head-intent"]),
    ]:
        for kind in kinds:
            assert shutil.disk_usage(".").free > 10 * 2**30 and os.getloadavg()[0] < (
                os.cpu_count() or 1
            )
            start = time.monotonic()
            with Reader.open(args.binary) as lab:
                lab.traced = args.traced
                row = exercise(lab, action, kind)
            row["seconds"] = time.monotonic() - start
            assert row["seconds"] < 60
            cases.append(row)
    print(json.dumps(cases))


if __name__ == "__main__":
    main()
