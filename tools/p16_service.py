#!/usr/bin/env -S python3 -B
"""Disposable loopback mTLS service. Run with a prebuilt tabula-rasa binary.

For other flows: with Lab.open(binary) as lab, seed before lab.start(), then
use lab.cli(peer, ...), lab.rpc(peer, ...) or lab.hub(peer, ...). Only the
last two unwrap Exchange. Each peer has its own work directory and store.
"""

import argparse
import json
import os
import select
import socket
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from threading import Barrier

from p12_15_flow import identifier
from p13_network import Lab as PeerLab
from p13_network import issue

LOOPBACK = "127.0.0.1"
AUTHORS = ("a", "b", "c")
OPERATORS = ("op", "op2")


def credentials(root):
    issue(root)
    # P13 already issues four client leaves. The policy, not the CN, names them.
    for old, new in [("copy", "c"), ("other", "op")]:
        for ext in ("pem", "key"):
            (root / f"{old}.{ext}").rename(root / f"{new}.{ext}")
    # One more independent operator, using P13's CA and clientAuth extensions.
    for args in [
        (
            "req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes "
            "-keyout op2.key -out leaf.csr -subj /CN=op2"
        ),
        (
            "x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -set_serial 6 "
            "-out op2.pem -days 1 -extfile ext"
        ),
    ]:
        subprocess.run(
            ["openssl", *args.split()],
            cwd=root,
            check=True,
            timeout=15,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    (root / "op2.key").chmod(0o600)


def keys(who):
    return ["--ca", "../ca.pem", "--cert", f"../{who}.pem", "--key", f"../{who}.key"]


class Lab(PeerLab):
    @classmethod
    @contextmanager
    def open(cls, binary, *, parent=None):
        parent = parent or Path.cwd() / "target/p19"
        parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=parent) as tmp:
            lab = cls(Path(tmp), Path(binary).resolve())
            try:
                yield lab
            finally:
                lab.stop()
        assert not Path(tmp).exists()

    def __init__(self, root, binary):
        self.root = root
        self.binary = binary
        self.env = {**os.environ, "TMPDIR": str(root)}
        self.server = None
        self.calls = []
        self.server_stats = []
        self.origin = time.monotonic_ns()
        credentials(root)
        members = {}
        for who in ("hub", *AUTHORS, *OPERATORS):
            (root / who).mkdir()
            self.cli(who, "init")
            if who == "hub":
                continue
            leaf = self.cli("hub", "fingerprint", f"../{who}.pem")
            assert isinstance(leaf, str) and len(leaf) == 64
            grants = ["submit", "answer"] if who in AUTHORS else ["verify", "adopt"]
            members[who] = {"leaves": [leaf], "grants": ["read", *grants]}
        self.policy = {
            "rule": {"required": ["check"], "version": "1", "environment": "default"},
            "members": members,
        }
        self.configure()

    def configure(self):
        (self.root / "policy.json").write_text(json.dumps(self.policy))
        self.revision = self.cli("hub", "hub-policy", "../policy.json")
        assert type(self.revision) is int and self.revision > 0
        return self.revision

    def seed(self, entries):
        head = self.save("hub", "work", "seed", entries)
        candidate = self.cli("hub", "propose", "main", head)
        (self.root / "rule.json").write_text(json.dumps(self.policy["rule"]))
        proof = self.cli("hub", "verify-rule", candidate, "../rule.json")["proof"]
        tip = self.cli("hub", "adopt", proof, "publish-seed")
        assert tip["head"] == head
        return tip

    def start(self, gate=None):
        assert self.server is None
        cmd = [self.binary, "--db", "repo", "serve-hub", *keys("hub")]
        start = time.monotonic_ns()
        with (self.root / "measurements").open("wb") as counters:
            self.server = subprocess.Popen(
                [*cmd, "--bind", f"{LOOPBACK}:0"],
                cwd=self.root / "hub",
                env={**self.env, **({"TABULA_HUB_GATE": gate} if gate else {})},
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=counters,
            )
        try:
            stream = self.server.stdout
            line = b""
            deadline = time.monotonic() + 10
            while b"\n" not in line:
                left = deadline - time.monotonic()
                if left <= 0 or not select.select([stream], [], [], left)[0]:
                    raise TimeoutError("serve-hub startup")
                chunk = os.read(stream.fileno(), 4096)
                assert chunk and len(line) + len(chunk) <= 4096, "invalid startup reply"
                line += chunk
            host, port = json.loads(line.splitlines()[0])["address"].split(":")
            assert host == LOOPBACK and 0 < int(port) <= 65535
            self.endpoint = (host, int(port))
            self.record("hub", "serve-hub", start)
        except BaseException:
            self.stop()
            raise

    def gated(self, point):
        stream = self.server.stdout
        assert select.select([stream], [], [], 8)[0], (
            "gate timeout (need hub-trials binary)"
        )
        assert json.loads(stream.readline()) == {"gate": point}

    def release(self):
        self.server.stdin.write(b"continue\n")
        self.server.stdin.flush()

    def stop(self):
        server = self.server
        if server is not None:
            try:
                server.kill()
                server.wait(timeout=10)
            finally:
                server.stdout.close()
                server.stdin.close()
            self.server = None
            if "TABULA_TRIAL_STATS" in self.env:
                for line in (self.root / "measurements").read_bytes().splitlines():
                    if line.startswith(b"{") and line.endswith(b"}"):
                        row = json.loads(line)
                        assert set(row) == {"op", "wall_ns", "cpu_ns", "stats", "vfs"}
                        self.server_stats.append(row)

    def restart(self):
        self.stop()
        self.start()

    def record(self, who, operation, start, **metrics):
        self.calls.append(
            {
                "who": who,
                "op": operation,
                "start_us": (start - self.origin) // 1000,
                "elapsed_us": (time.monotonic_ns() - start) // 1000,
                **metrics,
            }
        )

    def cli(self, who, *args, fail=False, timeout=30, remote=None):
        operation = remote or args[0]
        observe = getattr(self, "observe_frames", None)
        env = self.env if observe is None else {**self.env, "TABULA_TRIAL_FRAMES": "1"}
        start = time.monotonic_ns()
        try:
            p = subprocess.run(
                [self.binary, "--db", "repo", *args],
                cwd=self.root / who,
                env=env,
                check=False,  # expected failures are checked below
                capture_output=True,
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            raise TimeoutError(f"{who} {operation}") from None
        # Never include arguments, replies or stderr in measurements/errors.
        allowed = (0, 1) if fail is None else (int(fail),)
        assert p.returncode in allowed, (who, operation, p.returncode)
        result = json.loads(p.stdout) if not p.returncode and p.stdout else None
        metrics = {"exit": p.returncode}
        if "TABULA_TRIAL_STATS" in self.env:
            for line in p.stderr.splitlines():
                if line.startswith(b"{") and line.endswith(b"}"):
                    row = json.loads(line)
                    if set(row) == {"op", "wall_ns", "cpu_ns", "stats", "vfs"}:
                        metrics["meter"] = row
        if remote and not p.returncode:
            for key in ("sent", "received"):
                assert type(result[key]) is int and result[key] > 0
                metrics[key] = result[key]
            result = result["result"]
        self.record(who, operation, start, **metrics)
        if observe is not None:
            observe(who, args, remote, result, metrics, p.stderr)
        return result

    def rpc(self, who, *args, port=None, **options):
        assert self.server.poll() is None
        return self.remote_cli(who, *args, port=port, **options)

    def remote_cli(self, who, *args, port=None, **options):
        # A separate benchmark driver can invoke the same CLI without
        # inheriting the coordinator's live Popen or its descriptors.
        operation = "hub " + args[1] if args[0] == "hub" else args[0]
        address = f"{LOOPBACK}:{port or self.endpoint[1]}"
        tls = ["--name", "localhost", *keys(who), "--peer", "../hub.pem"]
        return self.cli(
            who, "remote", "--addr", address, *tls, *args, remote=operation, **options
        )

    def hub(self, who, *args, **options):
        return self.rpc(who, "hub", *args, **options)

    def work(self, who, base, entries, task="job", request="edit"):
        self.rpc(who, "fetch", base, *entries)
        self.cli(who, "branch", task, base)
        return self.save(who, task, request, entries)


def lose_first_reply(lab, head):
    # Forward opaque TLS bytes until the first receipt is durable. Even if the
    # reply arrives in one read, check *before* forwarding it, then cut both ends.
    count = "SELECT count(*) FROM submissions"
    assert lab.scalar("hub", count) == 0
    with ThreadPoolExecutor(1) as pool, socket.create_server((LOOPBACK, 0)) as relay:
        relay.settimeout(5)
        call = pool.submit(
            lab.hub,
            "a",
            "submit",
            head,
            "req",
            port=relay.getsockname()[1],
            fail=True,
            timeout=15,
        )
        client, _ = relay.accept()
        with client, socket.create_connection(lab.endpoint, timeout=5) as service:
            client.settimeout(5)
            while True:
                ready = select.select([client, service], [], [], 5)[0]
                assert ready, "relay timed out"
                src = ready[0]
                data = src.recv(65536)
                assert data, "premature EOF"
                if src is service and lab.scalar("hub", count) == 1:
                    break
                (service if src is client else client).sendall(data)
        call.result(timeout=15)


def exercise(lab):
    hub = lab.hub
    files = {
        "check": b"ok",
        "x": b"old",
        "y": b"old",
        "z": b"old",
        "large": b"Z" * 1048576,
    }
    seed = lab.seed(files)
    base = seed["head"]
    lab.start()
    assert hub("a", "tip") == seed
    heads = {}
    for who, path in [("a", "x"), ("b", "y"), ("c", "x")]:
        heads[who] = lab.work(who, base, {path: who.encode()})
        lab.cli(who, "audit", base, fail=True)
        hub(who, "submit", heads[who], "req", fail=True)
        report = lab.rpc(who, "push", base, heads[who], "deliver")
        assert report["complete"] and report["blobs"] == 1
        assert hub(who, "status", "req") is None
    assert hub("op", "prepare")["candidate"] is None
    assert hub("op", "tip") == seed

    lose_first_reply(lab, heads["a"])
    a = hub("a", "status", "req")
    assert a["adopted"] is None and a["submission"]["source"] == heads["a"]
    lab.restart()
    assert hub("a", "status", "req") == a
    assert hub("a", "submit", heads["a"], "req") == a
    assert lab.scalar("hub", "SELECT count(*) FROM submissions") == 1
    hub("a", "submit", base, "req", fail=True)
    assert hub("b", "status", "req") is None
    with socket.create_connection(lab.endpoint, timeout=5) as slow:
        slow.sendall(b"\x16")  # Incomplete TLS header, left open during a fresh write.
        b = hub("b", "submit", heads["b"], "req", timeout=5)
        assert not select.select([slow], [], [], 0)[0], "slow connection already closed"
    assert b["adopted"] is None and b["submission"]["source"] == heads["b"]
    ar, br = a["submission"]["request"], b["submission"]["request"]
    assert (ar, br) == ("hub/a/req", "hub/b/req")

    small = hub("op", "prepare", "--limit", "1")
    wide = hub("op2", "prepare", "--limit", "2")
    assert small["included"] == [ar] and wide["included"] == [ar, br]
    assert small["candidate"] != wide["candidate"]
    barrier = Barrier(2, timeout=5)

    def check(who, batch):
        barrier.wait()
        checked = hub(who, "check", batch["candidate"])
        assert not checked["reused"]
        return checked["proof"]

    with ThreadPoolExecutor(2) as pool:
        first, stale = pool.map(check, OPERATORS, (small, wide))
    checks = lab.calls[-2:]
    overlap = min(c["start_us"] + c["elapsed_us"] for c in checks) - max(
        c["start_us"] for c in checks
    )
    assert overlap > 0, "check CLI invocations did not overlap"
    assert first != stale and hub("c", "tip") == seed
    hub("a", "publish", first, "self", fail=True)
    accepted = hub("op", "publish", first, "one")
    assert accepted == {"head": heads["a"], "generation": seed["generation"] + 1}
    hub("op2", "publish", stale, "both", fail=True)
    assert hub("a", "status", "req") == {**a, "adopted": accepted}
    assert hub("b", "status", "req") == b and hub("op", "tip") == accepted
    retry = hub("op2", "retry", stale)
    assert retry["included"] == [br] and retry["candidate"] != wide["candidate"]
    fresh = hub("op2", "check", retry["candidate"], "--prior", stale)
    assert fresh["reused"] and fresh["proof"] != stale
    joined = hub("op2", "publish", fresh["proof"], "two")
    assert joined["generation"] == accepted["generation"] + 1
    assert hub("b", "status", "req") == {**b, "adopted": joined}

    # C still competes with A on x. New work on z must pass the older ticket.
    c = hub("c", "submit", heads["c"], "req")
    blocked = hub("op", "prepare")
    assert blocked["candidate"] is None and set(blocked["conflicts"]) == {"hub/c/req"}
    extra = lab.work("a", base, {"z": b"new"}, task="next", request="extra")
    assert lab.rpc("a", "push", base, extra, "more")["complete"]
    later = hub("a", "submit", extra, "more", "--after", br)
    batch = hub("op", "prepare")
    assert batch["included"] == [later["submission"]["request"]]
    proof = hub("op", "check", batch["candidate"])["proof"]
    final = hub("op", "publish", proof, "three")
    assert final["generation"] == joined["generation"] + 1
    assert hub("a", "status", "more") == {**later, "adopted": final}
    assert hub("c", "status", "req") == c and c["adopted"] is None
    pending = hub("op", "prepare")
    assert pending["candidate"] is None and set(pending["conflicts"]) == {"hub/c/req"}
    assert hub("op", "publish", first, "one") == accepted
    assert hub("a", "submit", heads["a"], "req")["adopted"] == accepted
    assert hub("b", "tip") == final
    trace = lab.rpc("op", "identity", final["head"], "x")
    assert trace["file_id"] == identifier(base, "x")
    blobs = "SELECT coalesce(sum(length(data)),0) FROM objects WHERE kind='blob'"
    sizes = {who: lab.scalar(who, blobs) for who in (*AUTHORS, *OPERATORS)}
    # The three seed paths share one body. A also authored the later edit.
    assert sizes == {"a": 7, "b": 4, "c": 4, "op": 0, "op2": 0}
    lab.stop()
    adopted = lab.scalar(
        "hub", "SELECT count(*) FROM submissions WHERE adopted IS NOT NULL"
    )
    assert adopted == 3 and lab.scalar("hub", "SELECT count(*) FROM submissions") == 4
    lab.cli("hub", "audit", final["head"])
    lab.cli("hub", "restore-all", final["head"], "out")
    restored = lab.root / "hub" / "out"
    assert {p.name: p.read_bytes() for p in restored.iterdir()} == {
        **files,
        "x": b"a",
        "y": b"b",
        "z": b"new",
    }
    return {
        "revision": lab.revision,
        "peer_blob_bytes": sizes,
        "adopted": adopted,
        "pending_conflicts": len(pending["conflicts"]),
        "publications": final["generation"] - seed["generation"],
        "check_cli_overlap_us": overlap,
        "reused": fresh["reused"],
        "lost_reply_recovered": True,
        "slow_socket_progress": True,
    }


def run(test):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions required; disable Python optimization")
    with Lab.open(args.binary) as lab:
        summary = test(lab)
        exchanges = [c for c in lab.calls if "sent" in c]
        summary.update(
            exchanges=len(exchanges),
            sent=sum(c["sent"] for c in exchanges),
            received=sum(c["received"] for c in exchanges),
        )
    print(
        json.dumps(
            {"summary": summary, "calls": lab.calls, "server_stats": lab.server_stats}
        )
    )


if __name__ == "__main__":
    run(exercise)
