"""Lose a committed mTLS settle reply, then replay on a partial hub replica."""

import argparse
import json
import select
import socket
import sqlite3
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
from unittest.mock import patch

from p16_service import LOOPBACK
from p19_remeasure import ARCHIVE, guard
from p19_resume import Probe, partial_copy

CASES = ("proof", "candidate", "both", "intact")
RECEIPT = "hub/a/job"
REQUEST = "first"
OPERATION = f"actor='hub:publication:v1' AND request='settle/hub/op/{REQUEST}'"


def lose_settle_reply(lab, expected):
    # As in p16_service.lose_first_reply, inspect only durable SQL state, never
    # TLS bytes. The operation and this receipt must agree in one snapshot.
    committed = f"""SELECT (SELECT result FROM operations WHERE {OPERATION}
        AND result=(SELECT adopted FROM submissions
                    WHERE target='main' AND request='{RECEIPT}'))"""
    assert lab.scalar("hub", f"SELECT count(*) FROM operations WHERE {OPERATION}") == 0
    # Only this call expects a transport failure, not a hub refusal. Keep the
    # normal Probe refusal checks for every subsequent negative control.
    with (
        patch.object(lab, "observe_frames", None),
        ThreadPoolExecutor(1) as pool,
        socket.create_server((LOOPBACK, 0)) as relay,
    ):
        relay.settimeout(5)
        call = pool.submit(
            lab.hub,
            "op",
            "settle",
            RECEIPT,
            REQUEST,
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
                if src is service:
                    result = lab.scalar("hub", committed)
                    if result is not None:
                        assert json.loads(result) == expected
                        break
                (service if src is client else client).sendall(data)
        call.result(timeout=15)


def committed_evidence(lab):
    assert lab.server is None
    with closing(sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)) as db:
        (payload,) = db.execute(
            f"SELECT payload FROM operations WHERE {OPERATION}"
        ).fetchone()
        assert payload.startswith("adopt:")
        proof = payload.removeprefix("adopt:")
        # Both objects must be present before constructing the partial copy.
        row = db.execute(
            """SELECT candidate FROM hub_attempts
               JOIN objects p ON p.id=proof AND p.kind='verified'
               JOIN objects c ON c.id=candidate AND c.kind='candidate'
               WHERE proof=?""",
            [proof],
        ).fetchone()
        assert row
        return proof, row[0]


def exercise(lab, case, before):
    files = {"check": b"ok", "x": b"old-x", "y": b"old-y"}
    seed = lab.seed(files)
    base = seed["head"]
    lab.start()
    h = lab.hub
    heads, receipts = {}, {}
    for who, path in [("a", "x"), ("b", "y")]:
        head = lab.work(who, base, {path: who.encode()})
        assert lab.rpc(who, "push", base, head, "work")["complete"]
        receipt = h(who, "submit", head, "job")
        assert receipt["adopted"] is None
        assert receipt["submission"]["request"] == f"hub/{who}/job"
        heads[who], receipts[who] = head, receipt
    first = {"head": heads["a"], "generation": seed["generation"] + 1}
    lose_settle_reply(lab, first)
    lab.stop()
    proof, candidate = committed_evidence(lab)
    missing = set()
    if case in ("proof", "both"):
        missing.add(proof)
    if case in ("candidate", "both"):
        missing.add(candidate)
    partial_copy(lab, missing)
    lab.start()
    replays = refused = opaque = 0

    def deny(who, receipt, request=REQUEST):
        nonlocal opaque
        h(who, "settle", receipt, request, fail=True)
        assert lab.gap is None
        opaque += 1

    def unchanged(tip):
        assert h("op2", "tip") == tip
        assert h("a", "status", "job") == {**receipts["a"], "adopted": first}
        assert h("b", "status", "job") == {
            **receipts["b"],
            "adopted": None if tip == first else tip,
        }

    def retry(tip):
        nonlocal replays, refused
        if before and missing:
            h("op", "settle", RECEIPT, REQUEST, fail=True)
            assert lab.gap is None
            refused += 1
        else:
            result = h("op", "settle", RECEIPT, REQUEST)
            assert result == {"adopted": first, "proof": proof, "replay": True}
            assert result["replay"] is True
            replays += 1
        deny("op", "hub/b/job")  # pending first, then adopted at another tip
        deny("op", "hub/a/unknown")
        deny("c", RECEIPT)
        deny("op2", RECEIPT)  # another authorized operator cannot claim the reply
        deny("op", RECEIPT, "another")
        unchanged(tip)

    retry(first)
    other = h("op2", "settle", "hub/b/job", "second")
    assert other["replay"] is False and other["proof"] != proof
    final = other["adopted"]
    assert final["generation"] == first["generation"] + 1
    lab.restart()
    retry(final)
    # The original operator's exact ledger key must not bypass current grants.
    lab.policy["members"]["op"]["grants"] = ["read"]
    lab.configure()
    deny("op", RECEIPT)
    unchanged(final)
    assert lab.rpc("op2", "pull", final["head"], "restore")["complete"]
    lab.stop()
    versions = [
        ("base", base, files),
        ("first", heads["a"], {**files, "x": b"a"}),
        ("peer", heads["b"], {**files, "y": b"b"}),
        ("final", final["head"], {**files, "x": b"a", "y": b"b"}),
    ]
    for name, version, contents in versions:
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, name)
        out = lab.root / "op2" / name
        assert {p.name: p.read_bytes() for p in out.iterdir()} == contents
    return {
        "case": case,
        "lost_replies": 1,
        "missing": len(missing),
        "replays": replays,
        "refused_replays": refused,
        "opaque_controls": opaque,
        "publications": 2,
        "restored": len(versions),
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument(
        "--case", action="append", choices=CASES, help="repeatable; default: all"
    )
    p.add_argument(
        "--before",
        action="store_true",
        help="expect pre-fix refusals only with missing evidence",
    )
    args = p.parse_args()
    assert __debug__
    ARCHIVE.mkdir(parents=True, exist_ok=True)
    rows = []
    for case in args.case or CASES:
        guard()
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = exercise(lab, case, args.before)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
