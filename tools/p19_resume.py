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
from p17_cases import change
from p17_flow import answer


class Probe(Lab):
    gap = None

    def observe_frames(self, who, args, remote, result, metrics, stderr):
        self.gap = None
        if metrics["exit"] and remote:
            stderr = b"\n".join(
                line
                for line in stderr.splitlines()
                if not line.startswith(b"trial-frame ")
            )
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
    rename = case == "move-node"
    path = "dir/old" if rename else "dir/x"
    seed = lab.seed({"check": b"ok", path: b"base", "unrelated": b"U" * 1048576})
    base = seed["head"]
    lab.start()
    one = (
        change(lab, "a", base, "move", "--rename", "dir/old:dir/x")
        if rename
        else lab.work("a", base, {"dir/x": b"one"})
    )
    if case == "rewrite-intent":
        one = lab.cli("a", "rewrite", "job", one, "1", "revise", "amend", "revised")[
            "head"
        ]
    two = lab.save("a", "job", "two", {"dir/x": b"two"})
    lab.stop()
    kind = "node" if rename else case
    obj, prefix = fixture(lab, kind, one)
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
        "kind": kind,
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
    assert first["complete"] and first["blob_bytes"] == (0 if rename else 3)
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
    for head, label, value in [
        (one, "prior", b"base" if rename else b"one"),
        (two, "last", b"two"),
    ]:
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


def partial_copy(lab, missing, *, legacy_delivery=False):
    # Populate a *new*, isolated test replica from an offline synthetic DB.
    # The source stays intact; never copy completeness certificates to it.
    assert lab.server is None
    folder = lab.root / "hub"
    origin = lab.root / "offline-full"
    folder.rename(origin)
    folder.mkdir()
    with (
        closing(sqlite3.connect(f"file:{origin}/repo?mode=ro", uri=True)) as src,
        closing(sqlite3.connect(folder / "repo")) as dest,
    ):
        assert src.execute("PRAGMA user_version").fetchone() == (2,)
        dest.execute("PRAGMA journal_mode=WAL")
        dest.execute("PRAGMA user_version=2")
        ddl = list(
            src.execute(
                "SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY type='table' DESC"
            )
        )
        for kind, name, sql in ddl:
            # Model a pre-attribution v2 database without modifying the source.
            if legacy_delivery and name in ("hub_deliveries", "mark_unattributed"):
                continue
            dest.execute(sql)
            # A derived same-path birth proof, like a closure certificate,
            # applies to this physical store only, not a partial copy.
            if kind != "table" or name in ("certified", "decision_file_v1", "decision_file_v2"):
                continue
            assert name.replace("_", "").isalnum()
            rows = src.execute(f'SELECT * FROM "{name}"')
            bind = ",".join("?" for _ in rows.description)
            dest.executemany(
                f'INSERT INTO "{name}" VALUES({bind})',
                (row for row in rows if name != "objects" or row[0] not in missing),
            )
        for key in missing:
            assert not dest.execute(
                "SELECT 1 FROM objects WHERE id=?", [key]
            ).fetchone()
        dest.commit()


