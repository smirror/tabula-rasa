"""End-to-end sparse A/B/C run and exact, owner-scoped correction after a failed combination."""

import json

from p16_service import keys, run


def answer(path, data, executable=False):
    return json.dumps(
        {path: {"data": list(data), "executable": executable}}, separators=(",", ":")
    )


def publish(lab, request, operation, prior=None):
    batch = lab.hub("op", "select", request)
    assert batch["included"] == [request] and not batch["conflicts"]
    flags = ["--prior", prior] if prior else []
    check = lab.hub("op", "check", batch["candidate"], *flags)
    return lab.hub("op2", "publish", check["proof"], operation)


def connect(lab, who, update=False):
    flags = ["--update"] if update else []
    lab.cli(
        who,
        "connect",
        "origin",
        "--addr",
        f"{lab.endpoint[0]}:{lab.endpoint[1]}",
        *keys(who),
        "--peer",
        "../hub.pem",
        *flags,
        remote="connect",
    )


def via(lab, who, *args, **options):
    label = "hub " + args[1] if args[0] == "hub" else args[0]
    return lab.cli(who, "via", "origin", *args, remote=label, **options)


def storage(lab, who):
    folder = lab.root / who
    return {
        "db_bytes": sum(p.stat().st_size for p in folder.glob("repo*") if p.is_file()),
        "body_bytes": lab.scalar(
            who, "SELECT coalesce(sum(length(data)),0) FROM objects WHERE kind='blob'"
        ),
        "nodes": lab.scalar(who, "SELECT count(*) FROM objects WHERE kind='node'"),
        "commits": lab.scalar(who, "SELECT count(*) FROM objects WHERE kind='commit'"),
    }


def exercise(lab):
    docs = {
        "index.md": b"old\n[guide](guide.md)\n",
        "guide.md": b"![plot](plot.png)\nbase\n",
        "plot.png": b"\x89PNG\r\n\x1a\nplot",
        "check": b"config=v1",
    }
    seed = lab.seed({**docs, "outside": b"independent", "large": b"q" * 1048576})
    base = seed["head"]
    lab.start()
    connect(lab, "a")

    def a(*args, **kw):
        return via(lab, "a", "hub", *args, **kw)

    def pinned(task):
        p = lab.cli("a", "pinned", "origin", task)
        assert (p["label"], p["task"], p["target"]) == ("origin", task, "main")
        return {key: p[key] for key in ["head", "generation"]}

    lab.cli("a", "pin", "origin", "edit", *docs, remote="pin")
    assert pinned("edit") == seed
    assert lab.cli("a", "tip", "edit")["head"] == base
    assert lab.scalar("a", "SELECT count(*) FROM objects WHERE kind='blob'") == 4
    assert storage(lab, "a")["body_bytes"] == sum(map(len, docs.values()))
    lab.cli("a", "audit", base, fail=True)
    lab.cli("a", "pin", "origin", "edit", "outside", fail=True)
    lab.stop()
    # No daemon, network or linked workspace while making these versions.
    index = b"A\n[guide](guide.md)\n"
    guide = b"![plot](plot.png)\nchanged\n"
    a1 = lab.save("a", "edit", "one", {"index.md": index})
    a2 = lab.save("a", "edit", "two", {"guide.md": guide})
    assert a1 != a2
    lab.start()
    connect(lab, "a", update=True)
    b = lab.work("b", base, {"index.md": b"B\n[guide](guide.md)\n"})
    c = lab.work("c", base, {"outside": b"new"})
    assert lab.rpc("b", "push", base, b, "deliver")["complete"]
    lab.hub("b", "submit", b, "job")
    first = publish(lab, "hub/b/job", "first")
    assert first["head"] == b
    assert via(lab, "a", "push", base, a2, "deliver")["complete"]
    receipt = a("submit", a2, "job")
    assert receipt["submission"]["source"] == a2
    shown = a("inspect", "job")
    assert shown["state"] == "conflict"
    conflict = shown["conflict"]
    assert (
        conflict["base"] == base and conflict["right"] == a2 and conflict["left"] == b
    )
    assert list(conflict["paths"]) == ["index.md"]
    values = conflict["paths"]["index.md"]
    assert bytes(values["base"]["data"]) == docs["index.md"]
    assert bytes(values["right"]["data"]) == index
    assert bytes(values["left"]["data"]) == b"B\n[guide](guide.md)\n"
    accepted = answer("index.md", b"B+A\n[guide](guide.md)\n")
    assert a("answer", "job", conflict["id"], accepted)["accepted"]
    assert a("status", "job")["adopted"] is None
    # C advances the generation after the owner's answer but before A's selection.
    assert lab.rpc("c", "push", base, c, "deliver")["complete"]
    lab.hub("c", "submit", c, "job")
    second = publish(lab, "hub/c/job", "second")
    assert second["generation"] == first["generation"] + 1
    resume = a("inspect", "job")
    assert resume["state"] == "ready" and resume["reused"]
    third = publish(lab, "hub/a/job", "third")
    assert a("status", "job") == {**receipt, "adopted": third}
    assert (lab.root / "a" / "index.md").read_bytes() == index
    assert (lab.root / "a" / "guide.md").read_bytes() == guide
    assert pinned("edit") == seed
    # New, explicitly scoped checkout; never refresh an existing working file.
    lab.cli("a", "pin", "origin", "next", "guide.md", remote="pin")
    assert pinned("next") == third
    last = lab.save("a", "next", "three", {"guide.md": b"next\n"})
    assert via(lab, "a", "push", third["head"], last, "deliver2")["complete"]
    a("submit", last, "follow", "--after", "hub/a/job")
    final = publish(lab, "hub/a/follow", "fourth")
    assert a("status", "follow")["adopted"] == final
    assert final["head"] == last
    sizes = {who: storage(lab, who) for who in ("a", "b", "c")}
    assert all(v["body_bytes"] < 1024 for v in sizes.values())
    # No access to hub DB/shell was needed after initial setup. Use authorized
    # explicit transfer into a fresh auditor DB after the clients are done.
    assert lab.rpc("op", "pull", final["head"], "restore")
    lab.stop()
    for head in [base, a1, a2, b, c, third["head"], last]:
        lab.cli("op", "audit", head)
    lab.cli("op", "restore-all", last, "out")
    out = lab.root / "op" / "out"
    assert (out / "index.md").read_bytes() == b"B+A\n[guide](guide.md)\n"
    assert (out / "outside").read_bytes() == b"new" and (
        out / "guide.md"
    ).read_bytes() == b"next\n"
    assert (out / "check").read_bytes() == docs["check"] and (
        out / "plot.png"
    ).read_bytes() == docs["plot.png"]
    return {
        "offline_versions": 2,
        "answers": 1,
        "reused_after_advance": 1,
        "adopted": 4,
        "audited": 7,
        "endpoints": sizes,
    }


