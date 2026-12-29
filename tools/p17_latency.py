"""Matched owner response-to-adoption trials. P15 has no remote answer; measure local separately."""

import argparse
import hashlib
import json
import os
import resource
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from p16_service import Lab
from p17_flow import answer, publish
from p19_remeasure import guard

SEED = {"x": b"base", "check": b"config", "extra": b"Z" * 1048576}
FIXED = b"B+A"
REPLY = answer("x", FIXED)


def us():
    return time.monotonic_ns() // 1000


def remote(lab, fast):
    base = lab.seed(SEED)["head"]
    lab.start()
    for who in ["b", "a"]:
        head = lab.work(who, base, {"x": who.upper().encode()})
        assert lab.rpc(who, "push", base, head, "send")["complete"]
        lab.hub(who, "submit", head, "job")
        if who == "b":
            first = publish(lab, "hub/b/job", "first")
    start = len(lab.calls)
    before = us()
    notice = lab.hub("a", "inspect", "job")
    shown = us()
    c = notice["conflict"]
    assert notice["state"] == "conflict" and set(c["paths"]) == {"x"}
    assert [bytes(c["paths"]["x"][p]["data"]) for p in ["base", "left", "right"]] == [
        b"base",
        b"B",
        b"A",
    ]
    reply = us()
    assert lab.hub("a", "answer", "job", c["id"], REPLY)["accepted"]
    entered = us()
    if fast:
        final = lab.hub("op", "settle", "hub/a/job", "second")["adopted"]
    else:
        batch = lab.hub("op", "select", "hub/a/job")
        assert batch["reused"] == ["hub/a/job"]
        proof = lab.hub("op", "check", batch["candidate"])["proof"]
        final = lab.hub("op", "publish", proof, "second")
    adopted = us()
    status = lab.hub("a", "status", "job")
    done = us()
    calls = lab.calls[start:]
    assert final["generation"] == first["generation"] + 1 and status["adopted"] == final
    assert status["submission"]["source"] == head
    # Independent of the user and timing path. The fixture operator requests
    # only x; verify B's content and A's original after publication as well.
    for i, (version, data) in enumerate(
        [(first["head"], b"B"), (head, b"A"), (final["head"], FIXED)]
    ):
        lab.rpc("op", "fetch", version, "x")
        lab.cli("op", "branch", f"check{i}", version)
        lab.cli("op", "view", f"check{i}", f"out{i}", "x")
        assert (lab.root / "op" / f"out{i}" / "x").read_bytes() == data
    lab.stop()
    return times(calls, before, shown, reply, entered, adopted, done) | {
        "service": lab.server_stats
    }


def times(calls, before, shown, reply, entered, adopted, done):
    return {
        "calls": calls,
        "to_adopt_us": adopted - before,
        "to_result_us": done - before,
        "after_reply_us": adopted - reply,
        "presentation_us": shown - before,
        "answer_us": entered - reply,
        "fixed_replay_us": reply - shown,
        "user_wait_us": None,
        "operator_us": adopted - entered,
        "result_us": done - adopted,
        "sent": sum(c.get("sent", 0) for c in calls),
        "received": sum(c.get("received", 0) for c in calls),
        "answers": 1,
        "verified": 1,
        "adopted": 1,
    }


class Local(Lab):
    def __init__(self, root, binary):
        self.root, self.binary = root, binary
        self.calls = []
        self.origin = time.monotonic_ns()
        self.env = {**os.environ, "TMPDIR": str(root)}
        # P15 does not expose trial counters; neither local control enables them.
        self.env.pop("TABULA_TRIAL_STATS", None)
        (root / "hub").mkdir()


