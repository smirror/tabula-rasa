"""Isolated mTLS publication waves with real clients, fixed answers and explicit censoring.

Separate W16 runs (OUT BINARY --cycles 448 plus one of):
  --continue-pending       audit the censored run, then resolve and audit again
  --diagnostic-pending 7   original pressure; compare with --diagnostic-pending 0
  --diagnostic-pending 7 --no-restarts --repeat-prepare 1

Zero omits seven competing submissions at startup, not seven publications:
the same nine edits by role are adopted, followed by identical four-edit waves.
History length matches, not receipt count, object IDs or physical layout. There
is no remote delete-pending operation. Repeats are real managed prepares (can
write candidate metadata), not read-only or cold-cache simulations. Restart
control covers the measured waves only; restore always reopens the service.
Continuation is in the same disposable trial, not a resume from a JSON file.
"""

import argparse
import hashlib
import json
import math
import multiprocessing
import os
import resource
import shutil
import sqlite3
import subprocess
import time
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor
from contextlib import closing, nullcontext
from pathlib import Path
from threading import Barrier

from p16_service import Lab
from p17_flow import answer


def clock():
    return time.monotonic_ns() // 1000


def parallel(items, fn):
    assert 1 <= len(items) <= 16
    with ThreadPoolExecutor(len(items)) as pool:
        return list(pool.map(fn, items))


def quantiles(values):
    data = sorted(values)
    if not data:
        return None
    return [data[math.ceil(q * len(data) / 100) - 1] for q in [50, 95, 100]]


def space(lab, peer):
    return sum(f.stat().st_size for f in (lab.root / peer).glob("repo*") if f.is_file())


def inventory(lab):
    path = lab.root / "hub" / "repo"
    with closing(sqlite3.connect(f"file:{path}?mode=ro", uri=True)) as db:
        return {
            k: [n, b]
            for k, n, b in db.execute(
                "SELECT kind,count(*),sum(length(data)) FROM objects GROUP BY kind"
            )
        }


def diff(last, first):
    return {
        k: [x - y for x, y in zip(v, first.get(k, [0, 0]), strict=True)]
        for k, v in last.items()
        if v != first.get(k)
    }


def load(lab, start):
    free = shutil.disk_usage(lab.root).free
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    assert free > 10 * 2**30 and usage.ru_maxrss < 2 * 2**30
    server_rss = (
        int(
            subprocess.check_output(
                ["ps", "-o", "rss=", "-p", str(lab.server.pid)], text=True
            ).strip()
        )
        * 1024
        if lab.server
        else 0
    )
    assert server_rss < 768 * 2**20
    return {
        "server_rss": server_rss,
        "elapsed_us": clock() - start,
        "free": free,
        "hub_bytes": space(lab, "hub"),
        "peak_child_rss": usage.ru_maxrss,
        "load": os.getloadavg(),
    }


