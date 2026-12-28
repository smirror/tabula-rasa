"""Lifecycle regressions: ownership of correction, partial answers and historical replay."""

from p16_service import run
from p17_flow import answer


def exercise(lab):
    lab.policy["rule"]["forbid_pair"] = [["x", "on"], ["y", "on"]]
    lab.configure()
    base = lab.seed(
        {"check": b"config", "x": b"off", "y": b"off", "p": b"base", "q": b"base"}
    )["head"]
    lab.start()
    h = lab.hub

    def push(who, edits, task="job"):
        head = lab.work(who, base, edits, task=task, request=task)
        assert lab.rpc(who, "push", base, head, task)["complete"]
        h(who, "submit", head, task)
        return head

    a = push("a", {"x": b"on", "p": b"left", "q": b"left"})
    published = h("op", "settle", "hub/a/job", "one")
    assert not published["replay"] and published["adopted"]["head"] == a
    lab.configure()
    assert h("op", "settle", "hub/a/job", "one") == {**published, "replay": True}
    h("op", "settle", "hub/b/job", "one", fail=True)
    # The owner of a no-op duplicate of A has no authority over main's x.
    h("c", "submit", a, "duplicate")
    push("b", {"y": b"on"})
    combined = h("op", "prepare")
    assert combined["included"] == ["hub/c/duplicate", "hub/b/job"]
    candidate = combined["candidate"]
    h("op", "check", candidate, fail=True)
    assert h("c", "inspect", "duplicate")["scope"] == []
    h("c", "correct", "duplicate", candidate, answer("x", b"outside"), fail=True)
    assert h("b", "inspect", "job")["scope"] == ["y"]
    correction = h("b", "correct", "job", candidate, answer("y", b"safe"))
    proof = h("op", "check", correction["candidate"])["proof"]
    fixed = h("op", "publish", proof, "two")
    assert h("b", "status", "job")["adopted"] == fixed
    assert h("c", "status", "duplicate")["adopted"] == fixed
    push("c", {"p": b"right", "q": b"right"}, "pair")
    old = h("c", "inspect", "pair")["conflict"]
    assert set(old["paths"]) == {"p", "q"}
    choice = answer("p", b"first")
    h("c", "answer", "pair", old["id"], choice)
    assert set(h("c", "inspect", "pair")["conflict"]["paths"]) == {"q"}
    for allowed in [False, True]:
        grants = lab.policy["members"]["c"]["grants"]
        if allowed:
            grants.append("answer")
        else:
            grants.remove("answer")
        lab.configure()
        new = h("c", "inspect", "pair")["conflict"]
        assert new["id"] != old["id"] and set(new["paths"]) == {"p", "q"}
        h("c", "answer", "pair", old["id"], choice, fail=True)
    for path in ["p", "q"]:
        h("c", "answer", "pair", new["id"], answer(path, b"fresh"))
    last = h("op", "settle", "hub/c/pair", "three")["adopted"]
    assert h("c", "status", "pair")["adopted"] == last
    assert last["generation"] == fixed["generation"] + 1
    assert lab.rpc("op2", "pull", last["head"], "verify")
    lab.stop()
    lab.cli("op2", "restore-all", last["head"], "out")
    assert {p.name: p.read_bytes() for p in (lab.root / "op2" / "out").iterdir()} == {
        "check": b"config",
        "x": b"on",
        "y": b"safe",
        "p": b"fresh",
        "q": b"fresh",
    }
    return {
        "publications": 3,
        "adopted": 4,
        "replayed_after_revision": 1,
        "duplicate_scope": 0,
        "fresh_answers": 2,
    }


if __name__ == "__main__":
    run(exercise)
