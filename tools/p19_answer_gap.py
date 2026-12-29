"""mTLS: remove dependencies only in a new copy, after presentation or decision."""

import argparse
import json
import os
import shutil
import time
from pathlib import Path

from p17_cases import change, file
from p17_flow import answer
from p19_resume import Probe, partial_copy


def exercise(lab, case):
    # Distinct files share neither content nor decision keys. A second
    # independently answered path must survive all the failed operations.
    base = lab.seed(
        {"check": b"ok", "doc": b"base", "side": b"zero", "large": b"Q" * 1048576}
    )["head"]
    lab.policy["members"]["op2"]["grants"].remove("read")
    lab.configure()
    lab.start()
    h = lab.hub
    heads = {}
    for who, body in [("b", b"left"), ("a", b"right")]:
        head = lab.work(who, base, {"doc": body, "side": who.encode()})
        heads[who] = head
        assert lab.rpc(who, "push", base, head, "send")["complete"]
        assert h(who, "submit", head, "job")["adopted"] is None
        if who == "b":
            prior = h("op", "settle", "hub/b/job", "first")["adopted"]
            assert prior["head"] == head
    view = h("a", "inspect", "job")
    assert view["state"] == "conflict" and set(view["conflict"]["paths"]) == {
        "side",
        "doc",
    }
    ticket = view["conflict"]["id"]
    key = view["evidence"]["paths"]["doc"]["key"]

    def command(data):
        return ("answer", "job", ticket, answer("doc", data))

    original = command(b"joined")
    assert h("a", "answer", "job", ticket, answer("side", b"b+a"))["accepted"]
    saved = case in ("saved-blob", "saved-decision", "both", "advanced")
    if saved:
        assert h("a", *original)["accepted"]
    first = prior
    if case == "advanced":
        advanced = lab.work("c", heads["b"], {"extra": b"unrelated"})
        assert lab.rpc("c", "push", heads["b"], advanced, "advance")["complete"]
        h("c", "submit", advanced, "advance")
        prior = h("op", "settle", "hub/c/advance", "advance")["adopted"]
        assert prior["head"] == advanced
    lab.stop()

    def obj(id):
        return json.loads(
            lab.scalar("hub", f"SELECT data FROM objects WHERE id='{id}'")
        )

    source = "b" if case.startswith("left") else "a"
    version = heads[source]
    node = obj(version)["snapshot"]
    for b in b"do":
        node = obj(node)["children"][str(b)]
    content = obj(obj(node)["children"][str(ord("c"))])["file"]["data"]
    absent = set()
    if not saved or case == "both":
        is_node = case.endswith("node")
        missing = node if is_node else content
        absent.add(missing)
        need = {
            "operation": "answer",
            "boundary": ticket,
            "kind": "node" if is_node else "blob",
            "object": missing,
            "version": version,
            "prefix": "do" if is_node else "doc",
        }
    if saved:
        decision = lab.scalar(
            "hub", f"SELECT decision FROM hub_decisions WHERE comparison='{key}'"
        )
        prior_key, patch = obj(decision)
        assert prior_key == key
        body = patch["doc"]["data"]
        record = case == "saved-decision"
        lost = decision if record else body
        absent.add(lost)
        reuse = {
            "operation": "reuse-answer",
            "boundary": ticket,
            "kind": "decision" if record else "blob",
            "object": lost,
            "version": None,
            "prefix": None if record else "doc",
        }
    partial_copy(lab, absent)
    lab.start()
    denied = 0

    def opaque(who, *args):
        nonlocal denied
        h(who, *args, fail=True)
        assert lab.gap is None
        denied += 1

    opaque("c", *original)
    opaque("b", *original)
    opaque("a", "answer", "job", "e" * 64, original[-1])
    opaque("a", "answer", "job", ticket, answer("unknown", b"bad"))
    opaque("c", "inspect", "job")
    opaque("c", "select", "hub/a/job")
    opaque("op2", "select", "hub/a/job")
    assert h("op", "tip") == prior

    def count():
        return lab.scalar("hub", "SELECT count(*) FROM hub_decisions")

    repaired = 0
    uses = 0
    answers = 0
    if case == "both":
        opaque("a", *command(b"overwrite"))
        assert count() == 2
    if not saved or case == "both":
        h("a", *original, fail=True)
        assert lab.gap == need, (case, "answer", lab.gap and lab.gap["kind"])
        answers += 1
        assert count() == 1 + int(saved)
        assert h("a", "status", "job") == view["status"] and h("op", "tip") == prior
        transfer = lab.rpc(source, "push", base, version, "repair")
        repaired = transfer["blob_bytes"]
        assert transfer["complete"] and repaired == (
            0 if is_node else (4 if source == "b" else 5)
        )
        lab.restart()
    if saved:
        for who, args in [
            ("a", ("inspect", "job")),
            ("op", ("select", "hub/a/job")),
            ("op", ("prepare",)),
            ("op", ("settle", "hub/a/job", "final")),
        ]:
            h(who, *args, fail=True)
            if case == "advanced" and not uses:
                assert lab.gap and lab.gap["boundary"] != ticket
                ticket = lab.gap["boundary"]
                reuse["boundary"] = ticket
            assert lab.gap == reuse, (case, args[0], lab.gap and lab.gap["kind"])
            uses += 1
        assert h("op", "tip") == prior and h("a", "status", "job") == view["status"]
        if case == "advanced":
            opaque("a", *original)
            original = command(b"joined")
        opaque("a", *command(b"overwrite"))
        assert (
            count() == 2
            and lab.scalar("hub", f"SELECT count(*) FROM objects WHERE id='{lost}'")
            == 0
        )
        h("a", "inspect", "job", fail=True)
        assert lab.gap == reuse
        uses += 1
    # Replay the original response, never send a replacement decision.
    assert h("a", *original) == {"accepted": True}
    lab.restart()
    assert h("a", *original) == {"accepted": True}
    opaque("a", *command(b"overwrite"))
    assert count() == 2
    view = h("a", "inspect", "job")
    assert view["state"] == "ready" and view["reused"]
    for args in [("select", "hub/a/job"), ("prepare",)]:
        batch = h("op", *args)
        assert batch["included"] == batch["reused"] == ["hub/a/job"]
    assert h("op", "tip") == prior
    adopted = h("op", "settle", "hub/a/job", "final")
    assert not adopted["replay"] and adopted["proof"]
    final = adopted["adopted"]
    assert final["generation"] == prior["generation"] + 1
    assert h("op", "settle", "hub/a/job", "final") == {**adopted, "replay": True}
    assert h("a", "status", "job")["adopted"] == final
    assert h("b", "status", "job")["adopted"] == first
    opaque("a", *original)
    lab.policy["members"]["op2"]["grants"].append("read")
    lab.configure()
    assert lab.rpc("op2", "pull", final["head"], "audit")["complete"]
    lab.stop()
    for name, head, doc, side in [
        ("old", base, b"base", b"zero"),
        ("left", heads["b"], b"left", b"b"),
        ("right", heads["a"], b"right", b"a"),
        ("adopted", final["head"], b"joined", b"b+a"),
    ]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, name)
        out = lab.root / "op2" / name
        assert (out / "doc").read_bytes() == doc and (out / "side").read_bytes() == side
        assert (out / "large").read_bytes() == b"Q" * 1048576
    assert lab.cli("op2", "show", final["head"])["parents"] == [
        prior["head"],
        heads["a"],
    ]
    if case == "advanced":
        assert (out / "extra").read_bytes() == b"unrelated"
    for who in "abc":
        assert not lab.scalar(
            who, "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>16"
        )
    return {
        "case": case,
        "answer_notices": answers,
        "reuse_notices": uses,
        "opaque_denials": denied,
        "repair_push_bytes": repaired,
        "decision_replayed": saved,
        "verified_adoption": 1,
        "restored": 4,
    }


