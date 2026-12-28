#!/usr/bin/env -S python3 -B
"""P19: sparse owner response at four scales and two delayed loopback trials.

Pass a prebuilt hub-trials binary. Timings cover individual CLI processes,
including mTLS, not fixture creation, harness checks or user decision time.
The relay sleeps per recv chunk, not per packet; this is NOT a WAN model.
"""

import argparse
import json
import select
import socket
import sqlite3
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

from p12_15_flow import identifier
from p16_service import LOOPBACK, Lab
from p17_flow import answer, storage

CHUNK = 8192
DELAY_MS = 5
DRAFT = 32 * 1024
CUT = DRAFT + DRAFT // 2
RESOLVED = b"B+A"


def forward(lab, listener, cut):
    """One opaque TLS connection. Count bytes actually forwarded, even on loss."""
    counts = {
        "sent": 0,
        "received": 0,
        "sent_chunks": 0,
        "received_chunks": 0,
        "cut": cut,
    }
    deadline = time.monotonic() + 12
    listener.settimeout(5)
    client, _ = listener.accept()
    with client, socket.create_connection(lab.endpoint, timeout=5) as hub:
        for sock in (client, hub):
            sock.settimeout(3)
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        while True:
            left = deadline - time.monotonic()
            if left <= 0 or not (ready := select.select([client, hub], [], [], left)[0]):
                raise TimeoutError("loopback relay")
            src = ready[0]
            dst, key = (hub, "sent") if src is client else (client, "received")
            data = src.recv(CHUNK)
            if not data:
                assert not cut, "EOF before requested interruption"
                return counts
            if cut == "submit_reply" and src is hub:
                sql = "SELECT count(*) FROM submissions WHERE request='hub/a/job'"
                if lab.scalar("hub", sql):
                    return counts  # Committed, but no receipt byte forwarded.
            if cut == "delivery" and src is client:
                data = data[: CUT - counts["sent"]]
            time.sleep(DELAY_MS / 1000)
            dst.sendall(data)
            counts[key] += len(data)
            counts[key + "_chunks"] += 1
            if cut == "delivery" and counts["sent"] == CUT:
                return counts


def relayed(lab, who, args, cut):
    with ThreadPoolExecutor(1) as pool, socket.create_server((LOOPBACK, 0)) as listener:
        call = pool.submit(
            lab.rpc,
            who,
            *args,
            port=listener.getsockname()[1],
            fail=bool(cut),
            timeout=20,
        )
        counts = forward(lab, listener, cut)
        result = call.result(timeout=20)
    if not cut:
        for key in ("sent", "received"):
            assert counts[key] == lab.calls[-1][key]
    return result, counts


def responder(lab, expected):
    # Check actual contents AND cumulative writes, including local CLI calls.
    # A later deletion or rollback cannot hide a temporary extra blob write.
    uri = f"file:{lab.root / 'a/repo'}?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        blobs = db.execute("SELECT data FROM objects WHERE kind='blob'")
        assert sorted(row[0] for row in blobs) == sorted(expected)
    written = sum(
        call["meter"]["stats"]["blob_bytes_written"]
        for call in lab.calls
        if call["who"] == "a" and call["op"] != "init"
    )
    stored = storage(lab, "a")
    assert written == stored["body_bytes"] == sum(map(len, expected))
    return {**stored, "cumulative_blob_bytes_written": written}


