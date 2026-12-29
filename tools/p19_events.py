#!/usr/bin/env -S python3 -B
"""Per-receipt P19 events, synthetic loopback mTLS, one disposable Lab per case.

python3 -B tools/p19_events.py target/release/tabula-rasa

Times are relative to the Lab monotonic origin. CLI spans include startup and
TLS; edits and fixed decision replay are harness spans, not human wait. A
shared event occurs once, not once per included receipt. A conflict has no
candidate yet: next_candidate links the ticket to the first subsequent select.
Only post-publication owner status calls count as result confirmations; tip and
pending-state guards, setup, and offline restoration are outside stage spans.
"""

import argparse
import json
import os
import resource
import shutil
import signal
import subprocess
import sys
import time
from collections import Counter, defaultdict
from pathlib import Path

from p16_service import Lab
from p17_cases import dispute, file
from p17_flow import answer

COMMON = Counter(
    [
        "fetch",
        "edit",
        "record",
        "delivery",
        "submit",
        "formation",
        "verification",
        "verified_publication",
        "result_confirmation",
    ]
)
STAGES = list(COMMON) + [
    "presentation",
    "decision",
    "redecision",
    "answer",
    "reuse",
    "failure_presentation",
    "verification_rejected",
    "scope_rejected",
    "repair_edit",
    "repair",
    "reverification",
]


def resources(lab):
    free = shutil.disk_usage(lab.root).free
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    if sys.platform != "darwin":
        peak *= 1024
    rss = 0
    if lab.server:
        rss = 1024 * int(
            subprocess.check_output(
                ["ps", "-o", "rss=", "-p", str(lab.server.pid)], timeout=3
            )
        )
    size = sum(p.stat().st_size for p in (lab.root / "hub").glob("repo*"))
    assert free >= 10 * 2**30 and peak < 2 * 2**30
    assert rss < 768 * 2**20 and size < 2**30
    return {
        "free_bytes": free,
        "peak_child_bytes_to_date": peak,
        "server_rss_bytes": rss,
        "hub_bytes": size,
        "load": os.getloadavg(),
    }