def compare_gap(lab, case):
    seed = lab.seed({"check": b"ok", "x": b"base", "large": b"X" * 1048576})
    base = seed["head"]
    lab.start()
    h = lab.hub
    heads = {}
    for who in ["b", "a"]:
        changes = {"x": who.encode()}
        if who == "b" and case == "two-blob":
            changes["z"] = b"elsewhere"
        head = lab.work(who, base, changes)
        heads[who] = head
        assert lab.rpc(who, "push", base, head, "deliver")["complete"]
        assert h(who, "submit", head, "job")["adopted"] is None
        if who == "b":
            prior = h("op", "settle", "hub/b/job", "first")["adopted"]
            assert prior["head"] == head
    lab.stop()
    peer = "b" if case == "left-blob" else "a"
    missing = lab.scalar(
        "hub",
        f"SELECT id FROM objects WHERE kind='blob' AND data=x'{peer.encode().hex()}'",
    )
    gaps = {missing}
    if case == "two-blob":
        other = lab.scalar(
            "hub",
            "SELECT id FROM objects WHERE kind='blob' AND CAST(data AS TEXT)='elsewhere'",
        )
        gaps.add(other)
    partial_copy(lab, gaps)
    lab.start()
    assert h("op", "tip") == prior
    expected = {
        "boundary": heads[peer],
        "operation": "compare",
        "kind": "blob",
        "object": missing,
        "version": heads[peer],
        "prefix": "x",
    }
    h("c", "inspect", "job", fail=True)
    assert lab.gap is None
    h("c", "select", "hub/a/job", fail=True)
    assert lab.gap is None
    for who, args in [
        ("a", ["inspect", "job"]),
        ("op", ["select", "hub/a/job"]),
        ("op", ["prepare"]),
    ]:
        h(who, *args, fail=True)
        assert lab.gap == expected, (case, who, args[0])
    assert h("a", "status", "job")["adopted"] is None and h("op", "tip") == prior
    sent = lab.rpc(peer, "push", base, heads[peer], "supplement")
    assert sent["complete"] and sent["blobs"] == sent["blob_bytes"] == 1
    assert h("a", "submit", heads["a"], "job")["adopted"] is None
    seen = h("a", "inspect", "job")["conflict"]
    assert set(seen["paths"]) == {"x"}
    assert [
        bytes(seen["paths"]["x"][s]["data"]) for s in ["base", "left", "right"]
    ] == [b"base", b"b", b"a"]
    assert h("a", "answer", "job", seen["id"], answer("x", b"b+a"))["accepted"]
    selected = h("op", "select", "hub/a/job")
    assert selected["reused"] == ["hub/a/job"]
    proof = h("op", "check", selected["candidate"])["proof"]
    assert h("op", "tip") == prior
    transfers = [sent["blob_bytes"]]
    if case == "two-blob":
        # The unrelated left-side body is first needed for closure, NOT
        # for presenting the right-hand x. No partial publication.
        h("op", "publish", proof, "second", fail=True)
        candidate = json.loads(
            lab.scalar(
                "hub",
                f"SELECT data FROM objects WHERE kind='candidate' AND id='{selected['candidate']}'",
            )
        )
        assert lab.gap == {
            "operation": "publish",
            "boundary": candidate["head"],
            "object": other,
            "kind": "blob",
            "version": heads["b"],
            "prefix": "z",
        }
        assert h("op", "tip") == prior and h("a", "status", "job")["adopted"] is None
        extra = lab.rpc("b", "push", base, heads["b"], "supplement-z")
        assert (
            extra["complete"]
            and extra["blobs"] == 1
            and extra["blob_bytes"] == len(b"elsewhere")
        )
        transfers.append(extra["blob_bytes"])
        proof = h("op", "check", selected["candidate"])["proof"]
    tip = h("op", "publish", proof, "second")
    assert tip["generation"] == prior["generation"] + 1
    assert (
        h("a", "status", "job")["adopted"] == tip
        and h("b", "status", "job")["adopted"] == prior
    )
    assert lab.rpc("op2", "pull", tip["head"], "audit")["complete"]
    lab.stop()
    for label, head, want in [
        ("left", heads["b"], b"b"),
        ("right", heads["a"], b"a"),
        ("final", tip["head"], b"b+a"),
    ]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, label)
        assert (lab.root / "op2" / label / "x").read_bytes() == want
        if case == "two-blob" and label != "right":
            assert (lab.root / "op2" / label / "z").read_bytes() == b"elsewhere"
    return {
        "missing": case,
        "exact_object_checked": True,
        "prefix": "x",
        "compare_gap": 3,
        "non_disclosing_denials": 2,
        "body_bytes": transfers,
        "blocked_incomplete_publication": int(case == "two-blob"),
        "verified_publications": 2,
        "accepted": 2,
        "restored": 3,
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    assert __debug__
    cases = []
    for kind in (
        "commit",
        "node",
        "blob",
        "rewrite-intent",
        "move-node",
        "left-blob",
        "right-blob",
        "two-blob",
    ):
        start = time.monotonic()
        assert shutil.disk_usage(".").free > 10 * 2**30 and os.getloadavg()[0] < (
            os.cpu_count() or 1
        )
        with Probe.open(args.binary) as lab:
            row = (
                compare_gap(lab, kind)
                if kind.endswith("-blob")
                else exercise(lab, kind)
            )
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        cases.append(row)
    print(json.dumps(cases))


if __name__ == "__main__":
    main()
