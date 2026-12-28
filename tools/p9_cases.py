"""Secondary CLI comparisons on three-path stores, not the primary time gate."""
import argparse
import json
import signal
import tempfile
from pathlib import Path
from time import perf_counter_ns as clock

from p9_conflict import CLI, OUT, sync, terminate
from p9_replay import objects

SCENARIOS = ("advance", "rename_delete", "amend", "combination")


def edit(cli, db, task, key, changes, *flags):
    root = cli.root / key
    root.mkdir()
    for path, text in changes.items():
        (root / path).write_text(text)
    plan = cli(db, "check", task, key, *changes, *flags)
    (cli.root / "plan").write_text(json.dumps(plan))
    return cli(db, "record", "plan", key, key, key)["head"]


def verify(cli, candidate, expected):
    script = 'test "$(cat usage)" -le "$(cat limit)"' if "usage" in expected else "true"
    for path, text in expected.items():
        script += f' && test "$(cat {path})" = {text}'
    return cli("hub", "verify", candidate, *expected, "--", "/bin/sh", "-ec", script)


def prepare(cli, scenario):
    cli("hub", "init")
    parent = edit(cli, "hub", "work", "seed", {"private": "untouched"})
    initial = {"usage": "2", "limit": "9"} if scenario in ("advance", "combination") else {"x": "old"}
    base = edit(cli, "hub", "work", "original", initial)
    for dev in ("A", "B"):
        cli(dev, "init")
        if scenario == "amend":
            cli(dev, "fetch-paths", "hub", parent, "x")
        cli(dev, "fetch-paths", "hub", base, *initial)
        cli(dev, "branch", "job", base)
    if scenario == "amend":
        versions = []
        for dev in ("A", "B"):
            cli(dev, "branch", "draft", base)
            draft = edit(cli, dev, "draft", f"draft-{dev.lower()}", {"x": dev})
            versions.append(cli(dev, "rewrite", "job", base, "0", f"amend-{dev.lower()}", "amend", dev, "--draft", draft)["head"])
        a, b = versions
        return parent, base, a, b, {"x": "B"}, {"x": "BA"}
    if scenario == "rename_delete":
        a = edit(cli, "A", "job", "drop", {}, "--delete", "x")
        b = edit(cli, "B", "job", "move", {}, "--rename", "x:y")
        return base, base, a, b, {"y": "old"}, {"y": "retained"}
    amount = "7" if scenario == "combination" else "3"
    a = edit(cli, "A", "job", "use", {"usage": amount})
    b = edit(cli, "B", "job", "cap", {"limit": "4"})
    return base, base, a, b, {"limit": "4", "usage": "2"}, {"limit": "4", "usage": "3"}