class Trial:
    def __init__(self, lab, files):
        self.lab = lab
        self.marks = [resources(lab)]
        self.tokens = defaultdict(dict)
        self.events = []
        self.rows = {}
        self.receipts = {}
        self.candidates = {}
        self.proofs = {}
        files = {"check": b"ok", **files}
        self.tip = lab.seed(files)
        self.base = self.tip["head"]
        self.history = {self.base: (None, files)}
        lab.start()
        assert lab.hub("op", "tip") == self.tip
        self.marks.append(resources(lab))

    def token(self, kind, value):
        assert value
        table = self.tokens[kind]
        return table.setdefault(value, f"{kind}{len(table) + 1}")

    def log(self, stage, *keys, candidate=None, start=None, **fields):
        # Whitelist fields rather than serializing calls, replies or identifiers.
        if start is None:
            call = self.lab.calls[-1]
            start_us, elapsed_us = call["start_us"], call["elapsed_us"]
            rejected = stage in ("verification_rejected", "scope_rejected")
            assert call["exit"] == int(rejected)
            fields["outcome"] = "expected_rejection" if rejected else "success"
        else:
            start_us = (start - self.lab.origin) // 1000
            elapsed_us = (time.monotonic_ns() - start) // 1000
            fields["outcome"] = "fixed_replay"
        assert stage in STAGES and keys and elapsed_us > 0
        if self.events:
            last = self.events[-1]
            assert start_us >= last["start_us"] + last["elapsed_us"]
        event = {
            "stage": stage,
            "start_us": start_us,
            "elapsed_us": elapsed_us,
            "end_us": start_us + elapsed_us,
            "receipts": [self.token("r", k) for k in keys],
            "candidate": self.token("c", candidate) if candidate else None,
            "generation": self.tip["generation"],
            **fields,
        }
        self.events.append(event)
        return event

    def submit(self, who, role, base, changes, job="job"):
        lab = self.lab
        key = f"hub/{who}/{job}"
        assert key not in self.rows
        lab.rpc(who, "fetch", base, *changes)
        self.log("fetch", key, base=self.token("v", base))
        lab.cli(who, "branch", job, base)
        start = time.monotonic_ns()
        for path, body in changes.items():
            (lab.root / who / path).write_bytes(body)
        self.log("edit", key, start=start, paths=len(changes))
        head = lab.cli(who, "record-fast", job, base, "0", ".", job, job, *changes)[
            "head"
        ]
        self.log("record", key)
        assert head not in self.history
        self.history[head] = ([base], {**self.history[base][1], **changes})
        assert lab.rpc(who, "push", base, head, "send-" + job)["complete"]
        self.log("delivery", key)
        receipt = lab.hub(who, "submit", head, job)
        self.log("submit", key)
        assert receipt == {
            "target": "main",
            "adopted": None,
            "submission": {"source": head, "request": key, "after": []},
        }
        self.receipts[key] = receipt
        self.rows[key] = {
            "receipt": self.token("r", key),
            "owner": self.token("u", who),
            "role": role,
            "source": self.token("v", head),
        }
        return key

    def source(self, key):
        return self.receipts[key]["submission"]["source"]

    def pending(self, *keys):
        assert self.lab.hub("op", "tip") == self.tip
        for key in keys:
            _, who, job = key.split("/")
            assert self.lab.hub(who, "status", job) == self.receipts[key]

    def form(self, *keys, reused=False):
        args = ("select", keys[0]) if len(keys) == 1 else ("prepare",)
        batch = self.lab.hub("op", *args)
        assert batch["included"] == list(keys) and not batch["conflicts"]
        assert batch["reused"] == (list(keys) if reused else [])
        candidate = batch["candidate"]
        assert candidate and candidate not in self.candidates
        self.candidates[candidate] = keys
        self.log("formation", *keys, candidate=candidate, reused=reused)
        return candidate

    def verify(self, candidate, failed=None):
        keys = self.candidates[candidate]
        if failed:
            assert self.candidates[failed] == keys and failed not in self.proofs
        check = self.lab.hub("op", "check", candidate)
        proof = check["proof"]
        assert proof and proof not in self.proofs.values() and check["reused"] is False
        self.proofs[candidate] = proof
        self.log(
            "reverification" if failed else "verification",
            *keys,
            candidate=candidate,
            proof=self.token("p", proof),
            after_failure=self.token("c", failed) if failed else None,
        )

    def publish(self, candidate, fast_forward=False):
        keys = self.candidates[candidate]
        self.pending(*keys)
        proof = self.proofs[candidate]
        tip = self.lab.hub("op2", "publish", proof, f"accept-{len(self.events)}")
        assert tip["generation"] == self.tip["generation"] + 1
        head = tip["head"]
        if fast_forward:
            assert len(keys) == 1 and head == self.source(keys[0])
        else:
            assert head not in self.history
        self.log(
            "verified_publication",
            *keys,
            candidate=candidate,
            proof=self.token("p", proof),
            published=self.token("v", head),
            new_generation=tip["generation"],
        )
        self.tip = tip
        assert self.lab.hub("op", "tip") == tip
        for key in keys:
            _, who, job = key.split("/")
            status = self.lab.hub(who, "status", job)
            assert status == {**self.receipts[key], "adopted": tip}
            self.log(
                "result_confirmation",
                key,
                candidate=candidate,
                adopted=self.token("v", status["adopted"]["head"]),
            )
        self.marks.append(resources(self.lab))
        return head

    def advance(self, who, role, changes, job="job"):
        key = self.submit(who, role, self.tip["head"], changes, job)
        candidate = self.form(key)
        self.verify(candidate)
        return self.publish(candidate, fast_forward=True)

    def finish(self, extras, publications, rejections, corrected=None):
        lab = self.lab
        empty = lab.hub("op", "prepare")
        assert (
            empty["candidate"] is None
            and not empty["included"]
            and not empty["conflicts"]
        )
        assert lab.hub("op", "tip") == self.tip
        counts = Counter(e["stage"] for e in self.events)
        assert counts["verified_publication"] == publications
        assert sum(c.get("exit", 0) for c in lab.calls) == rejections
        assert counts["verification_rejected"] + counts["scope_rejected"] == rejections
        calls = Counter(c["op"] for c in lab.calls)
        assert calls["hub submit"] == len(self.rows) == counts["result_confirmation"]
        assert calls["hub publish"] == publications
        assert calls["hub check"] == (
            counts["verification"]
            + counts["verification_rejected"]
            + counts["reverification"]
        )
        assert calls["hub inspect"] == (
            counts["presentation"] + counts["failure_presentation"] + counts["reuse"]
        )
        assert calls["hub answer"] == counts["answer"]
        assert calls["hub correct"] == counts["repair"] + counts["scope_rejected"]
        for key, row in self.rows.items():
            indices = [
                i for i, e in enumerate(self.events) if row["receipt"] in e["receipts"]
            ]
            row["event_indices"] = indices
            events = [self.events[i] for i in indices]
            observed = Counter(e["stage"] for e in events)
            assert observed == COMMON + Counter(extras.get(key, {}))
            row["counts"] = {stage: observed[stage] for stage in STAGES}
            # Count actionable comparisons, not all evidence or just CLI calls.
            asked = [
                d for e in events if e["stage"] == "presentation" for d in e["choices"]
            ]
            answered = [
                d for e in events if e["stage"] == "answer" for d in e["choices"]
            ]
            assert asked == answered and len(asked) == len(set(asked))
            assert len(asked) == (3 if row["role"] == "respondent" else 0)
            row["choices_presented"] = len(asked)
            row["choices_answered"] = len(answered)
            row["unchanged_reasked"] = len(asked) - len(set(asked))
            row["verified_candidate"] = events[-1]["candidate"]
            assert events[-1]["stage"] == "result_confirmation"

        # Fresh full transfer after all measured results. Check original sources,
        # not just the final tree or the source fields on the receipts.
        final = self.tip["head"]
        assert lab.rpc("op", "pull", final, "restore")["complete"]
        lab.stop()
        lab.cli("op", "audit", final)
        if corrected:
            parents, rejected, fixed = corrected
            info = lab.cli("op", "show", final)
            assert info["operation"] == "correct"
            (previous,) = info["parents"]
            assert previous not in self.history and previous != final
            self.history[previous] = (parents, rejected)
            self.history[final] = ([previous], fixed)
        for i, (head, (parents, files)) in enumerate(self.history.items()):
            if parents:
                assert lab.cli("op", "show", head)["parents"] == parents
            directory = f"restore{i}"
            lab.cli("op", "restore-all", head, directory)
            restored = lab.root / "op" / directory
            assert {p.name: p.read_bytes() for p in restored.iterdir()} == files
        self.marks.append(resources(lab))
        return {
            "receipts": list(self.rows.values()),
            "events": self.events,
            "counts": {stage: counts[stage] for stage in STAGES},
            "versions_restored": len(self.history),
            "resources": self.marks,
        }


