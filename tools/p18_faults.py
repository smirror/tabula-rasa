"""Managed hub: real TLS identities, in-flight revocation, commit boundaries, recovery."""

import copy
import json
import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager

from p16_service import run
from p17_flow import answer, publish


def rotate(lab):
    # New key and serial; neither the filename nor certificate subject determines ownership.
    (lab.root / "new").mkdir()
    lab.cli("new", "init")
    for args in [
        "req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout new.key -out new.csr -subj /CN=renewed",
        "x509 -req -in new.csr -CA ca.pem -CAkey ca.key -set_serial 20 -out new.pem -days 1 -extfile ext",
    ]:
        subprocess.run(
            ["openssl", *args.split()],
            cwd=lab.root,
            check=True,
            timeout=15,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    (lab.root / "new.key").chmod(0o600)
    return lab.cli("hub", "fingerprint", "../new.pem")


@contextmanager
def interrupt(lab, point, *action, kill=False):
    lab.stop()
    lab.start(gate=point)
    with ThreadPoolExecutor(1) as pool:
        blocked = pool.submit(lab.hub, *action, fail=True)
        try:
            lab.gated(point)
            assert not blocked.done()
            yield
        finally:
            if kill:
                lab.stop()
            else:
                lab.release()
        assert blocked.result(timeout=10) is None
    if kill:
        lab.start()


def exercise(lab):
    h = lab.hub
    seed = lab.seed({"x": b"old", "y": b"old", "check": b"yes"})
    base = seed["head"]
    lab.start()
    inputs = {}
    for who, path in [("a", "x"), ("b", "x"), ("c", "y")]:
        inputs[who] = lab.work(who, base, {path: who.encode()})
        assert lab.rpc(who, "push", base, inputs[who], "push")["complete"]
    grants = lab.policy["members"]
    grants["op"]["grants"] = ["read", "verify"]
    grants["op2"]["grants"] = ["read", "adopt"]
    grants["a"]["grants"] = ["read"]
    grants["c"]["grants"] = ["submit"]
    lab.configure()
    assert h("a", "tip") == seed
    h("a", "submit", inputs["a"], "req", fail=True)
    lab.rpc("a", "push", base, inputs["a"], "another", fail=True)
    h("c", "tip", fail=True)
    lab.rpc("c", "fetch", base, "x", fail=True)
    h("c", "submit", inputs["c"], "later", "--after", "hub/b/not-yet")
    h("c", "status", "later", fail=True)
    grants["c"]["grants"].append("read")
    grants["a"]["grants"].append("submit")
    lab.configure()
    assert h("c", "inspect", "later")["state"] == "waiting"
    h("b", "submit", inputs["b"], "req")
    selected = h("op", "select", "hub/b/req")["candidate"]
    h("op2", "check", selected, fail=True)
    h("b", "check", selected, fail=True)
    proof = h("op", "check", selected)["proof"]
    h("op", "publish", proof, "bad", fail=True)
    h("b", "publish", proof, "bad", fail=True)
    h("op2", "settle", "hub/b/req", "bad", fail=True)
    # Start a second check, then kill it. Previous success must stay invalid.
    with interrupt(lab, "during-check", "op", "check", selected, kill=True):
        assert h("b", "status", "req")["adopted"] is None
    h("op2", "publish", proof, "old", fail=True)
    old_rule = copy.deepcopy(lab.policy["rule"])
    with interrupt(lab, "during-check", "op", "check", selected):
        lab.policy["rule"]["absent"] = ["x"]
        lab.configure()
    h("op", "check", selected, fail=True)
    changed = h("op", "select", "hub/b/req")["candidate"]
    h("op", "check", changed, fail=True)
    assert h("b", "inspect", "req")["state"] == "failed"
    lab.policy["rule"] = old_rule
    lab.configure()
    h("op2", "publish", proof, "aba", fail=True)
    selected = h("op", "select", "hub/b/req")["candidate"]
    proof = h("op", "check", selected)["proof"]
    with interrupt(lab, "before-publish", "op2", "publish", proof, "revoked"):
        grants["b"]["grants"] = ["read"]
        lab.configure()
    assert h("op", "tip") == seed
    assert h("b", "status", "req")["adopted"] is None
    h("op", "select", "hub/b/req", fail=True)
    grants["b"]["grants"] = ["read", "submit", "answer"]
    lab.configure()
    h("op2", "publish", proof, "restored", fail=True)
    selected = h("op", "select", "hub/b/req")["candidate"]
    proof = h("op", "check", selected)["proof"]
    with interrupt(lab, "in-publish", "op2", "publish", proof, "first", kill=True):
        pass
    assert h("op", "tip") == seed and h("b", "status", "req")["adopted"] is None
    with interrupt(lab, "after-publish", "op2", "publish", proof, "first", kill=True):
        pass
    first_proof = proof
    first = h("b", "status", "req")["adopted"]
    assert first == {"head": inputs["b"], "generation": seed["generation"] + 1}
    assert h("op2", "publish", proof, "first") == first
    h("op2", "publish", proof, "another", fail=True)
    # Real SQLite crash before and after both the receipt and its ownership binding.
    for point in ["before-submit", "after-submit"]:
        with interrupt(lab, point, "a", "submit", inputs["a"], "req", kill=True):
            pass
        row = h("a", "status", "req")
        assert (row is None) == (point == "before-submit")
    assert h("a", "submit", inputs["a"], "req") == row
    assert h("b", "status", "req")["adopted"] == first
    assert row["submission"]["request"] == "hub/a/req"
    ticket = h("a", "inspect", "req")["conflict"]["id"]
    decision = answer("x", b"combined")
    h("a", "answer", "req", ticket, decision, fail=True)
    h("b", "answer", "req", ticket, decision, fail=True)
    h("c", "answer", "later", ticket, decision, fail=True)
    h("b", "status", "hub/a/req", fail=True)
    fresh = rotate(lab)
    h("new", "status", "req", fail=True)
    original = grants["a"]["leaves"][0]
    grants["a"] = {"leaves": [fresh], "grants": ["read", "submit", "answer"]}
    lab.configure()
    h("a", "status", "req", fail=True)
    h("a", "submit", inputs["a"], "req", fail=True)
    assert h("new", "status", "req") == row
    assert h("new", "submit", inputs["a"], "req") == row
    h("new", "submit", inputs["b"], "req", fail=True)
    invalid = copy.deepcopy(lab.policy)
    invalid["members"]["b"]["leaves"].append(original)
    (lab.root / "bad.json").write_text(json.dumps(invalid))
    lab.cli("hub", "hub-policy", "../bad.json", fail=True)
    assert h("new", "status", "req") == row
    ticket = h("new", "inspect", "req")["conflict"]["id"]
    for point in ["in-answer", "after-answer"]:
        with interrupt(lab, point, "new", "answer", "req", ticket, decision, kill=True):
            pass
        assert h("new", "inspect", "req")["state"] == (
            "conflict" if point == "in-answer" else "ready"
        )
    assert h("new", "answer", "req", ticket, decision)["accepted"]
    h("new", "answer", "req", ticket, answer("x", b"different"), fail=True)
    previous = h("op", "select", "hub/a/req")["candidate"]
    proof = h("op", "check", previous)["proof"]
    with interrupt(lab, "before-publish", "op2", "publish", proof, "answer-revoked"):
        grants["a"]["grants"].remove("answer")
        lab.configure()
    assert h("new", "inspect", "req")["state"] == "conflict"
    assert h("op", "tip") == first
    grants["a"]["grants"].append("answer")
    lab.configure()
    assert h("op2", "publish", proof, "answer-revoked", fail=True) is None
    # Historical replay survives a refresh but cannot authorize new work.
    assert h("op2", "publish", first_proof, "first") == first
    h("op2", "publish", first_proof, "stale-after-refresh", fail=True)
    again = h("new", "inspect", "req")
    assert again["state"] == "conflict" and again["conflict"]["id"] != ticket
    h("new", "answer", "req", ticket, decision, fail=True)
    assert h("new", "answer", "req", again["conflict"]["id"], decision)["accepted"]
    final = publish(lab, "hub/a/req", "second")
    assert final["generation"] == first["generation"] + 1
    assert h("new", "status", "req") == {**row, "adopted": final}
    assert h("c", "status", "later")["adopted"] is None
    assert h("op", "tip") == final
    lab.stop()
    lab.cli("hub", "audit", final["head"])
    lab.cli("hub", "restore-all", final["head"], "out")
    assert (lab.root / "hub" / "out" / "x").read_bytes() == b"combined"
    assert (lab.root / "hub" / "out" / "y").read_bytes() == b"old"
    assert lab.scalar("hub", "SELECT COUNT(*) FROM hub_owners") == 3
    assert (
        lab.scalar("hub", "SELECT COUNT(*) FROM submissions WHERE adopted IS NOT NULL")
        == 2
    )
    return {
        "adopted": 2,
        "pending_missing_dependency": 1,
        "rotations": 1,
        "inflight_policy_changes": 3,
        "stopped_processes": 7,
        "final_revision": lab.revision,
        "nonzero_exit_calls": sum(c.get("exit", 0) != 0 for c in lab.calls),
    }


if __name__ == "__main__":
    run(exercise)
