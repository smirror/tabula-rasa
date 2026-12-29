#!/usr/bin/env -S python3 -B
"""P17 owner review over loopback mTLS, one disposable Lab per case.

Run with a prebuilt binary. Only op2 pulls history, once after publication.
Case elapsed time includes setup and the offline oracle. Per-operation times
sum harness calls, including CLI startup. No tickets or receipts are printed.
"""

import argparse
import json
from collections import Counter
from pathlib import Path

from p12_15_flow import identifier
from p16_service import Lab


def file(body):
    return None if body is None else {"data": list(body), "executable": False}


def dispute(base, left, right, kind="content"):
    return {"kind": kind, "base": file(base), "left": file(left), "right": file(right)}


class Case:
    def __init__(self, lab, files):
        self.lab = lab
        self.tip = lab.seed({"check": b"ok", **files})
        self.base = self.tip["head"]
        self.history = {}
        self.identities = {}
        self.expect(self.base, None, files, "seed")
        self.prompts = Counter()
        self.tickets = set()
        self.decisions = set()
        self.evidence = {}
        self.reused_paths = 0
        lab.start()
        assert lab.hub("a", "tip") == self.tip

    def expect(self, head, parents, files, operation="edit", ids=None):
        assert head not in self.history
        snapshot = {"check": b"ok", **files}
        origins = {p: (self.base, p) for p in snapshot}
        origins.update(ids or {})
        self.identities[head] = {
            p: identifier(*origin) for p, origin in origins.items()
        }
        self.history[head] = (parents, snapshot, operation)

    def submit(self, who, base, head, request="req", edits=0):
        report = self.lab.rpc(who, "push", base, head, "send-" + request)
        assert report["complete"] and report["edits"] == edits
        receipt = self.lab.hub(who, "submit", head, request)
        assert receipt["adopted"] is None and receipt["target"] == "main"
        assert receipt["submission"] == {
            "source": head,
            "request": f"hub/{who}/{request}",
            "after": [],
        }
        return receipt

    def publish(self, who, receipt, request="req"):
        hub = self.lab.hub
        key = receipt["submission"]["request"]
        # Select C alone even when A's older, answered receipt is ready.
        if who == "c":
            batch = hub("op", "select", key)
        else:
            batch = hub("op", "prepare", "--limit", "1")
        assert batch["included"] == [key] and batch["candidate"]
        assert batch["reused"] == ([key] if who == "a" and self.tickets else [])
        proof = hub("op", "check", batch["candidate"])["proof"]
        assert proof and hub("op", "tip") == self.tip
        tip = hub("op", "publish", proof, f"accept-{who}-{request}")
        assert tip["generation"] == self.tip["generation"] + 1
        if who != "a":
            assert tip["head"] == receipt["submission"]["source"]
        self.tip = tip
        assert hub("op", "tip") == tip
        observed = hub(who, "inspect", request)
        assert observed["state"] == "adopted" and observed["conflict"] is None
        assert observed["status"] == {**receipt, "adopted": tip}
        return tip["head"]

    def compete(self, a, b, edits=0):
        first = self.submit("b", self.base, b, edits=edits)
        self.publish("b", first)
        self.pending = self.submit("a", self.base, a, edits=edits)

    def ready(self):
        review = self.lab.hub("a", "inspect", "req")
        assert review["status"] == self.pending and review["state"] == "ready"
        assert review["conflict"] is None and review["reused"] == bool(self.tickets)
        assert self.lab.hub("a", "tip") == self.tip

    def prompt(self, paths, *, base=None, moves=()):
        batch = self.lab.hub("op", "prepare", "--limit", "1")
        assert batch["candidate"] is None and not batch["included"]
        assert set(batch["conflicts"]) == {self.pending["submission"]["request"]}
        review = self.lab.hub("a", "inspect", "req")
        assert review["status"] == self.pending and review["state"] == "conflict"
        assert review["main"] == self.tip
        ticket = review["conflict"]
        assert ticket["base"] == (base or self.base)
        assert ticket["left"] == self.tip["head"]
        assert ticket["right"] == self.pending["submission"]["source"]
        assert ticket["left_moves"] == list(moves) and ticket["right_moves"] == []
        assert ticket["paths"] == paths
        assert ticket["id"] and ticket["id"] not in self.tickets
        # Evidence includes carried decisions too, unlike the actionable paths.
        evidence = review["evidence"]["paths"]
        assert evidence.keys() == (self.evidence or paths).keys()
        for path, point in evidence.items():
            assert point["key"] and point["answered"] is (path not in paths)
            assert point["identities"] == {
                side: self.identities[ticket[side]].get(path)
                for side in ("base", "left", "right")
            }
            if path in paths:
                assert point["kind"] == paths[path]["kind"]
                self.decisions.add(point["key"])
                if self.evidence:
                    assert point["key"] != self.evidence[path]["key"]
            else:
                assert point == {**self.evidence[path], "answered": True}
                self.reused_paths += 1
        self.evidence = evidence
        self.tickets.add(ticket["id"])
        self.prompts.update(paths.keys())
        return ticket

    def answer(self, ticket, entries):
        assert entries.keys() == ticket["paths"].keys()
        answer = {p: file(v) for p, v in entries.items()}
        payload = json.dumps(answer, separators=(",", ":"))
        result = self.lab.hub("a", "answer", "req", ticket["id"], payload)
        assert result == {"accepted": True}
        self.ready()  # The answer itself must not move main or adopt A.

    def finish(self, files, ids=None, born=()):
        parents = [self.tip["head"], self.pending["submission"]["source"]]
        head = self.publish("a", self.pending)
        origins = dict(ids or {})
        origins.update({p: (head, p) for p in born})
        self.expect(head, parents, files, "merge", origins)
        assert self.lab.hub("op", "prepare", "--limit", "1")["candidate"] is None
        lab = self.lab
        assert not any(c["who"] == "op2" and c["op"] != "init" for c in lab.calls)
        assert lab.rpc("op2", "pull", head, "restore")["complete"]
        lab.stop()
        lab.cli("op2", "audit", head)
        for i, (version, model) in enumerate(self.history.items()):
            parents, expected, op = model
            info = lab.cli("op2", "show", version)
            assert info["operation"] == op
            if parents is not None:
                assert info["parents"] == parents
            directory = f"v{i}"
            lab.cli("op2", "restore-all", version, directory)
            restored = lab.root / "op2" / directory
            assert {p.name for p in restored.iterdir()} == expected.keys()
            for path, body in expected.items():
                p = restored / path
                assert p.is_file() and not p.is_symlink() and p.read_bytes() == body
                assert not p.stat().st_mode & 0o111
                identity = lab.cli("op2", "file-id", version, path)
                assert identity["file_id"] == self.identities[version][path]
        return head