def failed_pair(lab):
    lab.policy["rule"]["forbid_pair"] = [["x", "on"], ["y", "on"]]
    lab.configure()
    t = Trial(lab, {"x": b"off", "y": b"off"})
    a = t.submit("a", "repair_owner", t.base, {"x": b"on"})
    t.verify(t.form(a))
    b = t.submit("b", "peer", t.base, {"y": b"on"})
    t.verify(t.form(b))
    failed = t.form(a, b)
    lab.hub("op", "check", failed, fail=True)
    t.log("verification_rejected", a, b, candidate=failed)
    t.pending(a, b)
    for key, who, path in [(a, "a", "x"), (b, "b", "y")]:
        report = lab.hub(who, "inspect", "job")
        assert report["status"] == t.receipts[key] and report["main"] == t.tip
        assert report["state"] == "failed" and report["conflict"] is None
        assert report["candidate"] == failed and report["scope"] == [path]
        assert report["failures"] == [{"candidate": failed, "scope": [path]}]
        t.log(
            "failure_presentation",
            key,
            candidate=failed,
            scope=[t.token("s", p) for p in report["scope"]],
        )
    lab.hub("a", "correct", "job", failed, answer("y", b"bad"), fail=True)
    t.log("scope_rejected", a, candidate=failed, attempted=t.token("s", "y"))
    t.pending(a, b)
    start = time.monotonic_ns()
    payload = answer("x", b"corrected")
    edit = t.log(
        "repair_edit", a, candidate=failed, start=start, edited=t.token("s", "x")
    )
    fixed = lab.hub("a", "correct", "job", failed, payload)["candidate"]
    assert fixed and fixed not in t.candidates
    t.candidates[fixed] = t.candidates[failed]
    edit["next_candidate"] = t.token("c", fixed)
    t.log("repair", a, candidate=failed, next_candidate=edit["next_candidate"])
    t.pending(a, b)
    t.verify(fixed, failed)
    t.publish(fixed)
    both = {
        "formation": 1,
        "verification_rejected": 1,
        "failure_presentation": 1,
        "reverification": 1,
    }
    extras = {a: dict(both, scope_rejected=1, repair_edit=1, repair=1), b: both}
    rejected = {"check": b"ok", "x": b"on", "y": b"on"}
    history = ([t.source(a), t.source(b)], rejected, {**rejected, "x": b"corrected"})
    return t.finish(extras, publications=1, rejections=2, corrected=history)