def presentation_controls(lab, case):
    # A changed policy invalidates old tickets even when grants are identical.
    # Derived bodies have no source version; only a new inspection repairs them.
    move = case == "move"
    seed = (
        {"check": b"ok", "old": b"seed"}
        if move
        else {"check": b"ok", "doc": b"base", "auto": b"one\ntwo\nthree\n"}
    )
    base = lab.seed(seed)["head"]
    lab.start()
    h = lab.hub
    if move:
        left = change(lab, "b", base, "delete", "--delete", "old")
        right = change(lab, "a", base, "move", "--rename", "old:new")
        response = json.dumps({"old": None, "new": file(b"seed")})
    else:
        left = lab.work("b", base, {"doc": b"left", "auto": b"one\ntwo\nB\n"})
        right = lab.work("a", base, {"doc": b"right", "auto": b"A\ntwo\nthree\n"})
        response = answer("doc", b"joined")
    for who, head in [("b", left), ("a", right)]:
        assert lab.rpc(who, "push", base, head, "send")["complete"]
        h(who, "submit", head, "job")
        if who == "b":
            prior = h("op", "settle", "hub/b/job", "first")["adopted"]
    ticket = h("a", "inspect", "job")["conflict"]["id"]
    lab.stop()

    def obj(k):
        return json.loads(lab.scalar("hub", f"SELECT data FROM objects WHERE id='{k}'"))

    path = "ne" if move else "doc"
    node = obj(right)["snapshot"]
    for b in path.encode():
        node = obj(node)["children"][str(b)]
    lost = node if move else obj(node)["file"]["data"]
    if case == "automatic":
        lost = obj(ticket)[0]["plan"]["patch"]["auto"]["data"]
    partial_copy(lab, {lost})
    lab.start()
    args = ("answer", "job", ticket, response)
    if case == "revision":
        lab.configure()
        h("a", *args, fail=True)
        assert lab.gap is None
    elif move:
        h("a", *args[:-1], answer("new", b"seed"), fail=True)
        assert lab.gap is None
        h("a", *args, fail=True)
        assert lab.gap == {
            "operation": "answer",
            "kind": "node",
            "boundary": ticket,
            "object": lost,
            "prefix": "ne",
            "version": right,
        }
    else:
        h("a", *args, fail=True)
        assert lab.gap == {
            "operation": "reinspect",
            "kind": "blob",
            "boundary": ticket,
            "object": lost,
            "prefix": "auto",
            "version": None,
        }
    assert (
        h("op", "tip") == prior
        and lab.scalar("hub", "SELECT count(*) FROM hub_decisions") == 0
    )
    sent = 0
    if case != "automatic":
        report = lab.rpc("a", "push", base, right, "repair")
        sent = report["blob_bytes"]
        assert report["complete"] and sent == (0 if move else 5)
    lab.restart()
    current = h("a", "inspect", "job")["conflict"]["id"]
    assert (current != ticket) == (case == "revision")
    assert h("a", "answer", "job", current, response)["accepted"]
    tip = h("op", "settle", "hub/a/job", "final")["adopted"]
    assert (
        tip["generation"] == prior["generation"] + 1
        and h("a", "status", "job")["adopted"] == tip
    )
    assert lab.rpc("op2", "pull", tip["head"], "restore")["complete"]
    lab.stop()
    for name, version in [
        ("base", base),
        ("left", left),
        ("right", right),
        ("last", tip["head"]),
    ]:
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, name)
    out = lab.root / "op2" / "last"
    if move:
        assert (out / "new").read_bytes() == b"seed" and not (out / "old").exists()
    else:
        assert (out / "doc").read_bytes() == b"joined" and (
            out / "auto"
        ).read_bytes() == b"A\ntwo\nB\n"
    return {
        "case": case,
        "answer_notices": int(move),
        "reinspect_notices": int(case == "automatic"),
        "reuse_notices": 0,
        "opaque_denials": int(case != "automatic"),
        "repair_push_bytes": sent,
        "decision_replayed": False,
        "verified_adoption": 1,
        "restored": 4,
    }


