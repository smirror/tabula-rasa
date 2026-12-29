#!/usr/bin/env -S python3 -B
"""Recover one combined history from a restarted loopback hub, then audit offline.

Run with a prebuilt binary. Pull only the final published head, never the old
versions or drafts separately. Query receipts on the hub, not in the copy.
"""

import argparse
import json
from collections import Counter
from dataclasses import dataclass, replace
from pathlib import Path

from p12_15_flow import identifier
from p16_service import Lab
from p17_cases import dispute, file


@dataclass(frozen=True)
class Entry:
    data: bytes
    birth: str
    name: str
    executable: bool = False


@dataclass(frozen=True)
class Version:
    peer: str
    operation: str
    parents: list
    files: dict
    moves: tuple = ()
    message: str = ""


def audit(lab, versions, amendments):
    """Compare every version, including non-parent dependencies, without a server."""
    assert lab.server is None
    authors = {"root": "tabula"}
    checked = 0
    for i, (head, expected) in enumerate(versions.items()):
        lab.cli("op2", "audit", head)
        info = lab.cli("op2", "show", head)
        actor = authors.setdefault(expected.peer, info["author"])
        assert info["author"] == actor
        assert info["parents"] == expected.parents
        assert info["operation"] == expected.operation
        assert info["message"] == (expected.message or expected.operation)
        if len(expected.parents) == 1:
            assert info["renames"] == [list(edge) for edge in expected.moves]
        else:
            assert "renames" not in info
        if expected.operation == "revise":
            assert info["origin"]["Rewrite"]
        else:
            assert info["origin"] == "Ordinary"

        events = lab.cli("op2", "successors", head)
        if head in amendments:
            draft, revised = amendments[head]
            assert events == [
                {
                    "actor": actor,
                    "request": "revise",
                    "task": "job",
                    "edit": {"Amend": {"message": expected.peer, "draft": draft}},
                    "old": [head],
                    "new": [revised],
                    "expected": {"head": head, "generation": 1},
                    "result": {"head": revised, "generation": 2},
                }
            ]
        else:
            assert events == []

        directory = f"v{i}"
        lab.cli("op2", "restore-all", head, directory)
        restored = lab.root / "op2" / directory
        assert {p.name for p in restored.iterdir()} == expected.files.keys(), i
        for path, entry in expected.files.items():
            p = restored / path
            assert p.is_file() and not p.is_symlink()
            assert p.read_bytes() == entry.data, (i, path)
            assert bool(p.stat().st_mode & 0o111) == entry.executable, (i, path)
            trace = lab.cli("op2", "file-id", head, path)
            assert trace["birth"] == {"id": entry.birth, "path": entry.name}, (i, path)
            assert trace["file_id"] == identifier(entry.birth, entry.name), (i, path)
            if len(expected.parents) == 2:
                assert trace["lineage"][-1]["via"] == [
                    {"id": parent, "path": path}
                    for parent in expected.parents
                    if path in versions[parent].files
                ]
            checked += 1
    assert len(set(authors.values())) == len(authors)
    return checked


def amend(lab, who, old, draft):
    tip = lab.cli(
        who, "rewrite", "job", old, "1", "revise", "amend", who, "--draft", draft
    )
    assert tip["generation"] == 2
    return tip["head"]