def exercise(lab, files, history, condition):
    lab.env["TABULA_TRIAL_STATS"] = "1"
    snapshot = {
        f"f{i:04}": f"file-{i:04}".encode().ljust(1024, b".") for i in range(files)
    }
    snapshot.update(x=b"base", check=b"ok")
    birth = lab.save("hub", "work", "birth", snapshot)
    assert "meter" in lab.calls[-1], "need a hub-trials binary"
    # Count the seed edit too. At fixed file count, vary only the history,
    # not the contents or even the message of the published snapshot.
    for i in range(1, history):
        body = f"edit-{i:04}".encode().ljust(1024, b".")
        lab.save("hub", "work", f"edit{i}", {"f0000": body})
    snapshot["f0000"] = b"last-edit".ljust(1024, b".")
    seed = lab.seed({"f0000": snapshot["f0000"]})
    base = seed["head"]
    lab.start()
    delayed = condition != "direct"
    losses = condition == "delayed_retry"
    stages = []
    expected = []

    def rpc(stage, who, *args, cut=None, added=None):
        if delayed:
            result, relay = relayed(lab, who, args, cut)
        else:
            assert cut is None
            result, relay = lab.rpc(who, *args), None
        call = lab.calls[-1]
        # A transfer's trace drops after its last write, possibly after the
        # client exits. Fence it before retrying, pairing counters or stopping.
        deadline = time.monotonic() + 5
        while (lab.root / "measurements").read_bytes().count(b"\n") <= len(stages):
            if time.monotonic() >= deadline:
                raise TimeoutError(f"hub counters: {stage}")
            time.sleep(0.005)
        if added is not None:
            expected.append(added)
        row = {
            "stage": stage,
            **call,
            "relay": relay,
            "responder": responder(lab, expected),
            "byte_source": "client_exchange",
        }
        if cut:  # Failed CLI calls have no Exchange. Do not count discarded bytes.
            row.update(
                byte_source="relay_forwarded",
                sent=relay["sent"],
                received=relay["received"],
            )
        stages.append(row)
        return result

    assert rpc("base_tip", "a", "hub", "tip") == seed
    rpc("base_fetch", "a", "fetch", base, "x", added=b"base")
    lab.cli("a", "branch", "job", base)
    a = lab.save("a", "job", "edit", {"x": b"A"})
    expected.append(b"A")

    # B's two intermediate versions force a multi-body delivery. The cut is
    # beyond one full large body but inside the next, regardless of hash order.
    rpc("peer_fetch", "b", "fetch", base, "x")
    lab.cli("b", "branch", "job", base)
    for i, body in enumerate((b"1" * DRAFT, b"2" * DRAFT, b"B")):
        b = lab.save("b", "job", f"edit{i}", {"x": body})
    push = ("b", "push", base, b, "deliver")
    cached_bytes = 0
    if losses:
        assert rpc("peer_push_cut", *push, cut="delivery") is None
        pending = "SELECT done FROM series_requests WHERE sender='hub/b'"
        assert lab.scalar("hub", pending) == 0
        lab.cli("hub", "show", b, fail=True)
        # B's one-byte final revision may precede either draft in address order.
        cached_bytes = lab.scalar(
            "hub",
            "SELECT sum(length(data)) FROM objects WHERE kind='blob' "
            f"AND length(data) IN (1,{DRAFT})",
        )
        assert cached_bytes in (DRAFT, DRAFT + 1)
        assert rpc("after_cut_tip", "a", "hub", "tip") == seed
    report = rpc("peer_push_retry" if losses else "peer_push", *push)
    assert report["complete"] and not report["replay"] and report["remaining"] == 0
    assert report["commits"] == 3
    assert report["blob_bytes"] + cached_bytes == 2 * DRAFT + 1
    assert rpc("peer_submit", "b", "hub", "submit", b, "job")["adopted"] is None
    first = rpc("peer_settle", "op", "hub", "settle", "hub/b/job", "first")["adopted"]
    assert first == {"head": b, "generation": seed["generation"] + 1}

    sent = rpc("push", "a", "push", base, a, "deliver")
    assert sent["complete"] and sent["blobs"] == sent["blob_bytes"] == 1
    submit = ("a", "hub", "submit", a, "job")
    if losses:
        assert rpc("submit_cut", *submit, cut="submit_reply") is None
        recovered = rpc("recover_status", "a", "hub", "status", "job")
    receipt = rpc("submit_retry" if losses else "submit", *submit)
    assert receipt["submission"]["source"] == a and receipt["adopted"] is None
    if losses:
        assert recovered == receipt
    notice = rpc("inspect", "a", "hub", "inspect", "job")
    assert notice["state"] == "conflict" and notice["status"] == receipt
    c = notice["conflict"]
    assert (c["base"], c["left"], c["right"]) == (base, b, a)
    assert set(c["paths"]) == set(notice["evidence"]["paths"]) == {"x"}
    values = c["paths"]["x"]
    assert [bytes(values[k]["data"]) for k in ("base", "left", "right")] == [
        b"base",
        b"B",
        b"A",
    ]
    decision = answer("x", RESOLVED)
    assert rpc("answer", "a", "hub", "answer", "job", c["id"], decision)["accepted"]
    final = rpc("settle", "op", "hub", "settle", "hub/a/job", "second")["adopted"]
    assert final["generation"] == first["generation"] + 1
    assert rpc("status", "a", "hub", "status", "job") == {**receipt, "adopted": final}
    assert rpc("latest_tip", "a", "hub", "tip") == final
    head = final["head"]
    rpc("latest_fetch", "a", "fetch", head, "x", added=RESOLVED)
    trace = rpc("identity", "a", "identity", head, "x")
    assert trace["file_id"] == identifier(birth, "x")
    lab.stop()
    for stage, meter in zip(stages, lab.server_stats, strict=True):
        assert stage["op"].split()[-1] == meter["op"]
        stage["hub"] = meter

    assert lab.cli("a", "file-id", head, "x") == trace
    lab.cli("a", "branch", "latest", head)
    lab.cli("a", "view", "latest", "out", "x")
    assert (lab.root / "a/out/x").read_bytes() == RESOLVED
    lab.cli("a", "audit", head, fail=True)  # Intentionally sparse, even now.
    stored = responder(lab, expected)
    lab.cli("hub", "audit", head)
    lab.cli("hub", "restore-all", head, "out")
    snapshot["x"] = RESOLVED
    assert {p.name: p.read_bytes() for p in (lab.root / "hub/out").iterdir()} == snapshot
    assert lab.scalar("hub", "SELECT count(*) FROM submissions") == 2
    assert lab.scalar("hub", "SELECT count(adopted) FROM submissions") == 2
    return {
        "condition": condition,
        "unrelated_files": files,
        "unrelated_edits": history,
        "delay_ms_per_forwarded_chunk": DELAY_MS if delayed else 0,
        "relay_max_chunk_bytes": CHUNK if delayed else None,
        "cached_body_bytes_after_cut": cached_bytes,
        "peer_delivery_body_bytes": report["blob_bytes"],
        "status_lookup": True,
        "identity_lookup": True,
        "latest_generation": final["generation"],
        "audited_and_restored_files": len(snapshot),
        "responder": stored,
        "stages": stages,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions required; disable Python optimization")
    cases = [(n, h, "direct") for n in (32, 1000) for h in (1, 64)]
    cases.extend([(32, 1, "delayed"), (32, 1, "delayed_retry")])
    rows = []
    for case in cases:
        with Lab.open(args.binary) as lab:
            rows.append(exercise(lab, *case))
    print(json.dumps({"transport": "same-host loopback mTLS, not WAN", "cases": rows}))


if __name__ == "__main__":
    main()