def correction(lab):
    # The correction path uses a failed candidate, not a conflict ticket.
    lab.policy["rule"]["forbid_pair"] = [["x", "one"], ["y", "two"]]
    lab.configure()
    base = lab.seed({"x": b"off", "y": b"off", "check": b"ok"})
    lab.start()
    h = lab.hub
    heads = {}
    for who, path, value in [("a", "x", b"one"), ("b", "y", b"two")]:
        head = lab.work(who, base["head"], {path: value})
        heads[who] = head
        assert lab.rpc(who, "push", base["head"], head, "send")["complete"]
        h(who, "submit", head, "job")
    candidate = h("op", "prepare")["candidate"]
    h("op", "check", candidate, fail=True)
    assert lab.gap is None
    view = h("a", "inspect", "job")
    assert view["state"] == "failed" and view["scope"] == ["x"]
    lab.stop()

    def obj(k):
        return json.loads(lab.scalar("hub", f"SELECT data FROM objects WHERE id='{k}'"))

    version = obj(candidate)["head"]
    node = obj(obj(version)["snapshot"])["children"][str(ord("x"))]
    partial_copy(lab, {node})
    lab.start()
    args = ("correct", "job", candidate, answer("x", b"fixed"))
    for who, params in [
        ("b", args),
        ("a", (*args[:-1], answer("y", b"bad"))),
        ("a", ("correct", "job", "f" * 64, args[-1])),
    ]:
        h(who, *params, fail=True)
        assert lab.gap is None
    h("a", *args, fail=True)
    assert lab.gap == {
        "operation": "correct",
        "boundary": candidate,
        "kind": "node",
        "object": node,
        "version": version,
        "prefix": "x",
    }
    assert h("a", "inspect", "job") == view and h("op", "tip") == base
    sent = lab.rpc("a", "push", base["head"], heads["a"], "repair")
    assert sent["complete"] and sent["blob_bytes"] == 0
    lab.restart()
    fresh = h("a", *args)["candidate"]
    assert fresh != candidate
    proof = h("op", "check", fresh)["proof"]
    assert h("op", "tip") == base
    final = h("op", "publish", proof, "fixed")
    assert (
        final["generation"] == base["generation"] + 1
        and h("op", "publish", proof, "fixed") == final
    )
    for who in heads:
        assert h(who, "status", "job")["adopted"] == final
    assert lab.rpc("op2", "pull", final["head"], "audit")["complete"]
    lab.stop()
    for name, head, x, y in [
        ("base", base["head"], b"off", b"off"),
        ("a1", heads["a"], b"one", b"off"),
        ("b1", heads["b"], b"off", b"two"),
        ("bad", version, b"one", b"two"),
        ("final", final["head"], b"fixed", b"two"),
    ]:
        lab.cli("op2", "audit", head)
        lab.cli("op2", "restore-all", head, name)
        out = lab.root / "op2" / name
        assert (out / "x").read_bytes() == x and (out / "y").read_bytes() == y
    return {
        "case": "correction",
        "answer_notices": 0,
        "reuse_notices": 0,
        "correction_notices": 1,
        "opaque_denials": 3,
        "repair_push_bytes": 0,
        "decision_replayed": False,
        "verified_adoption": 1,
        "restored": 5,
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    assert __debug__
    rows = []
    for case in [
        "left-blob",
        "right-blob",
        "left-node",
        "right-node",
        "saved-blob",
        "saved-decision",
        "both",
        "advanced",
        "correction",
        "automatic",
        "revision",
        "move",
    ]:
        assert (
            os.getloadavg()[0] < (os.cpu_count() or 1)
            and shutil.disk_usage(".").free > 10 * 2**30
        )
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            if case == "correction":
                row = correction(lab)
            elif case in ("automatic", "revision", "move"):
                row = presentation_controls(lab, case)
            else:
                row = exercise(lab, case)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
