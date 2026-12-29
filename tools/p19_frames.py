"""Independent pre-import comparison for synthetic clients only; never save frame IDs."""

import argparse
import hashlib
import json
import os
import shutil
import sqlite3
import time
from collections import defaultdict
from contextlib import closing
from pathlib import Path

from p16_service import Lab
from p17_flow import exercise as abc
from p19_events import failed_pair, selective_reuse
from p19_mixed import drive
from p19_scale import exercise as scale
from p19_schema import control, must_reject, push


def tag(body):
    return (len(body), hashlib.sha256(b"trial-frame\x00" + body).hexdigest())


def encode(obj, *, ordered=False):
    return json.dumps(
        obj, sort_keys=not ordered, separators=(",", ":"), ensure_ascii=False
    ).encode()


def store(db, key, kind):
    (raw,) = db.execute(
        "SELECT data FROM objects WHERE id=? AND kind=?", (key, kind)
    ).fetchone()
    return bytes(raw)


class Selection:
    """Expected object sequence from the sender DB, without calling the Rust walker."""

    def __init__(self, db):
        self.db = db
        self.objects = {k: {} for k in ("commit", "node", "blob")}
        self.stream = []
        self.edges = 0

    def add(self, kind, key):
        known = self.objects[kind]
        if key not in known:
            raw = store(self.db, key, kind)
            self.stream.append(tag(raw))
            known[key] = raw
        return known[key]

    def file(self, head, path):
        commit = json.loads(self.add("commit", head))
        key = commit["snapshot"]
        for edge in [*path.encode(), None]:
            node = json.loads(self.add("node", key))
            if edge is None:
                return node["file"]
            self.edges += 1
            key = node["children"].get(str(edge))
            if not key:
                return None
        raise AssertionError

    def fetch(self, head, paths):
        for path in paths:
            entry = self.file(head, path)
            if entry is None:
                # C adds the previously absent z; require evidence of absence
                # at this exact edge, never synthesize a body for it.
                assert path == "z"
            else:
                self.add("blob", entry["data"])
        return [*self.stream, tag(encode({"head": head, "objects": len(self.stream)}))]

    def identity(self, head, path):
        # Ordinary edits and the read-resumption fixture's no-draft amend.
        # Stop on the first parent proving absence, not the history root.
        intents = {}
        todo = [head]
        while todo:
            key = todo.pop()
            if key in self.objects["commit"]:
                continue
            if self.file(key, path):
                c = json.loads(self.objects["commit"][key])
                if isinstance(c["origin"], dict):
                    intent = c["origin"]["Rewrite"]
                    (raw,) = self.db.execute(
                        "SELECT data FROM objects WHERE kind='rewrite'"
                    ).fetchone()
                    event = json.loads(raw)
                    assert (
                        event["new"] == [key]
                        and event["edit"]["Amend"]["draft"] is None
                    )
                    intents[intent] = encode(
                        [event["task"], event["expected"], event["edit"]], ordered=True
                    ).decode()
                    todo.append(event["expected"]["head"])
                else:
                    todo.extend(c["parents"])
        proof = {
            kind + "s": {
                key: raw.decode() for key, raw in sorted(self.objects[kind].items())
            }
            for kind in ("commit", "node")
        }
        proof["intents"] = intents
        return [
            tag(encode(proof, ordered=True)),
            tag(encode({"head": head, "path": path})),
        ]


def check_control(db, op, value, allowed):
    """No free strings or byte arrays outside the exact named conflict sides."""
    control(op, value, allowed)
    bodies = []
    if op == "hub inspect" and value["conflict"]:
        c = value["conflict"]
        for path, sides in c["paths"].items():
            for side in ("base", "left", "right"):
                entry = Selection(db).file(c[side], path)
                data = bytes(sides[side]["data"])
                assert entry and data == store(db, entry["data"], "blob")
                bodies.append(data)
    return len(bodies), sum(map(len, bodies))


