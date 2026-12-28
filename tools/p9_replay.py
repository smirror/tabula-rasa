"""Paired CLI conflict replays; no operator think time or network simulation."""
import argparse
import hashlib
import json
import signal
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path
from time import perf_counter_ns as clock

from p9_conflict import (
    BASE,
    CASES,
    CLI,
    FILES,
    OUT,
    A,
    check_publication,
    prepare,
    summarize,
    terminate,
    trial_p8,
)


def objects(root, db):
    with closing(sqlite3.connect(f"file:{root / db}?mode=ro", uri=True)) as conn:
        return {oid: (kind, body) for oid, kind, body in conn.execute("SELECT id,kind,data FROM objects")}


def check_restore(cli, ids, case, tip):
    # Only a hub bundle and a fresh DB are used. The CLI audit checks addresses;
    # independently decode all versions, including paths absent on both terminals.
    for db in ("A", "B"):
        (cli.root / db).unlink()
    head = tip["head"]
    cli("hub", "send", head, "bundle")
    cli("fresh", "init")
    assert cli("fresh", "receive", "bundle", "restore") == head
    cli("fresh", "audit", head)
    store = objects(cli.root, "fresh")

    def get(oid, kind):
        tag, body = store[oid]
        assert tag == kind
        return body if kind == "blob" else json.loads(body)

    def walk(node, prefix=""):
        item = get(node, "node")
        if item["file"]:
            assert not item["file"]["executable"]
            yield prefix, get(item["file"]["data"], "blob").decode()
        for edge, child in item["children"].items():
            yield from walk(child, prefix + chr(int(edge)))

    for version, parents, text, operation in [
        ("old", None, "old\n", "old"), ("base", ["old"], BASE, "base"),
        ("b", ["base"], case["b"], "b"), ("a1", ["base"], A.replace("=A", "=draft"), "a1"),
        ("a", ["a1"], A, "a2"), ("merged", ["b", "a"], case["expected"], "merge"),
    ]:
        commit = get(head if version == "merged" else ids[version], "commit")
        if parents:
            assert commit["parents"] == [ids[p] for p in parents]
        else:
            genesis, = commit["parents"]
            root = get(genesis, "commit")
            assert not root["parents"] and not dict(walk(root["snapshot"]))
        assert commit["operation"] == operation, (operation, commit["operation"])
        assert not commit.get("renames")
        assert dict(walk(commit["snapshot"])) == {**FILES, "x": text}


