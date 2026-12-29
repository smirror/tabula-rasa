"""Real TLS: correct an earlier offline edit without inheriting another sender's authority."""

import argparse
import json
import os
import shutil
import time
from pathlib import Path

from p16_service import keys
from p17_flow import answer
from p19_resume import Probe, partial_copy


def exercise(lab, case):
    lab.policy["rule"]["required"] = ["check", "guard"]
    lab.configure()
    base = lab.seed(
        {"check": b"ok", "other": b"old", "guard": b"valid", "large": b"Z" * 1048576}
    )
    start = base["head"]
    lab.start()
    h = lab.hub
    foreign = case == "foreign"
    first_owner = "b" if foreign else "a"
    lab.rpc(first_owner, "fetch", start, "check", "other")
    lab.cli(first_owner, "branch", "job", start)
    # No network calls while recording the working series.
    lab.stop()
    first = lab.save(first_owner, "job", "invalid", {"check": b""})
    if foreign or case == "split":
        lab.start()
        assert lab.rpc(first_owner, "push", start, first, "part")["complete"]
        if foreign:
            lab.rpc("a", "fetch", first, "other")
            lab.cli("a", "branch", "job", first)
        lab.stop()
    second = lab.save("a", "job", "other", {"other": b"new"})
    head = (
        lab.save("a", "job", "third", {"other": b"last"})
        if case == "longer"
        else second
    )
    lab.start()
    parent = first if foreign or case == "split" else start
    assert lab.rpc("a", "push", parent, head, "series")["complete"]
    if case in ("replayed", "legacy", "restored"):
        if case != "replayed":
            lab.stop()
            partial_copy(lab, {head, first}, legacy_delivery=case == "legacy")
            assert (
                lab.scalar("hub", "SELECT count(*) FROM series_requests WHERE done=1")
                == 1
            )
            lab.start()
        # Relay the identical commits under C's valid submit grant. This
        # must not overwrite A's authenticated delivery attribution.
        replay = lab.cli(
            "a",
            "remote",
            "--addr",
            f"{lab.endpoint[0]}:{lab.endpoint[1]}",
            "--name",
            "localhost",
            *keys("c"),
            "--peer",
            "../hub.pem",
            "push",
            start,
            head,
            "relay",
            remote="push",
        )
        assert replay["complete"] and replay["blob_bytes"] == 0
        h("c", "submit", head, "copy")
        copy = h("op", "select", "hub/c/copy")["candidate"]
        h("op", "check", copy, fail=True)
        assert lab.gap is None
        assert h("c", "inspect", "copy")["scope"] == [], (case, "relay scope")
        h("c", "correct", "copy", copy, answer("check", b"wrong"), fail=True)
        assert lab.gap is None
    receipt = h("a", "submit", head, "job")
    assert receipt["adopted"] is None
    if case == "ambiguous":
        other = lab.work("b", start, {"check": b""})
        assert lab.rpc("b", "push", start, other, "send")["complete"]
        h("b", "submit", other, "job")
        pair = h("op", "prepare")["candidate"]
        h("op", "check", pair, fail=True)
        for who in "ab":
            assert h(who, "inspect", "job")["scope"] == []
            h(who, "correct", "job", pair, answer("check", b"bad"), fail=True)
            assert lab.gap is None
    candidate = h("op", "select", "hub/a/job")["candidate"]
    h("op", "check", candidate, fail=True)
    assert lab.gap is None
    assert h("op", "tip") == base and h("a", "status", "job") == receipt
    lab.restart()
    failure = h("a", "inspect", "job")
    assert failure["state"] == "failed"
    scopes = {f["candidate"]: f["scope"] for f in failure["failures"]}
    sole = scopes[candidate]
    assert sole == ([] if foreign or case == "legacy" else ["check"]), (
        case,
        "scope",
        len(scopes[candidate]),
    )
    if case == "ambiguous":
        assert scopes == {pair: [], candidate: ["check"]}
    for who, key, path in [
        ("a", candidate, "guard"),
        ("a", candidate, "other"),
        ("b", candidate, "check"),
        ("a", "e" * 64, "check"),
    ]:
        h(who, "correct", "job", key, answer(path, b"bad"), fail=True)
        assert lab.gap is None
    if case == "legacy":
        h("a", "correct", "job", candidate, answer("check", b"bad"), fail=True)
        assert lab.gap is None and h("op", "tip") == base
        assert h("a", "status", "job")["adopted"] is None
        assert h("c", "status", "copy")["adopted"] is None
        return {"case": case, "sole_scope": sole, "relay_scope": [], "adopted": False}
    if foreign:
        h("a", "correct", "job", candidate, answer("check", b"bad"), fail=True)
        assert lab.gap is None
        assert h("b", "submit", first, "job")["adopted"] is None
        candidate = h("op", "select", "hub/b/job")["candidate"]
        h("op", "check", candidate, fail=True)
        assert lab.gap is None
        assert h("b", "inspect", "job")["scope"] == ["check"]
    fixed = h(first_owner, "correct", "job", candidate, answer("check", b"fixed"))[
        "candidate"
    ]
    assert fixed != candidate
    assert h("op", "tip") == base
    proof = h("op", "check", fixed)["proof"]
    assert h("op", "tip") == base
    adopted = h("op", "publish", proof, "fixed")
    assert h("op", "publish", proof, "fixed") == adopted
    assert h(first_owner, "status", "job")["adopted"] == adopted
    final = adopted
    if foreign:
        assert h("a", "status", "job") == receipt
        final = h("op", "settle", "hub/a/job", "last")["adopted"]
    assert h("a", "status", "job") == {**receipt, "adopted": final}
    if case in ("replayed", "restored", "ambiguous"):
        # The other receipt is not implicitly published with A. Its own
        # verified adoption must retain the correction, not resurrect empty.
        name = "hub/b/job" if case == "ambiguous" else "hub/c/copy"
        assert h(name.split("/")[1], "status", name.split("/")[2])["adopted"] is None
        pending = h(name.split("/")[1], "inspect", name.split("/")[2])
        if pending["state"] == "conflict":
            assert h(
                "b",
                "answer",
                "job",
                pending["conflict"]["id"],
                answer("check", b"fixed"),
            )["accepted"]
        final = h("op", "settle", name, "last")["adopted"]
    assert lab.rpc("op2", "pull", final["head"], "audit")["complete"]
    lab.stop()
    versions = [
        ("base", start, b"ok", b"old"),
        ("first", first, b"", b"old"),
        ("second", second, b"", b"new"),
        ("final", final["head"], b"fixed", b"last" if head != second else b"new"),
    ]
    if head != second:
        versions.append(("third", head, b"", b"last"))
    for name, version, check, other in versions:
        lab.cli("op2", "audit", version)
        lab.cli("op2", "restore-all", version, name)
        out = lab.root / "op2" / name
        assert (out / "check").read_bytes() == check and (
            out / "other"
        ).read_bytes() == other
        assert (out / "guard").read_bytes() == b"valid" and (
            out / "large"
        ).read_bytes() == b"Z" * 1048576
    for who in "abc":
        assert not lab.scalar(
            who, "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)>16"
        )
    assert lab.cli("op2", "show", second)["parents"] == [first]
    assert lab.cli("op2", "show", first)["parents"] == [start]
    return {
        "case": case,
        "records": 3 if head != second else 2,
        "own_first": not foreign,
        "sole_scope": sole,
        "opaque_controls": 4,
        "corrected_by_first_owner": True,
        "same_receipt_adopted": True,
        "restored": len(versions),
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    assert __debug__
    rows = []
    for case in [
        "two",
        "longer",
        "split",
        "ambiguous",
        "replayed",
        "foreign",
        "restored",
        "legacy",
    ]:
        load = os.getloadavg()[0]
        free = shutil.disk_usage(".").free
        assert load < (os.cpu_count() or 1) and free > 10 * 2**30, (
            case,
            load,
            free // 2**30,
        )
        start = time.monotonic()
        with Probe.open(args.binary) as lab:
            row = exercise(lab, case)
        row["seconds"] = time.monotonic() - start
        assert row["seconds"] < 60
        rows.append(row)
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