def respond(t, key, choices, previous=None):
    lab = t.lab
    report = lab.hub("a", "inspect", "job")
    shown = t.log("presentation", key)
    start = time.monotonic_ns()
    assert report["state"] == "conflict" and report["status"] == t.receipts[key]
    assert report["main"] == t.tip
    ticket = report["conflict"]
    assert (ticket["base"], ticket["left"], ticket["right"]) == (
        t.base,
        t.tip["head"],
        t.source(key),
    )
    evidence = report["evidence"]["paths"]
    assert set(evidence) == {"x", "y"} and evidence["x"]["key"] != evidence["y"]["key"]
    assert ticket["paths"] == {
        p: dispute(b"base", b"c" if previous else b"b", b"a") for p in choices
    }
    assert all(point["answered"] is (p not in choices) for p, point in evidence.items())
    if previous:
        old_ticket, old = previous
        assert ticket["id"] != old_ticket and set(choices) == {"x"}
        assert evidence["x"]["key"] != old["x"]["key"]
        assert evidence["y"] == {**old["y"], "answered": True}
        shown["carried"] = [t.token("d", evidence["y"]["key"])]
        shown["replaces"] = t.token("d", old["x"]["key"])
    else:
        assert set(choices) == {"x", "y"}
    details = {
        "ticket": t.token("t", ticket["id"]),
        "choices": [t.token("d", evidence[p]["key"]) for p in choices],
    }
    shown.update(details)
    payload = json.dumps(
        {p: file(body) for p, body in choices.items()}, separators=(",", ":")
    )
    replay = t.log(
        "redecision" if previous else "decision", key, start=start, **details
    )
    result = lab.hub("a", "answer", "job", ticket["id"], payload)
    assert result == {"accepted": True}
    reply = t.log("answer", key, **details)
    t.pending(key)
    candidate = t.form(key, reused=True)
    for event in (shown, replay, reply):
        event["next_candidate"] = t.token("c", candidate)
    return candidate, (ticket["id"], evidence)


def selective_reuse(lab):
    t = Trial(lab, {"x": b"base", "y": b"base"})
    t.advance("b", "competing", {"x": b"b", "y": b"b"})
    a = t.submit("a", "respondent", t.base, {"x": b"a", "y": b"a"})
    first, prior = respond(t, a, {"x": b"obsolete", "y": b"chosen-y"})
    t.advance("c", "independent", {"z": b"independent"})
    ready = lab.hub("a", "inspect", "job")
    assert ready["status"] == t.receipts[a] and ready["main"] == t.tip
    assert ready["state"] == "ready" and ready["reused"] and ready["conflict"] is None
    reuse = t.log(
        "reuse", a, carried=[t.token("d", p["key"]) for p in prior[1].values()]
    )
    carried = t.form(a, reused=True)
    reuse["next_candidate"] = t.token("c", carried)
    last = t.advance("c", "intervening", {"x": b"c"}, "next")
    final, _ = respond(t, a, {"x": b"chosen-x"}, prior)
    assert first not in t.proofs and carried not in t.proofs
    t.verify(final)
    head = t.publish(final)
    files = {"check": b"ok", "x": b"chosen-x", "y": b"chosen-y", "z": b"independent"}
    t.history[head] = ([last, t.source(a)], files)
    extra = {
        "formation": 2,
        "presentation": 2,
        "decision": 1,
        "redecision": 1,
        "answer": 2,
        "reuse": 1,
    }
    return t.finish({a: extra}, publications=4, rejections=0)


def timeout(*_):
    raise TimeoutError("trial deadline")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions required; disable Python optimization")
    signal.signal(signal.SIGALRM, timeout)
    cases = {}
    for scenario in (failed_pair, selective_reuse):
        # Lab also bounds each CLI (30 s), openssl and server startup/stop.
        signal.alarm(90)
        try:
            assert shutil.disk_usage(Path.cwd()).free >= 10 * 2**30
            with Lab.open(args.binary) as lab:
                cases[scenario.__name__] = scenario(lab)
        finally:
            signal.alarm(0)
    print(
        json.dumps(
            {
                "transport": "synthetic loopback mTLS",
                "human_wait_us": None,
                "cases": cases,
            },
            allow_nan=False,
        )
    )


if __name__ == "__main__":
    main()