def distinct_lines(lab):
    case = Case(lab, {"x": b"one\ntwo\nthree\n"})
    left = {"x": b"one\ntwo\nB\n"}
    right = {"x": b"A\ntwo\nthree\n"}
    a = lab.work("a", case.base, right)
    b = lab.work("b", case.base, left)
    case.expect(a, [case.base], right)
    case.expect(b, [case.base], left)
    case.compete(a, b)
    case.ready()
    case.finish({"x": b"A\ntwo\nB\n"})
    return case


def change(lab, who, base, operation, flag, paths):
    lab.rpc(who, "fetch", base, *paths.split(":"))
    lab.cli(who, "branch", "job", base)
    return lab.cli(
        who, "record-fast", "job", base, "0", ".", operation, operation, flag, paths
    )["head"]


def move_delete(lab):
    body = b"original\n"
    case = Case(lab, {"old": body})
    a = change(lab, "a", case.base, "drop", "--delete", "old")
    b = change(lab, "b", case.base, "move", "--rename", "old:new")
    origin = (case.base, "old")
    case.expect(a, [case.base], {}, "drop")
    case.expect(b, [case.base], {"new": body}, "move", {"new": origin})
    case.compete(a, b)
    ticket = case.prompt(
        {
            "old": dispute(body, None, None, "rename"),
            "new": dispute(None, body, None, "rename"),
        },
        moves=[["old", "new"]],
    )
    assert case.evidence["old"]["key"] == case.evidence["new"]["key"]
    # Retain the move and explicitly create a copy at the vacated endpoint.
    # Equal bytes must not give that copy the moved file's identity.
    both = {"old": body, "new": body}
    case.answer(ticket, both)
    head = case.finish(both, {"new": origin}, born=["old"])
    assert lab.cli("op2", "show", b)["renames"] == [["old", "new"]]
    assert identifier(head, "old") != identifier(*origin)
    return case