def exercise(lab):
    genesis = lab.cli("a", "tip", "main")
    root = genesis["head"]
    files = {
        "check": b"ok",
        "note": b"base\n",
        "tool": b"tool\n",
        "again": b"same\n",
        "gone": bytes(range(256)),
    }
    seed = lab.seed(files)
    base = seed["head"]
    lab.start()
    hub = lab.hub
    assert hub("op", "tip") == seed

    # Separate old versions, drafts and amend events, with intentionally identical
    # task/request names. Neither author pushes the old version or draft directly.
    lab.rpc("a", "fetch", base, "tool", "moved", "again", "gone", "note")
    lab.cli("a", "branch", "job", base)
    work = lab.root / "a"
    (work / "tool").write_bytes(files["tool"])
    (work / "tool").chmod(0o700)
    (work / "note").write_bytes(b"first A\n")
    drop = ["--delete", "again", "--delete", "gone"]
    old_a = lab.cli(
        "a", "record-fast", "job", base, "0", ".", "old", "old", "tool", "note", *drop
    )["head"]
    lab.cli("a", "branch", "draft", old_a)
    (work / "again").write_bytes(files["again"])
    (work / "note").write_bytes(b"A\n")
    changes = ["again", "note", "--rename", "tool:moved"]
    draft_a = lab.cli(
        "a", "record-fast", "draft", old_a, "0", ".", "draft", "draft", *changes
    )["head"]
    a = amend(lab, "a", old_a, draft_a)

    old_b = lab.work("b", base, {"note": b"first B\n", "extra": b"v1"}, request="old")
    lab.cli("b", "branch", "draft", old_b)
    draft_b = lab.save("b", "draft", "draft", {"note": b"B\n", "extra": b"v2"})
    b = amend(lab, "b", old_b, draft_b)
    c = lab.work("c", base, {"copy": files["tool"]})

    # Only opaque IDs and authored values enter the oracle. Equal bytes do not
    # identify the recreation, the moved executable or C's non-executable copy.
    initial = {p: Entry(body, base, p) for p, body in files.items()}
    note = initial["note"]
    first_a = {
        "check": initial["check"],
        "tool": replace(initial["tool"], executable=True),
        "note": replace(note, data=b"first A\n"),
    }
    right = {
        "check": initial["check"],
        "moved": first_a["tool"],
        "again": Entry(files["again"], draft_a, "again"),
        "note": replace(note, data=b"A\n"),
    }
    first_b = {
        **initial,
        "note": replace(note, data=b"first B\n"),
        "extra": Entry(b"v1", old_b, "extra"),
    }
    left = {
        **first_b,
        "note": replace(note, data=b"B\n"),
        "extra": replace(first_b["extra"], data=b"v2"),
    }
    copy = Entry(files["tool"], c, "copy")
    move = (("tool", "moved"),)
    versions = {
        root: Version("root", "init", [], {}, message="empty"),
        base: Version("hub", "seed", [root], initial),
        old_a: Version("a", "old", [base], first_a),
        draft_a: Version("a", "draft", [old_a], right, move),
        a: Version("a", "revise", [base], right, move, "a"),
        old_b: Version("b", "old", [base], first_b),
        draft_b: Version("b", "draft", [old_b], left),
        b: Version("b", "revise", [base], left, message="b"),
        c: Version("c", "edit", [base], {**initial, "copy": copy}),
    }
    assert len(versions) == 9
    amendments = {old_a: (draft_a, a), old_b: (draft_b, b)}

    receipts = {}
    tip = seed
    for who, source in [("b", b), ("c", c), ("a", a)]:
        report = lab.rpc(who, "push", base, source, "deliver")
        assert report["complete"] and not report["remaining"]
        expected = (1, 0) if who == "c" else (3, 1)
        assert (report["commits"], report["edits"]) == expected
        key = f"hub/{who}/offer"
        receipt = hub(who, "submit", source, "offer")
        assert receipt == {
            "target": "main",
            "submission": {"source": source, "request": key, "after": []},
            "adopted": None,
        }
        if who == "a":
            review = hub(who, "inspect", "offer")
            assert review["status"] == receipt and review["main"] == tip
            assert review["state"] == "conflict"
            ticket = review["conflict"]
            assert ticket["base"] == base
            assert (ticket["left"], ticket["right"]) == (tip["head"], a)
            assert ticket["paths"] == {
                "note": dispute(note.data, left["note"].data, right["note"].data)
            }
            answer = json.dumps({"note": file(b"B+A\n")})
            result = hub(who, "answer", "offer", ticket["id"], answer)
            assert result == {"accepted": True}
            assert hub(who, "status", "offer") == receipt

        batch = hub("op", "select", key)
        assert batch["included"] == [key] and not batch["conflicts"]
        assert batch["reused"] == ([key] if who == "a" else [])
        proof = hub("op", "check", batch["candidate"])["proof"]
        assert hub("op", "tip") == tip
        prior = tip
        tip = hub("op", "publish", proof, f"publish-{who}")
        head = tip["head"]
        assert tip == {"head": head, "generation": prior["generation"] + 1}
        assert hub("op", "tip") == tip
        receipts[who] = {**receipt, "adopted": tip}
        assert hub(who, "status", "offer") == receipts[who]
        if who == "b":
            assert head == b
        else:
            assert head not in versions
            if who == "c":
                merged = {**left, "copy": copy}
            else:
                merged = {
                    **right,
                    "note": replace(note, data=b"B+A\n"),
                    "extra": left["extra"],
                    "copy": copy,
                }
            versions[head] = Version(
                "hub", "merge", [prior["head"], source], merged, message="merge into main"
            )

    # Lab uses subprocess.run per client call. Disconnect even the old stores
    # before restarting. Keep only the TLS identities for new, empty clients.
    assert [c["op"] for c in lab.calls if c["who"] == "op2"] == ["init"]
    lab.stop()
    for who in (*receipts, "op", "op2"):
        (lab.root / who).rename(lab.root / f"offline-{who}")
    lab.start()
    (lab.root / "op2").mkdir()
    lab.cli("op2", "init")
    assert lab.cli("op2", "tip", "main") == genesis
    assert hub("op2", "tip") == tip
    pull = lab.rpc("op2", "pull", tip["head"], "restore")
    assert pull["head"] == tip["head"] and pull["complete"] and not pull["remaining"]
    assert pull["reused"] == 2  # Only genesis and the empty tree.
    assert pull["transferred"] == pull["objects"] - 2

    # Status is owner-scoped, not part of pull. Query it only after recovery,
    # without reopening any contributing DB or replaying a write.
    for who, original in receipts.items():
        (lab.root / who).mkdir()
        lab.cli(who, "init")
        assert hub(who, "status", "offer") == original
    assert hub("op2", "tip") == tip
    lab.stop()
    assert lab.cli("op2", "tip", "main") == genesis
    checked = audit(lab, versions, amendments)
    counts = Counter(call["op"] for call in lab.calls)
    assert counts["pull"] == 1 and counts["serve-hub"] == 2
    assert counts["restore-all"] == counts["audit"] == len(versions)
    assert counts["file-id"] == checked
    assert counts["hub publish"] == counts["hub submit"] == len(receipts)
    return {
        "calls": counts,
        "summary": {
            "versions_restored": len(versions),
            "entries_checked": checked,
            "merges": sum(len(v.parents) == 2 for v in versions.values()),
            "amendments": len(amendments),
            "receipts_recovered": len(receipts),
            "objects_transferred": pull["transferred"],
            "exchanges": sum("sent" in c for c in lab.calls),
            "sent": sum(c.get("sent", 0) for c in lab.calls),
            "received": sum(c.get("received", 0) for c in lab.calls),
        },
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions required; disable Python optimization")
    with Lab.open(args.binary) as lab:
        result = exercise(lab)
    print(json.dumps(result))