def failed_pair(lab):
    lab.policy["rule"]["forbid_pair"] = [["x", "on"], ["y", "on"]]
    lab.configure()
    base = lab.seed({"x": b"off", "y": b"off", "check": b"ok"})["head"]
    lab.start()
    heads = {}
    for who, path in [("a", "x"), ("b", "y")]:
        h = lab.work(who, base, {path: b"on"})
        heads[who] = h
        assert lab.rpc(who, "push", base, h, "send")["complete"]
        lab.hub(who, "submit", h, "job")
        solo = lab.hub("op", "select", f"hub/{who}/job")
        lab.hub("op", "check", solo["candidate"])
    combined = lab.hub("op", "prepare")["candidate"]
    lab.hub("op", "check", combined, fail=True)
    assert lab.hub("a", "tip")["head"] == base
    report = lab.hub("a", "inspect", "job")
    assert (
        report["state"] == "failed"
        and report["scope"] == ["x"]
        and report["candidate"] == combined
    )
    lab.hub("a", "correct", "job", combined, answer("y", b"bad"), fail=True)
    fixed = lab.hub("a", "correct", "job", combined, answer("x", b"corrected"))[
        "candidate"
    ]
    assert fixed != combined
    for who in heads:
        assert lab.hub(who, "status", "job")["adopted"] is None
    proof = lab.hub("op", "check", fixed)["proof"]
    result = lab.hub("op2", "publish", proof, "corrected")
    for who, original in heads.items():
        item = lab.hub(who, "status", "job")
        assert item["adopted"] == result and item["submission"]["source"] == original
    assert lab.rpc("op", "pull", result["head"], "restore")
    lab.stop()
    lab.cli("op", "restore-all", result["head"], "out")
    root = lab.root / "op" / "out"
    assert (root / "x").read_bytes() == b"corrected" and (
        root / "y"
    ).read_bytes() == b"on"
    return {
        "individually_checked": 2,
        "failed_together": 1,
        "corrections": 1,
        "adopted": 2,
    }


if __name__ == "__main__":
    run(exercise)