def parallel_amend(lab):
    case = Case(lab, {"x": b"seed"})
    # Share one unsubmitted commit, not two independently authored lookalikes.
    original = lab.work("c", case.base, {"x": b"original"}, request="original")
    assert lab.rpc("c", "push", case.base, original, "share")["complete"]
    case.expect(original, [case.base], {"x": b"original"}, "original")
    drafts = {}
    revisions = {}
    for who in ("a", "b"):
        files = {"x": who.encode()}
        lab.rpc(who, "fetch", case.base, "x")
        draft = lab.work(who, original, files, task="draft", request="draft")
        lab.cli(who, "branch", "job", original)
        amend = ["amend", who, "--draft", draft]
        revision = lab.cli(
            who, "rewrite", "job", original, "0", "revise", *amend
        )["head"]
        case.expect(draft, [original], files, "draft")
        case.expect(revision, [case.base], files, "revise")
        drafts[who], revisions[who] = draft, revision
    case.compete(revisions["a"], revisions["b"], edits=1)
    ticket = case.prompt(
        {"x": dispute(b"original", b"b", b"a", "parallel_amend")}, base=original
    )
    resolved = {"x": b"a+b"}
    case.answer(ticket, resolved)
    case.finish(resolved)
    successors = lab.cli("op2", "successors", original)
    assert len(successors) == 2
    assert {s["new"][0] for s in successors} == set(revisions.values())
    for s in successors:
        who = s["edit"]["Amend"]["message"]
        assert s["old"] == [original] and s["new"] == [revisions[who]]
        assert s["edit"]["Amend"]["draft"] == drafts[who]
    return case


def competing_edits(lab, paths):
    case = Case(lab, {p: b"base" for p in paths})
    a_files = {p: b"a" for p in paths}
    b_files = {p: b"b" for p in paths}
    a = lab.work("a", case.base, a_files)
    b = lab.work("b", case.base, b_files)
    case.expect(a, [case.base], a_files)
    case.expect(b, [case.base], b_files)
    case.compete(a, b)
    ticket = case.prompt({p: dispute(b"base", b"b", b"a") for p in paths})
    return case, b, ticket


def recreation(lab):
    case, b, first = competing_edits(lab, ["x"])
    case.answer(first, {"x": b"obsolete"})
    gone = change(lab, "c", b, "drop", "--delete", "x")
    c = lab.save("c", "job", "recreate", {"x": b"b"})
    case.expect(gone, [b], {}, "drop")
    case.expect(c, [gone], {"x": b"b"}, "recreate", {"x": (c, "x")})
    case.publish("c", case.submit("c", b, c))
    second = case.prompt(first["paths"])
    resolved = {"x": b"fresh"}
    case.answer(second, resolved)
    case.finish(resolved, born=["x"])
    return case


def selective_reuse(lab):
    case, b, first = competing_edits(lab, ["x", "y"])
    assert case.evidence["x"]["key"] != case.evidence["y"]["key"]
    case.answer(first, {"x": b"obsolete", "y": b"chosen-y"})
    # First advance only z. Both decisions should still be usable.
    c = lab.work("c", b, {"z": b"independent"})
    files = {"x": b"b", "y": b"b", "z": b"independent"}
    ids = {"z": (c, "z")}
    case.expect(c, [b], files, ids=ids)
    case.publish("c", case.submit("c", b, c))
    case.ready()
    # C now changes just one contested input. A never resends the y answer.
    lab.rpc("c", "fetch", c, "x")
    next_c = lab.save("c", "job", "next", {"x": b"c"})
    case.expect(next_c, [c], {**files, "x": b"c"}, "next", ids)
    case.publish("c", case.submit("c", c, next_c, "next"), "next")
    second = case.prompt({"x": dispute(b"base", b"c", b"a")})
    case.answer(second, {"x": b"chosen-x"})
    case.finish({"x": b"chosen-x", "y": b"chosen-y", "z": b"independent"}, ids)
    assert case.reused_paths == 1
    return case


def run(binary, scenario):
    with Lab.open(binary) as lab:
        case = scenario(lab)
        calls = lab.calls
        counts = Counter(c["op"] for c in calls)
        assert counts["hub answer"] == len(case.tickets)
        assert counts["hub publish"] == counts["hub submit"] == counts["hub check"]
        assert counts["audit"] == counts["pull"] == 1
        assert counts["restore-all"] == len(case.history)
        elapsed = Counter()
        for call in calls:
            elapsed[call["op"]] += call["elapsed_us"]
        return {
            "case": scenario.__name__,
            "calls": counts,
            "elapsed_us_by_op": elapsed,
            "elapsed_us": calls[-1]["start_us"] + calls[-1]["elapsed_us"],
            "sent": sum(c["sent"] for c in calls if "sent" in c),
            "received": sum(c["received"] for c in calls if "received" in c),
            "tickets": len(case.tickets),
            "decision_groups": len(case.decisions),
            "paths_prompted": sum(case.prompts.values()),
            "paths_reprompted": sum(case.prompts.values()) - len(case.prompts),
            "paths_carried_at_reprompt": case.reused_paths,
            "versions_restored": len(case.history),
        }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions required; disable Python optimization")
    cases = (distinct_lines, move_delete, parallel_amend, recreation, selective_reuse)
    print(json.dumps({"cases": [run(args.binary, scenario) for scenario in cases]}))