def local(root, binary):
    lab = Local(root, binary)

    def cli(*args):
        return lab.cli("hub", *args)

    def publish_local(candidate, request):
        checked = cli("verify", candidate, "check", "--", "/bin/test", "-s", "check")
        return cli("adopt", checked, request)

    cli("init")
    base = lab.save("hub", "work", "seed", SEED)
    publish_local(cli("propose", "main", base), "seed-adopt")
    for who in ["b", "a"]:
        cli("branch", who, base)
        head = lab.save("hub", who, who, {"x": who.upper().encode()})
        cli("submit", "main", head, who)
        if who == "b":
            first = publish_local(cli("batch", "main")["candidate"], "first")
    i = len(lab.calls)
    before = us()
    c = cli("batch", "main")["details"]["a"]
    shown = us()
    assert [bytes(c["paths"]["x"][p]["data"]) for p in ["base", "left", "right"]] == [
        b"base",
        b"B",
        b"A",
    ]
    reply = us()
    (root / "hub" / "x").write_bytes(FIXED)
    candidate = cli("resolve", c["id"], ".", "x")
    entered = us()
    final = publish_local(candidate, "second")
    adopted = us()
    status = cli("status", "main", "a")
    done = us()
    calls = lab.calls[i:]
    assert final["generation"] == first["generation"] + 1 and status["adopted"] == final
    assert status["submission"]["source"] == head
    cli("restore-all", final["head"], "check-result")
    assert (root / "hub" / "check-result" / "x").read_bytes() == FIXED
    return times(calls, before, shown, reply, entered, adopted, done)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out", type=Path)
    parser.add_argument("reps", type=int)
    parser.add_argument(
        "runs", nargs="+", help="initial=PATH fast=PATH p15=PATH local=PATH"
    )
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(exist_ok=False)
    bins = {
        name: Path(path).resolve()
        for arg in args.runs
        for name, path in [arg.split("=", 1)]
    }
    assert bins and set(bins) <= {"initial", "fast", "p15", "local"}
    meta = {
        "binaries": {
            k: hashlib.sha256(p.read_bytes()).hexdigest() for k, p in bins.items()
        },
        "commit": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True
        ).strip(),
    }
    (out / "version.json").write_text(json.dumps(meta))
    series = {k: [] for k in bins}
    for i in range(args.reps):
        names = list(bins)
        for name in names[i % len(names) :] + names[: i % len(names)]:
            start_resources = guard(out)
            t = us()
            if name in ("p15", "local"):
                with tempfile.TemporaryDirectory(dir=out) as scratch:
                    row = local(Path(scratch), bins[name])
                assert not Path(scratch).exists()
            else:
                with Lab.open(bins[name]) as lab:
                    row = remote(lab, name == "fast")
            duration = us() - t
            row.update(
                trial=i,
                fixture_us=duration,
                start_resources=start_resources,
                load=os.getloadavg(),
                peak_child_rss=resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
            )
            with (out / f"{name}.jsonl").open("a") as dest:
                print(json.dumps(row), file=dest)
            assert duration < 60_000_000
            series[name].append(row)
    result = {}
    for key, rows in series.items():
        ref = series.get({"fast": "initial", "local": "p15"}.get(key))
        report = {}
        for metric in [
            "to_adopt_us",
            "to_result_us",
            "after_reply_us",
            "operator_us",
            "answer_us",
            "presentation_us",
            "result_us",
            "sent",
            "received",
        ]:
            values = [r[metric] for r in rows]
            report[metric] = statistics.median(values)
            if len(values) > 1 and sum(values):
                report[metric + "_cv"] = statistics.stdev(values) / statistics.mean(
                    values
                )
            if ref and all(r[metric] for r in ref):
                ratios = [v / r[metric] for v, r in zip(values, ref, strict=True)]
                report[metric + "_ratio"] = statistics.median(ratios)
                report[metric + "_wins"] = sum(y < 1 for y in ratios)
        result[key] = report
        print(
            key,
            *[
                round(report.get(k, 0), 4)
                for k in (
                    "to_adopt_us",
                    "to_adopt_us_cv",
                    "to_result_us",
                    "after_reply_us",
                    "to_adopt_us_ratio",
                    "to_adopt_us_wins",
                )
            ],
        )
    (out / "report.json").write_text(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