def trial(cli, api, scenario):
    boundary, base, a, b, prior, expected = prepare(cli, scenario)
    initial = {db: objects(cli.root, db) for db in ("A", "B")}
    assert all(("blob", b"untouched") not in store.values() for store in initial.values())

    def receive(dev, source):
        if api == "p8":
            fill = sync(cli, dev, "hub", base, "fill")
            sync(cli, "hub", dev, source, f"receive-{dev.lower()}")
            return fill["payload_bytes"]
        report = cli("hub", "sync-since", dev, boundary, source, f"receive-{dev.lower()}")
        assert report["complete"]
        return 0

    receive("B", b)
    cli("hub", "submit", "main", b, "b")
    accepted = cli("hub", "batch", "main")["candidate"]
    assert cli("hub", "adopt", verify(cli, accepted, prior), "first")["head"] == b
    cli.calls.clear()
    start = clock()
    additional = receive("A", a)
    submit = clock()
    cli("hub", "submit", "main", a, "a")
    batch = cli("hub", "batch", "main")
    candidate = batch["candidate"]
    if scenario == "combination":
        assert candidate
        try:
            verify(cli, candidate, {"limit": "4", "usage": "7"})
        except RuntimeError as exc:
            assert "verification failed" in str(exc), str(exc)
        else:
            raise AssertionError("invalid combination accepted")
    elif scenario != "advance":
        assert candidate is None and list(batch["conflicts"]) == ["a"]
    shown = clock()
    presented = 0
    if scenario != "advance":
        path = {"rename_delete": "y", "amend": "x", "combination": "usage"}[scenario]
        if api == "p8":
            cli("hub", "branch", "manual", b)
            for folder in ("before", "current", "incoming"):
                (cli.root / folder).mkdir()
            if scenario == "combination":
                cli("hub", "restore", a, "incoming", path)
                cli("hub", "restore", b, "current", "limit")
            else:
                cli("hub", "restore", base, "before", "x")
                cli("hub", "restore", b, "current", path)
                if scenario == "amend":
                    cli("hub", "restore", a, "incoming", path)
            presented = sum(p.stat().st_size for name in ("before", "current", "incoming") for p in (cli.root / name).glob("*"))
            fixed = edit(cli, "hub", "manual", "fixed", {path: expected[path]})
            candidate = cli("hub", "propose", "main", fixed)
        else:
            answer = cli.root / "answer"
            answer.mkdir()
            (answer / path).write_text(expected[path])
            if scenario == "combination":
                candidate = cli("hub", "correct", candidate, "answer", path)
            else:
                issue = batch["details"]["a"]
                assert issue["base"] == base and issue["right"] == a and issue["left"] == b
                presented = sum(len(p[side]["data"]) for p in issue["paths"].values() for side in ("base", "left", "right") if p[side])
                flags = ["--delete", "x"] if scenario == "rename_delete" else []
                candidate = cli("hub", "resolve", issue["id"], "answer", path, *flags)
    ready = clock()
    result = cli("hub", "adopt", verify(cli, candidate, expected), "final")
    done = clock()
    calls = cli.calls.copy()
    receipt = cli("hub", "status", "main", "a")
    unresolved = int(receipt["adopted"] is None)
    assert unresolved == int(api == "p8" and scenario != "advance")
    if not unresolved:
        assert receipt["adopted"] == result
    if api == "p9":
        assert all(objects(cli.root, db) == store for db, store in initial.items())
        for dev in initial:
            (cli.root / dev).unlink()
        cli("hub", "archive-local", result["head"], "fresh")
        for oid in (a, b, result["head"]):
            cli("fresh", "audit", oid)
    cli("hub", "restore-all", result["head"], "check")
    assert {p.name: p.read_text() for p in (cli.root / "check").iterdir()} == {**expected, "private": "untouched"}
    return {"api": api, "case": scenario, "submit_to_detection_us": (shown - submit) // 1000,
            "detection_to_ready_us": (ready - shown) // 1000, "verify_adopt_us": (done - ready) // 1000,
            "total_us": (done - submit) // 1000, "with_transfer_us": (done - start) // 1000,
            "decisions": int(scenario != "advance"), "edits": sum(calls.count(k) for k in ("record", "resolve", "correct")),
            "verifications": calls.count("verify"), "unresolved": unresolved, "fill": additional, "presented": presented}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("label")
    args = parser.parse_args()
    binaries = {"p8": OUT / "reference-cli", "p9": OUT.parent / "release/tabula-rasa"}
    with (OUT / (Path(args.label).name + ".jsonl")).open("x") as log:
        for i, scenario in enumerate(SCENARIOS):
            for api in ("p8", "p9")[::(-1) ** i]:
                with tempfile.TemporaryDirectory(dir=OUT) as tmp:
                    row = trial(CLI(Path(tmp), binaries[api]), api, scenario)
                assert not Path(tmp).exists()
                print(json.dumps(row), file=log, flush=True)
                print(api, scenario, row["total_us"], row["unresolved"])


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    signal.signal(signal.SIGTERM, terminate)
    main()