def add_members(lab, width):
    users = ["a", "b", "c"][:width]
    for i in range(len(users), width):
        name = f"p{i:02}"
        users.append(name)
        for args in [
            f"req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout {name}.key -out leaf.csr -subj /CN={name}",
            f"x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -set_serial {i + 20} -out {name}.pem -days 1 -extfile ext",
        ]:
            subprocess.run(
                ["openssl", *args.split()],
                check=True,
                cwd=lab.root,
                timeout=15,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        (lab.root / f"{name}.key").chmod(0o600)
        (lab.root / name).mkdir()
        lab.cli(name, "init")
        pin = lab.cli("hub", "fingerprint", f"../{name}.pem")
        lab.policy["members"][name] = {
            "leaves": [pin],
            "grants": ["read", "submit", "answer"],
        }
    lab.configure()
    return users


class DetailLab(Lab):
    """Keep P16 process cleanup but accept the opt-in extended server meter."""

    def stop(self):
        if self.server is None:
            return
        # P16's reader requires exactly the original five keys. Disable just
        # that reader after launch; the child already has its own environment.
        stats = self.env.pop("TABULA_TRIAL_STATS")
        try:
            super().stop()
        finally:
            self.env["TABULA_TRIAL_STATS"] = stats
        with (self.root / "measurements").open("rb") as stream:
            for line in stream:
                if line.startswith(b"{") and line.rstrip().endswith(b"}"):
                    row = json.loads(line)
                    assert row.keys() - {"prepare_detail"} == {
                        "op",
                        "wall_ns",
                        "cpu_ns",
                        "stats",
                        "vfs",
                    }
                    self.server_stats.append(row)


class SubmitClient(Lab):
    """Only launch the existing CLI. Never create stores or inherit a server."""

    def __init__(self, root, binary, origin, endpoint):
        self.root, self.binary = root, binary
        self.origin, self.endpoint = origin, endpoint
        self.env = {**os.environ, "TMPDIR": str(root)}
        self.calls = []


def init_launcher(gate):
    global launch_gate
    launch_gate = gate


def launch_submit(task):
    config, row = task
    client = SubmitClient(*config)
    # No interpreter startup or coordinator IPC inside the request interval.
    # Each launcher records its own real times, not the barrier release time.
    launch_gate.wait()
    start = clock()
    receipt = client.remote_cli(row["who"], "hub", "submit", row["source"], row["job"])
    accepted = clock()
    assert receipt["adopted"] is None and receipt["submission"]["request"] == row["key"]
    assert receipt["submission"]["source"] == row["source"]
    (call,) = client.calls
    rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    assert rss < 2 * 2**30
    return (
        row["key"],
        start,
        accepted,
        call,
        rss,
        resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
    )


def check_overlap(inputs):
    starts = [r["start_submit"] for r in inputs]
    overlap = min(r["accepted"] for r in inputs) - max(starts)
    skew = max(starts) - min(starts)
    if len(inputs) > 1 and overlap <= 0:
        raise AssertionError(
            f"submission intervals do not overlap: {overlap=} us {skew=} us"
        )
    return overlap, skew


def wave(lab, peers, base, number, hot, expected, launchers=None, *, repeats=0):
    name = f"job-{number}"

    def stage(who):
        shared = who in hot
        path = "shared" if shared else f"file-{who}"
        body = f"{who}-{number}"
        row = {
            "who": who,
            "job": name,
            "key": f"hub/{who}/{name}",
            "kind": "contended" if shared else "independent",
            "phase": number,
            "path": path,
            "body": body,
            "start": clock(),
            "answers": 0,
            "presentations": 0,
            "checks": 0,
            "edits": 1,
        }
        lab.rpc(who, "fetch", base, path)
        row["fetch_end"] = clock()
        lab.cli(who, "branch", name, base)
        row["record_start"] = clock()
        head = lab.save(who, name, name, {path: body.encode()})
        row["recorded"] = clock()
        assert lab.rpc(who, "push", base, head, name)["complete"]
        row["delivered"] = clock()
        row["source"] = head
        return row

    inputs = parallel(peers, stage)
    before = inventory(lab)
    gate = Barrier(len(inputs), timeout=20)

    def submit(r):
        gate.wait()
        r["start_submit"] = clock()
        receipt = lab.hub(r["who"], "submit", r["source"], name)
        r["accepted"] = clock()
        assert (
            receipt["adopted"] is None and receipt["submission"]["request"] == r["key"]
        )

    cli_overlap = None
    if launchers is None:
        parallel(inputs, submit)
    else:
        assert lab.server.poll() is None and len(inputs) == 16
        config = (lab.root, lab.binary, lab.origin, lab.endpoint)
        results = launchers.map(launch_submit, ((config, r) for r in inputs))
        calls = []
        for row, result in zip(inputs, results, strict=True):
            key, start, accepted, call, rss, launcher_rss = result
            assert key == row["key"] and call["who"] == row["who"]
            row.update(
                start_submit=start,
                accepted=accepted,
                submit_rss=rss,
                launcher_rss=launcher_rss,
            )
            calls.append(call)
        assert sum(row["launcher_rss"] for row in inputs) < 2 * 2**30
        # Also require overlap inside Lab.cli, excluding launcher setup,
        # worker IPC, and receipt validation. Never delay an early finish.
        assert all(c["op"] == "hub submit" and c["exit"] == 0 for c in calls)
        cli_overlap = min(c["start_us"] + c["elapsed_us"] for c in calls) - max(
            c["start_us"] for c in calls
        )
        if cli_overlap <= 0:
            raise AssertionError(f"CLI submissions do not overlap: {cli_overlap=} us")
        lab.calls.extend(sorted(calls, key=lambda c: c["start_us"] + c["elapsed_us"]))
    first = min(r["start_submit"] for r in inputs)
    overlap, skew = check_overlap(inputs)
    pack = lab.hub("op", "prepare")
    formed = clock()
    if repeats:
        for _ in range(repeats):
            assert lab.hub("op", "prepare") == pack
        assert lab.hub("op", "tip")["head"] == base
    taken = [r for r in inputs if r["key"] in pack["included"]]
    held = [r for r in inputs if r["key"] not in pack["included"]]
    assert len(taken) == len(pack["included"]) == len(peers) - max(0, len(hot) - 1)
    assert all(r["kind"] == "contended" and r["key"] in pack["conflicts"] for r in held)
    proof = lab.hub("op", "check", pack["candidate"])["proof"]
    checked = clock()
    tip = lab.hub("op", "publish", proof, name)
    published = clock()
    for r in inputs:
        r.update(first_formed=formed, first_checked=checked, first_result=published)
    for r in taken:
        r.update(adopted=published, proof=proof, verification_window=[formed, checked])
        expected[r["path"]] = r["body"].encode()

    def confirm(r):
        st = lab.hub(r["who"], "status", name)
        r["first_confirmed"] = clock()
        assert st["submission"]["source"] == r["source"]
        if r in taken:
            assert st["adopted"] == tip
            r["confirmed"] = r["first_confirmed"]
            r["published_head"] = tip["head"]
        else:
            assert st["adopted"] is None

    parallel(inputs, confirm)
    return (
        tip,
        inputs,
        held,
        {
            "accepted": len(inputs),
            "initially_published": len(taken),
            "submit_overlap_us": overlap,
            "submit_start_skew_us": skew,
            "submit_cli_overlap_us": cli_overlap,
            "launch": "spawn" if launchers is not None else "thread",
            "first_commit_us": published - first,
            "created": diff(inventory(lab), before),
        },
    )


def finish(lab, pending, expected, tip, fast):
    order = []
    # The answer is the sorted union of every already accepted token plus
    # exactly this request's token. It cannot drop, duplicate or skip a choice.
    for i, r in enumerate(sorted(pending, key=lambda x: x["accepted"])):
        who, job = r["who"], r["job"]
        r["inspect"] = clock()
        notice = lab.hub(who, "inspect", job)
        r["shown"] = clock()
        c = notice["conflict"]
        assert list(c["paths"]) == ["shared"] and c["right"] == r["source"]
        values = c["paths"]["shared"]
        assert bytes(values["base"]["data"]) == b"base"
        assert bytes(values["left"]["data"]) == expected["shared"]
        assert bytes(values["right"]["data"]).decode() == r["body"]
        choices = expected["shared"].decode().split("+")
        assert r["body"] not in choices
        merged = "+".join(sorted([*choices, r["body"]])).encode()
        reply = answer("shared", merged)
        r["reply"] = clock()
        assert lab.hub(who, "answer", job, c["id"], reply)["accepted"]
        r["answered"] = clock()
        if fast:
            settlement = lab.hub("op", "settle", r["key"], f"answer-{i}")
            assert not settlement["replay"]
            new, proof = settlement["adopted"], settlement["proof"]
        else:
            b = lab.hub("op", "select", r["key"])
            assert b["included"] == b["reused"] == [r["key"]]
            proof = lab.hub("op", "check", b["candidate"])["proof"]
            new = lab.hub("op", "publish", proof, f"answer-{i}")
        r.update(adopted=clock(), answers=1, presentations=1, proof=proof)
        r["verification_window"] = [r["answered"], r["adopted"]]
        assert new["generation"] == tip["generation"] + 1
        st = lab.hub(who, "status", job)
        r["confirmed"] = clock()
        assert st["adopted"] == new and st["submission"]["source"] == r["source"]
        r["published_head"] = new["head"]
        expected["shared"] = merged
        tip = new
        order.append(who)
    return tip, order


def summary(rows, deadline, first, observed):
    result = {}
    for group in ["all", "independent", "contended", "answer"]:
        selected = [
            r
            for r in rows
            if group in ("all", r["kind"])
            or (
                group == "answer"
                and r["kind"] == "contended"
                and r.get("adopted") != r["first_result"]
            )
        ]
        done = [r for r in selected if "adopted" in r]
        waiting = [r for r in selected if "adopted" not in r]
        result[group] = {
            "submitted": len(selected),
            "adopted": len(done),
            "within_deadline": sum(
                r["adopted"] - r["start_submit"] <= deadline for r in done
            ),
            "pending": len(waiting),
            "successful_us": quantiles(r["adopted"] - r["start_submit"] for r in done),
            "from_record_us": quantiles(r["adopted"] - r["record_start"] for r in done),
            "reply_to_adopt_us": quantiles(
                r["adopted"] - r["reply"] for r in done if "reply" in r
            ),
            "p95_all_us": None
            if waiting or not done
            else quantiles(r["adopted"] - r["start_submit"] for r in done)[1],
            "pending_max_us": max(
                (observed - r["accepted"] for r in waiting), default=0
            ),
        }
    elapsed = max(r.get("adopted", 0) for r in rows) - first
    result["rate"] = result["all"]["adopted"] * 1e6 / elapsed
    result["elapsed_us"] = elapsed
    return result


def drive(
    lab,
    width,
    cycles,
    fast,
    deadline,
    launchers=None,
    *,
    diagnostic_pending=None,
    no_restarts=False,
    repeat_prepare=0,
    continue_pending=False,
):
    start = clock()
    users = add_members(lab, width)
    hot = users[: width // 2]
    expected = {
        "check": b"ok",
        "shared": b"base",
        "untouched": b"Z" * 1048576,
        **{f"file-{u}": b"old" for u in users},
    }
    initial = lab.seed(expected)
    lab.start()
    original = inventory(lab)
    marks = [load(lab, start)]
    sizes = {}

    def measure_space():
        for who in users:
            sizes[who] = max(sizes.get(who, 0), space(lab, who))

    opening, contenders = users, hot
    if diagnostic_pending == 0:
        contenders = hot[:1]
        opening = contenders + users[len(hot) :]
    tip, entries, waiting, counts = wave(
        lab, opening, initial["head"], 0, contenders, expected, launchers
    )
    first = min(r["start_submit"] for r in entries)
    waves = [counts]
    measure_space()
    marks.append(load(lab, start))
    restarts = 0
    if not cycles:
        tip, order = finish(lab, waiting, expected, tip, fast)
        assert len(order) == len(waiting)
        assert (
            sorted(expected["shared"].decode().split("+"))
            == sorted(f"{u}-0" for u in hot)
            if hot
            else expected["shared"] == b"base"
        )
    else:
        assert len(waiting) == (7 if diagnostic_pending is None else diagnostic_pending)
        probes = {1, (cycles + 1) // 2, cycles} if repeat_prepare else set()
        independent = users[len(hot) :]
        for n in range(1, cycles + 1):
            if not no_restarts and n % 16 == 0:
                lab.restart()
                restarts += 1
                assert lab.hub("op", "tip") == tip
            subset = independent[4 * (n % 2) : 4 * (n % 2) + 4]
            repeats = repeat_prepare if n in probes else 0
            nxt, r, blocked, stats = wave(
                lab, subset, tip["head"], n, [], expected, repeats=repeats
            )
            if diagnostic_pending is not None:
                stats["prepare_calls"] = 1 + repeats
                stats["base_generation"] = tip["generation"]
            assert not blocked and nxt["generation"] == tip["generation"] + 1
            tip = nxt
            entries.extend(r)
            waves.append(stats)
            marks.append(load(lab, start))
            measure_space()
            assert (
                marks[-1]["elapsed_us"] < 600_000_000 and marks[-1]["hub_bytes"] < 2**30
            )
        for r in waiting:
            receipt = lab.hub(r["who"], "status", r["job"])
            assert receipt["adopted"] is None
            assert receipt["submission"]["request"] == r["key"]
            assert receipt["submission"]["source"] == r["source"]
            r["reason"] = "awaiting answer"
    end = clock()
    measure_space()
    after = inventory(lab)
    metrics = summary(entries, deadline, first, end)
    for who in users:
        assert (
            lab.scalar(
                who,
                "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>8192",
            )
            == 0
        )
    # Capture the metric boundary before a separate, explicitly full audit.
    calls = lab.calls[:]
    lab.stop()
    meters = lab.server_stats[:]
    # Audit annotates rows and strips object IDs. Keep the live receipts only
    # for the opt-in continuation; never turn a censored row into a success.
    rows = [r.copy() for r in entries] if continue_pending else entries
    pending_controls = audit_restore(lab, rows, expected, tip)
    marks.append(load(lab, start))
    data = {
        "width": width,
        "cycles": cycles,
        "strategy": "fast" if fast else "initial",
        "restarts": restarts,
        "summary": metrics,
        "waves": waves,
        "rows": rows,
        "calls": calls,
        "server": meters,
        "marks": marks,
        "peer_peak": sizes,
        "growth": diff(after, original),
        "full_restore": True,
        "pending_controls": pending_controls,
    }
    if diagnostic_pending is not None:
        if meters:
            assert sum(m["op"] == "prepare" for m in meters) == (
                1 + cycles + len(probes) * repeat_prepare
            )
        data["diagnostic"] = {
            "pending": diagnostic_pending,
            "restart_interval": 0 if no_restarts else 16,
            "repeat_prepare": repeat_prepare,
            "probe_waves": sorted(probes),
        }
    if continue_pending:
        data["continuation"] = continue_hold(
            lab, entries, waiting, expected, tip, fast, deadline, first, start, hot
        )
    return data


def continue_hold(
    lab, entries, waiting, expected, tip, fast, deadline, first, start, hot
):
    # The first audit pulled into op2. Require a fresh store for the second
    # pull so even an old, now unreachable source cannot pass by being cached.
    (lab.root / "op2").rename(lab.root / "before-answer")
    (lab.root / "op2").mkdir()
    lab.cli("op2", "init")
    call_start, meter_start = len(lab.calls), len(lab.server_stats)
    lab.start()
    assert lab.hub("op", "tip") == tip
    originals = {r["key"]: r["source"] for r in waiting}
    assert len(originals) == 7
    for r in waiting:
        del r["reason"]
    final, order = finish(lab, waiting, expected, tip, fast)
    assert final["generation"] == tip["generation"] + 7
    assert expected["shared"].decode().split("+") == sorted(f"{u}-0" for u in hot)
    metrics = summary(entries, deadline, first, clock())
    assert metrics["all"]["adopted"] == len(entries)
    mark = load(lab, start)
    assert mark["elapsed_us"] < 600_000_000 and mark["hub_bytes"] < 2**30
    lab.restart()
    for i, r in enumerate(sorted(waiting, key=lambda row: row["accepted"]), 1):
        st = lab.hub(r["who"], "status", r["job"])
        assert st["submission"]["request"] == r["key"]
        assert st["submission"]["source"] == originals[r["key"]]
        assert st["adopted"]["head"] == r["published_head"]
        assert st["adopted"]["generation"] == tip["generation"] + i
    lab.stop()
    calls, meters = lab.calls[call_start:], lab.server_stats[meter_start:]
    audit_restore(lab, entries, expected, final)
    restored = load(lab, start)
    assert restored["elapsed_us"] < 600_000_000 and restored["hub_bytes"] < 2**30
    return {
        "summary": metrics,
        "rows": waiting,
        "order": order,
        "calls": calls,
        "server": meters,
        "marks": [mark, restored],
        "original_receipts_confirmed": len(originals),
        "full_restore": True,
    }


def audit_restore(lab, entries, expected, tip):
    # Join actual attempts (including superseded or failed checks) to all
    # included receipts. A deferred conflict is not in the first candidate.
    by_key = {r["key"]: r for r in entries}
    links = {}
    groups = {}
    with closing(sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)) as db:
        for ident, raw, count in db.execute(
            "SELECT id,data,attempt FROM check_attempts JOIN objects ON candidate=id WHERE kind='candidate'"
        ):
            candidate = json.loads(raw)
            for sub in candidate.get("submissions", []):
                r = by_key[sub["request"]]
                assert r["source"] == sub["source"]
                r["checks"] += count
                links[ident, sub["request"]] = candidate["head"]
        for r in entries:
            r["rechecks"] = max(0, r["checks"] - 1)
            assert r["checks"] == int("adopted" in r)
            if "proof" in r:
                (raw,) = db.execute(
                    "SELECT data FROM objects WHERE kind='verified' AND id=?",
                    [r.pop("proof")],
                ).fetchone()
                check = json.loads(raw)
                assert check["attempt"] == 1 and links[
                    check["candidate"], r["key"]
                ] == r.pop("published_head")
                r["candidate_group"] = groups.setdefault(
                    check["candidate"], len(groups) + 1
                )
    lab.start()
    assert lab.hub("op", "tip") == tip
    # After closing the measurement, read both choices as the original
    # submitter. Do not fold this extra work into the 449 prepare calls or
    # count these censored requests as resolved. Retain no bodies in logs.
    pending_controls = []
    for r in entries:
        if "adopted" in r:
            continue
        notice = lab.hub(r["who"], "inspect", r["job"])
        assert notice["state"] == "conflict" and notice["main"] == tip
        assert notice["status"]["submission"]["request"] == r["key"]
        assert notice["status"]["submission"]["source"] == r["source"]
        c = notice["conflict"]
        assert list(c["paths"]) == ["shared"] and c["right"] == r["source"]
        sides = c["paths"]["shared"]
        assert bytes(sides["base"]["data"]) == b"base"
        assert bytes(sides["left"]["data"]) == expected["shared"]
        assert bytes(sides["right"]["data"]) == r["body"].encode()
        assert expected["shared"] != r["body"].encode()
        pending_controls.append(r["key"])
    assert lab.rpc("op2", "pull", tip["head"], "full")["complete"]
    lab.stop()
    lab.cli("op2", "audit", tip["head"])
    lab.cli("op2", "restore-all", tip["head"], "restored")
    assert {
        f.name: f.read_bytes() for f in (lab.root / "op2" / "restored").iterdir()
    } == expected
    # All old submissions referenced by their original IDs; no client content in logs.
    with closing(sqlite3.connect(f"file:{lab.root}/op2/repo?mode=ro", uri=True)) as db:
        for r in entries:
            exists = db.execute(
                "SELECT 1 FROM objects WHERE id=? AND kind='commit'", [r.pop("source")]
            ).fetchone()
            assert bool(exists) == ("adopted" in r)
    return pending_controls


def main():
    p = argparse.ArgumentParser()
    p.add_argument("out", type=Path)
    p.add_argument("binary", type=Path)
    p.add_argument("--width", type=int, choices=[1, 4, 16], default=16)
    p.add_argument("--cycles", type=int, default=0)
    p.add_argument("--initial", action="store_true")
    p.add_argument(
        "--isolated-submit",
        action="store_true",
        help="one independent CLI launcher per W16 submitter (single wave)",
    )
    modes = p.add_mutually_exclusive_group()
    modes.add_argument(
        "--continue-pending",
        action="store_true",
        help="after the censored audit, answer all seven and audit again",
    )
    modes.add_argument(
        "--diagnostic-pending",
        type=int,
        choices=[0, 7],
        help="separate long-run control (0 starts with nine submissions)",
    )
    p.add_argument("--no-restarts", action="store_true", help="diagnostics only")
    p.add_argument(
        "--repeat-prepare",
        type=int,
        choices=range(4),
        default=0,
        help="extra prepares before check on first/middle/last follow-up (diagnostics only)",
    )
    p.add_argument("--deadline-ms", type=int, default=1100)
    p.add_argument("--trial-parent", type=Path, help="parent-owned scratch directory")
    args = p.parse_args()
    if (args.continue_pending or args.diagnostic_pending is not None) and (
        args.width != 16 or not 1 <= args.cycles <= 448
    ):
        p.error("hold modes require W16 and --cycles 1..448 (448 for full runs)")
    if (args.no_restarts or args.repeat_prepare) and args.diagnostic_pending is None:
        p.error("restart and repeat controls require --diagnostic-pending")
    assert __debug__ and (
        not args.cycles or (args.width == 16 and 1 <= args.cycles <= 448)
    )
    os.environ["TABULA_TRIAL_STATS"] = "1"
    assert not args.out.exists()
    pool = nullcontext()
    if args.isolated_submit:
        if args.width != 16 or args.cycles:
            p.error("--isolated-submit requires a single W16 wave")
        ctx = multiprocessing.get_context("spawn")
        pool = ProcessPoolExecutor(
            16,
            mp_context=ctx,
            initializer=init_launcher,
            initargs=(ctx.Barrier(16, timeout=20),),
        )
    driver = DetailLab if os.getenv("TABULA_PREPARE_DETAIL") == "1" else Lab
    with driver.open(args.binary, parent=args.trial_parent) as lab, pool as launchers:
        data = drive(
            lab,
            args.width,
            args.cycles,
            not args.initial,
            args.deadline_ms * 1000,
            launchers,
            diagnostic_pending=args.diagnostic_pending,
            no_restarts=args.no_restarts,
            repeat_prepare=args.repeat_prepare,
            continue_pending=args.continue_pending,
        )
    data["sha256"] = hashlib.sha256(args.binary.read_bytes()).hexdigest()
    data["deadline_ms"] = args.deadline_ms
    data["commit"] = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], text=True
    ).strip()
    with args.out.open("x") as dest:
        json.dump(data, dest)
    print(args.out.name, data["summary"]["all"], round(data["summary"]["rate"], 2))


if __name__ == "__main__":
    main()