def trial_p9(cli, name):
    case = CASES[name]
    ids = prepare(cli, case)
    peer = cli("hub", "sync-since", "B", ids["base"], ids["b"], "pull-b")
    assert peer["complete"] and peer["commits"] == 1
    cli("hub", "submit", "main", ids["b"], "b")
    batch = cli("hub", "batch", "main")
    assert batch["included"] == ["b"]
    tip = cli.adopt(batch["candidate"], case["b"], "publish-b")
    assert tip["head"] == ids["b"] and cli("hub", "status", "main", "b")["adopted"] == tip
    ids["a1"] = cli.record("A", "task", "view-A", "a1", A.replace("=A", "=draft"), 0)
    ids["a"] = cli.record("A", "task", "view-A", "a2", A, 1)
    initial = {db: objects(cli.root, db) for db in ("A", "B", "C")}
    assert all(ids["old"] not in store and sum(tag == "blob" for tag, _ in store.values()) <= 3
               for store in initial.values())
    cli.calls.clear()
    start = clock()
    pull = cli("hub", "sync-since", "A", ids["base"], ids["a"], "pull-a")
    submit = clock()
    cli("hub", "submit", "main", ids["a"], "a")
    batch = cli("hub", "batch", "main")
    detected = clock()
    presented = 0
    if name == "same_line":
        assert batch["candidate"] is None and list(batch["details"]) == ["a"]
        issue = batch["details"]["a"]
        assert [issue[key] for key in ("base", "left", "right")] == [ids[key] for key in ("base", "b", "a")]
        assert list(issue["paths"]) == ["x"]
        path = issue["paths"]["x"]
        for key, expected in (("base", BASE), ("left", case["b"]), ("right", A)):
            assert not path[key]["executable"] and bytes(path[key]["data"]).decode() == expected
            presented += len(path[key]["data"])
        answer = cli.root / "answer"
        answer.mkdir()
        (answer / "x").write_text(case["b"].replace("left=B", "left=B+A"))
        candidate = cli("hub", "resolve", issue["id"], "answer", "x")
        recorded = clock()
    else:
        assert not batch["conflicts"] and batch["included"] == ["a"]
        candidate = batch["candidate"]
        recorded = detected  # detection and automatic candidate are one response
    tip = cli.adopt(candidate, case["expected"], "publish-fix")
    adopted = clock()
    calls = cli.calls.copy()
    assert pull["complete"] and pull["commits"] == 2
    assert all(objects(cli.root, db) == store for db, store in initial.items())
    status = cli("hub", "status", "main", "a")
    assert status["adopted"] == tip and status["submission"]["source"] == ids["a"]
    pending = cli("hub", "batch", "main")
    assert pending["candidate"] is None and not pending["conflicts"]
    check_restore(cli, ids, case, tip)
    return {
        "result": check_publication(cli, tip, case["expected"]), "a_pull": pull, "presented_bytes": presented,
        "timed_commands": calls,
        "ns": {"fill": 0, "pull": submit - start, "submit_to_detection": detected - submit,
               "detection_to_record": recorded - detected, "record_to_adoption": adopted - recorded,
               "total": adopted - submit, "with_transfer": adopted - start},
        "counts": {"reedits": calls.count("resolve"), "file_decisions": calls.count("resolve"),
                   "overlap_decisions": int(name == "same_line"), "fresh_verifications": calls.count("verify"),
                   "reverification_retries": calls.count("verify") - 1, "unresolved": len(pending["conflicts"]),
                   "additional_fetches": sum(cmd.startswith("fetch-") for cmd in calls),
                   "full_refills": 0, "local_restores": calls.count("restore")},
    }


def run(label, smoke):
    binaries = {"p8": OUT / "reference-cli", "p9": (OUT.parent / "release/tabula-rasa").resolve()}
    trials = {"p8": trial_p8, "p9": trial_p9}
    directory = OUT / Path(label).name
    directory.mkdir()

    def hashes():
        return {key: hashlib.sha256(path.read_bytes()).hexdigest() for key, path in binaries.items()}

    before = hashes()
    rows = {"p8": [], "p9": []}
    for i in range(1 if smoke else 5):
        for j, name in enumerate(CASES):
            for api in (("p9",) if smoke else ("p8", "p9")[::(-1) ** (i + j)]):
                with tempfile.TemporaryDirectory(dir=directory) as tmp:
                    data = trials[api](CLI(Path(tmp), binaries[api]), name)
                assert not Path(tmp).exists()
                row = {"iteration": i, "case": name, **data}
                rows[api].append(row)
                (directory / f"{api}-{name}-{i}.json").write_text(json.dumps(row))
    assert hashes() == before
    if smoke:
        return
    summary = {api: summarize(samples) for api, samples in rows.items()}
    gates = {}
    for name in CASES:
        pairs = [(a["ns"]["total"], b["ns"]["total"]) for a, b in zip(rows["p8"], rows["p9"], strict=True) if a["case"] == name]
        wins = sum(a > b for a, b in pairs)
        a, b = (summary[api][name] for api in binaries)
        passed = (wins >= 4 and b["total"]["median"] <= .85 * a["total"]["median"]
                  and b["with_transfer"]["median"] <= 1.15 * a["with_transfer"]["median"])
        gates[name] = {"wins": wins, "pass": passed}
    revision = subprocess.run(["git", "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
    (directory / "summary.json").write_text(json.dumps({"revision": revision, "binary": before, "ms": summary, "gates": gates}, indent=2))
    print(gates)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    signal.signal(signal.SIGTERM, terminate)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("label")
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    run(args.label, args.smoke)
