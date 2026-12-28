"""Controlled evidence gaps, opaque denials and exact mTLS retry through verified adoption."""

import argparse
import json
import os
import shutil
import sqlite3
import time
from contextlib import closing
from pathlib import Path

from p16_service import Lab


class Probe(Lab):
    gap = None

    def observe_frames(self, who, args, remote, result, metrics, stderr):
        self.gap = None
        if metrics["exit"] and remote:
            marker = b"Error: hub needs "
            if stderr.startswith(marker):
                self.gap = json.loads(stderr[len(marker) :])
            else:
                assert marker not in stderr and b'"object"' not in stderr
                if remote.startswith("hub "):
                    assert stderr.strip() == b"Error: hub request refused"


def fixture(lab, case, one):
    # Build an isolated partial replica using *new* content-addressed rows.
    # No deletion, overwrite, forged successful check or change to a ref.
    with (
        closing(sqlite3.connect(f"file:{lab.root}/a/repo?mode=ro", uri=True)) as src,
        closing(sqlite3.connect(lab.root / "hub/repo")) as dest,
    ):

        def stage(key, kind):
            row = src.execute(
                "SELECT id,kind,data FROM objects WHERE id=? AND kind=?", [key, kind]
            ).fetchone()
            assert row
            dest.execute("INSERT INTO objects VALUES(?,?,?)", row)
            return json.loads(row[2])

        if case == "commit":
            return one, None
        commit = stage(one, "commit")
        if case == "rewrite-intent":
            dest.commit()
            return commit["origin"]["Rewrite"], None
        node = commit["snapshot"]
        prefix = ""
        for edge in b"dir/x":
            if case == "node" and prefix == "dir":
                dest.commit()
                return node, prefix
            node = stage(node, "node")["children"][str(edge)]
            prefix += chr(edge)
        assert case == "blob"
        data = stage(node, "node")["file"]["data"]
        dest.commit()
        return data, prefix


def exercise(lab, case):
    for who in ("a", "hub"):
        (lab.root / who / "dir").mkdir()
    lab.policy["members"]["b"]["grants"] = ["submit"]
    lab.policy["members"]["c"]["grants"] = ["read"]
    lab.configure()
    seed = lab.seed({"check": b"ok", "dir/x": b"base", "unrelated": b"U" * 1048576})
    base = seed["head"]
    lab.start()
    one = lab.work("a", base, {"dir/x": b"one"})
    if case == "rewrite-intent":
        one = lab.cli("a", "rewrite", "job", one, "1", "revise", "amend", "revised")[
            "head"
        ]
    two = lab.save("a", "job", "two", {"dir/x": b"two"})
    lab.stop()
    obj, prefix = fixture(lab, case, one)
    lab.start()
    h = lab.hub
    assert h("op", "tip") == seed
    # Untrusted labels, invalid addresses and missing rights stay opaque.
    for who, key in [("b", one), ("c", one), ("a", "invalid")]:
        h(who, "submit", key, "job", fail=True)
        assert lab.gap is None
    lab.rpc("b", "fetch", base, "dir/x", fail=True)
    assert lab.gap is None
    expected = {
        "boundary": one,
        "operation": "submit",
        "kind": case,
        "object": obj,
        "version": one if prefix else None,
        "prefix": prefix,
    }
    h("a", "submit", one, "job", fail=True)
    assert lab.gap == expected, (case, "submit")
    assert h("a", "status", "job") is None
    lab.rpc("a", "push", one, two, "second", fail=True)
    assert lab.gap == {**expected, "operation": "push-base"}, (case, "push")
    assert (
        h("op", "tip") == seed
        and lab.scalar("hub", "SELECT count(*) FROM submissions") == 0
    )
    # The same incomplete base is opaque to a submit-only principal. Use a
    # separate local store with the actual versions but B's restricted leaf.
    b = [
        "remote",
        "--addr",
        f"{lab.endpoint[0]}:{lab.endpoint[1]}",
        "--name",
        "localhost",
        "--ca",
        "../ca.pem",
        "--cert",
        "../b.pem",
        "--key",
        "../b.key",
        "--peer",
        "../hub.pem",
    ]
    lab.cli("a", *b, "push", one, two, "blind", remote="push", fail=True)
    assert lab.gap is None
    lab.restart()
    # Only the missing series from the known ancestor is requested. Then
    # repeat the original operations, including their original request names.
    first = lab.rpc("a", "push", base, one, "first")
    assert first["complete"] and first["blob_bytes"] == 3
    receipt = h("a", "submit", one, "job")
    assert receipt["adopted"] is None and receipt["submission"]["source"] == one
    assert h("a", "submit", one, "job") == receipt
    h("a", "submit", two, "job", fail=True)
    assert lab.gap is None
    second = lab.rpc("a", "push", one, two, "second")
    assert second["complete"] and second["blob_bytes"] == 3
    assert h("a", "submit", two, "next", "--after", "hub/a/job")["adopted"] is None
    assert h("op", "tip") == seed
    batch = h("op", "prepare")
    assert batch["included"] == ["hub/a/job", "hub/a/next"]
    proof = h("op", "check", batch["candidate"])["proof"]
    assert h("op", "tip") == seed
    tip = h("op", "publish", proof, "publish")
    assert tip == {"head": two, "generation": seed["generation"] + 1}
    assert h("op", "publish", proof, "publish") == tip
    for name, head in [("job", one), ("next", two)]:
        status = h("a", "status", name)
        assert status["adopted"] == tip and status["submission"]["source"] == head
    assert (
        lab.scalar(
            "a", "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>3"
        )
        == 1
    )  # base
    assert (
        lab.scalar(
            "a", "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>4"
        )
        == 0
    )
    assert (lab.root / "a/dir/x").read_bytes() == b"two"
    assert lab.rpc("op2", "pull", two, "audit")["complete"]
    lab.stop()
    for head, label, value in [(one, "prior", b"one"), (two, "last", b"two")]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, label)
        assert (lab.root / "op2" / label / "dir/x").read_bytes() == value
        assert (lab.root / "op2" / label / "unrelated").read_bytes() == b"U" * 1048576
    return {
        "missing": case,
        "exact_object_checked": True,
        "prefix": prefix,
        "submit_gap": 1,
        "push_base_gap": 1,
        "non_disclosing_denials": 6,
        "body_bytes": [first["blob_bytes"], second["blob_bytes"]],
        "accepted": 2,
        "verified_publications": 1,
        "restored": 2,
        "calls": len(lab.calls),
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    assert __debug__
    cases = []
    for kind in ("commit", "node", "blob", "rewrite-intent"):
        start = time.monotonic()
        assert shutil.disk_usage(".").free > 10 * 2**30 and os.getloadavg()[0] < (
            os.cpu_count() or 1
        )
        with Probe.open(args.binary) as lab:
            row = exercise(lab, kind)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        cases.append(row)
    print(json.dumps(cases))


if __name__ == "__main__":
    main()