class Audit(Lab):
    def __init__(self, root, binary):
        self.stages = defaultdict(list)
        self.ready = False
        super().__init__(root, binary)

    def prepare(self, scenario):
        self.scenario = scenario
        self.env["TABULA_TRIAL_STATS"] = "1"
        # Unrequested prehistory canaries make a complete import detectable
        # even for a one-commit fixture or a request for x's entire lineage.
        for i in range(3):
            self.save("hub", "work", f"prior-{i}", {"check": f"prior-{i}".encode()})
        self.ready = True

    def scope(self, who):
        if self.scenario == "abc":
            return {
                "a": {"index.md", "guide.md", "plot.png", "check"},
                "b": {"index.md"},
                "c": {"outside"},
            }.get(who, set())
        if self.scenario == "mixed":
            return {
                "shared"
                if who in ["a", "b", "c", "p03", "p04", "p05", "p06", "p07"]
                else "file-" + who
            }
        if self.scenario == "repair":
            return {"a": {"x"}, "b": {"y"}}[who]
        if self.scenario == "decisions":
            return {"x", "y"} if who != "c" else {"x", "z"}
        return {"x"}

    def observe_frames(self, who, args, remote, result, m, stderr):
        if not self.ready or who == "hub":
            return
        frames = [
            line.split()
            for line in stderr.splitlines()
            if line.startswith(b"trial-frame ")
        ]
        outgoing = [(int(n), h.decode()) for _, d, n, h in frames if d == b"send"]
        incoming = [(int(n), h.decode()) for _, d, n, h in frames if d == b"recv"]
        assert len(outgoing) + len(incoming) == len(frames)
        if remote == "pull":
            assert who in ("op", "op2") and result["complete"]
            self.stages[who].append(
                {
                    "operation": "explicit_full_audit",
                    "objects": result["objects"],
                    "received": m["received"],
                }
            )
            return
        if not remote:
            assert not frames, (who, args[0])
        if remote:
            assert outgoing and (incoming or m["exit"])
        with (
            closing(
                sqlite3.connect(f"file:{self.root}/hub/repo?mode=ro", uri=True)
            ) as db,
            closing(
                sqlite3.connect(f"file:{self.root}/{who}/repo?mode=ro", uri=True)
            ) as peer,
        ):
            db.execute("BEGIN")
            selection = Selection(db)
            negative = 0
            expected = []
            paths = []
            manifest = 0
            requests = 0
            count = body = 0
            command = list(args)
            op = remote or args[0]
            if remote in ("connect", "pin"):
                head, generation = db.execute(
                    "SELECT head,generation FROM refs WHERE name='main'"
                ).fetchone()
                tip = {"head": head, "generation": generation}
                expected.append(tag(encode({"Success": tip})))
                if remote == "pin":
                    assert result["head"] == head and result["generation"] == generation
                    paths = command[3:]
                    assert (command[2], paths) in [
                        ("edit", ["index.md", "guide.md", "plot.png", "check"]),
                        ("next", ["guide.md"]),
                    ]
                    expected.extend(selection.fetch(head, paths))
            elif remote == "fetch":
                head, *paths = command[command.index("fetch") + 1 :]
                if self.scenario == "decisions" and who == "c":
                    prior = sum(row["operation"] == "fetch" for row in self.stages[who])
                    assert paths == [["z"], ["x"]][prior]
                else:
                    assert set(paths) == self.scope(who)
                expected = selection.fetch(head, paths)
            elif remote == "identity":
                head, path = command[-2:]
                paths = [path]
                assert self.scenario.startswith("scale") and who == "a" and path == "x"
                expected = selection.identity(head, path)
            elif remote == "push":
                assert incoming[0] == tag(b"series") and len(outgoing) >= 2
                # The only list sent to this client is the ordered sequence
                # of requested source blob keys, never a repository manifest.
                manifest = outgoing[1][0]
                wanted = incoming[1:] if m["exit"] else incoming[1:-2]
                keys = {
                    tag(key.encode())
                    for (key,) in peer.execute(
                        "SELECT id FROM objects WHERE kind='blob'"
                    )
                }
                assert set(wanted) <= keys and len(wanted) == len(set(wanted))
                requests = len(wanted)
                expected = [tag(b"series"), *wanted]
                if not m["exit"]:
                    push(result, command[-3], command[-2])
                    negative = must_reject(
                        push, {**result, "extra": [1, 2, 3]}, command[-3], command[-2]
                    )
                    envelope = [
                        f"hub/{who}",
                        command[-1],
                        result["base"],
                        result["head"],
                        None,
                    ]
                    assert (
                        result["complete"]
                        and result["manifest_bytes"]
                        == manifest + len(encode(envelope)) - 4
                    )
                    expected.extend([tag(b""), tag(encode(result))])
            elif remote:
                assert remote.startswith("hub "), remote
                if m["exit"] and self.scenario == "repair":
                    assert op in ("hub check", "hub correct")
                    expected = [tag(encode("Refused"))]
                elif m["exit"]:
                    assert (
                        self.scenario.startswith("scale-delayed_retry")
                        and op == "hub submit"
                        and not incoming
                    )
                else:
                    allowed = (
                        {"index.md"}
                        if self.scenario == "abc"
                        else {"shared"}
                        if self.scenario == "mixed"
                        else {"x", "y"}
                        if self.scenario == "decisions"
                        else {"x"}
                    )
                    count, body = check_control(db, op, result, allowed)
                    if op == "hub inspect":
                        negative = must_reject(
                            control, op, {**result, "extra": "unrelated"}, allowed
                        )
                        negative += must_reject(
                            control,
                            op,
                            {**result, "main": {**result["main"], "leak": [1]}},
                            allowed,
                        )
                    if count:
                        assert op in ("hub inspect", "hub prepare") and (
                            who in ("op", "op2") or allowed <= self.scope(who)
                        )
                    expected = [tag(encode({"Success": result}))]
            assert incoming == expected, (
                who,
                op,
                len(incoming),
                len(expected),
                [
                    i
                    for i, (a, b) in enumerate(zip(incoming, expected, strict=False))
                    if a != b
                ][:5],
            )
            actual = {
                k: [n, size]
                for k, n, size in peer.execute(
                    "SELECT kind,count(*),sum(length(data)) FROM objects GROUP BY kind"
                )
                if k in selection.objects
            }
            fetched = {
                k: [len(v), sum(map(len, v.values()))]
                for k, v in selection.objects.items()
            }
            for kind, objects in selection.objects.items():
                for key, raw in objects.items():
                    assert store(peer, key, kind) == raw
            totals = {
                k: n
                for k, n in db.execute(
                    "SELECT kind,count(*) FROM objects GROUP BY kind"
                )
                if k in selection.objects
            }
            if paths:
                # Check that none of the added canary versions or their
                # unrelated leaves occur even transiently in a path fetch.
                for i in range(3):
                    assert tag(f"prior-{i}".encode()) not in incoming
                assert (
                    fetched["commit"][0] < totals["commit"]
                    and fetched["node"][0] < totals["node"]
                )
            size = sum(
                x.stat().st_size for x in (self.root / who).glob("repo*") if x.is_file()
            )
            self.stages[who].append(
                {
                    "operation": op,
                    "paths": paths,
                    "exit": m["exit"],
                    "rx_frames": len(incoming),
                    "tx_frames": len(outgoing),
                    "request_turns": sum(
                        x[1] == b"send" and (i == 0 or frames[i - 1][1] != b"send")
                        for i, x in enumerate(frames)
                    ),
                    "rx_frame_bytes": sum(n + 4 for n, _ in incoming),
                    "tx_frame_bytes": sum(n + 4 for n, _ in outgoing),
                    "sent": m.get("sent"),
                    "received": m.get("received"),
                    "tx_manifest_bytes": manifest,
                    "rx_requested_ids": requests,
                    "rx_requested_id_bytes": requests * 64,
                    # Neither Fetch nor Identity has a repository list: all
                    # incoming frames are accounted for above. Count the
                    # request's own path list separately from push manifests.
                    "selection_list_bytes": len(encode(paths)) if paths else 0,
                    "rx_manifest_bytes": 0,
                    "fetched": fetched,
                    "hub_counts": totals,
                    "stored": actual,
                    "db_bytes": size,
                    "evidence_values": count,
                    "evidence_bytes": body,
                    "prefix_edges": selection.edges,
                    "matched": True,
                    "rejected_mutations": negative,
                }
            )

    def report(self):
        users = set(self.stages) - {"op", "op2"}
        expected = (
            {"a", "b", "c"}
            if self.scenario in ("abc", "mixed", "decisions")
            else {"a", "b"}
        )
        if self.scenario == "mixed":
            expected.update(f"p{i:02}" for i in range(3, 16))
        assert users == expected
        summary = {}
        for who, rows in self.stages.items():
            stages = [r for r in rows if r["operation"] != "explicit_full_audit"]
            if who in users:
                assert any(r["paths"] for r in stages)
            summary[who] = {
                "operations": len(stages),
                "db_peak": max(r["db_bytes"] for r in stages),
                "fetched": {
                    k: [sum(r["fetched"][k][i] for r in stages) for i in range(2)]
                    for k in ("commit", "node", "blob")
                },
                "frames": sum(r["rx_frames"] for r in stages),
                "evidence_bytes": sum(r["evidence_bytes"] for r in stages),
            }
        return {
            "case": self.scenario,
            "participants": len(users),
            "summary": summary,
            "stages": self.stages,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    assert __debug__ and not args.out.exists()
    args.out.mkdir()
    cells = {
        f"scale-direct-{n}-{h}": (n, h, "direct") for n in [32, 1000] for h in [1, 64]
    }
    for n, h, kind in [
        (32, 1, "delayed"),
        (32, 1, "delayed_retry"),
        (1000, 64, "delayed_retry"),
    ]:
        cells[f"scale-{kind}-{n}-{h}"] = (n, h, kind)
    for case in ["abc", "mixed", "repair", "decisions", *cells]:
        start = time.monotonic()
        assert shutil.disk_usage(args.out).free > 10 * 2**30 and os.getloadavg()[0] < (
            os.cpu_count() or 1
        )
        with Audit.open(args.binary) as lab:
            lab.prepare(case)
            if case == "abc":
                abc(lab)
            elif case == "mixed":
                trial = drive(lab, 16, 0, True, 1100000)
                assert trial["summary"]["all"]["adopted"] == 16
                (args.out / "mixed-receipts.json").write_text(json.dumps(trial["rows"]))
            elif case in ("repair", "decisions"):
                (failed_pair if case == "repair" else selective_reuse)(lab)
            else:
                scale(lab, *cells[case])
            report = lab.report()
        report["seconds"] = time.monotonic() - start
        assert report["seconds"] < 90
        (args.out / f"{case}.json").write_text(json.dumps(report))
        print(
            case,
            report["participants"],
            sum(r["frames"] for r in report["summary"].values()),
        )


if __name__ == "__main__":
    main()
