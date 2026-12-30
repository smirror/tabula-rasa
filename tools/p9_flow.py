"""Run the release example copied to target/p9.

https://github.com/smirror/tabula-rasa/issues/28#issuecomment-8211246313
"""

import hashlib
import json
import os
import signal
import statistics
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

OUT = Path("target/p9").resolve()
MIB = 1 << 20
BASE = (4000, MIB, 8, 3, 0)
CASES = [BASE] * 5 + [
    (40000, MIB, 8, 3, 0), (400000, MIB, 8, 3, 0),
    (4000, 8 * MIB, 8, 3, 0), (4000, MIB, 128, 3, 0),
    *((4000, MIB, 8, steps, 0) for steps in (1, 4, 16)),
    (4000, MIB, 8, 3, 1),
]


def run(binary, cases):
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with binary.with_suffix(".jsonl").open("x") as log:
        for i, case in enumerate(cases):
            for mode in (("p9", "p8") if i % 2 else ("p8", "p9")):
                with tempfile.TemporaryDirectory(dir=OUT, prefix="flow-") as tmp:
                    p = subprocess.run(
                        [binary, mode, *map(str, case)], env={**os.environ, "TMPDIR": tmp},
                        text=True, stdout=subprocess.PIPE, check=True, timeout=900,
                    )
                row = json.loads(p.stdout)
                row["sha256"] = digest
                print(json.dumps(row, separators=(",", ":")), file=log, flush=True)


def delta(dev, before, after):
    def sizes(key):
        objects = dev[key]["objects"]
        return [objects.get(kind, [0, 0])[1] for kind in ("blob", "node", "commit", "rewrite")]
    return [b - a for a, b in zip(sizes(before), sizes(after))]


def summarize(row):
    """Per trial; never sum medians. Raw Stats remain available per operation."""
    assert row["checked"] and row["c"]["inserts"] == 2
    restore = row["restore"]
    if not row.get("restored"):
        assert row["n"] == 400000 and restore["error"] == "bundle too large"
    out = {"basis_read": row["basis"]["hub"]["object_bytes_read"], "hub_peak": row["hub_peak"]}
    if row.get("restored"):
        out.update(restore_us=restore["us"], restore_B=restore["result"]["bytes"])
    else:
        out["failed_restore_us"] = restore["us"]
    ops = []
    for who in ("a", "b"):
        d = row[who]
        fetch = d["fetch"]
        initial = delta(d, "empty", "initial")
        assert sum(initial) == fetch["terminal"]["object_bytes_written"]
        # fetch_paths reads the commit twice per frontier, copies it once;
        # shared prefixes can be sent again on the next frontier.
        rounds = fetch["result"]
        src = fetch["hub"]
        assert src["commit_reads"] == 2 * rounds
        history = initial[2] * rounds
        body = src["blob_bytes_read"]
        fetched = [body, src["object_bytes_read"] - body - 2 * history, history]
        extra = [0] * 4
        fill_manifest = fill_read = fill_pulls = 0
        records = [*d["records"]]
        if "amend" in d:
            records.append(d["amend"])
        ops.extend([fetch, d["branch"], *records])
        send = d["transfer"]["result"]
        new = delta(d, "initial", "offline")
        assert sum(new) == d["transfer"]["hub"]["object_bytes_written"]
        if row["mode"] == "p8":
            fill = d["fill"]["result"]
            extra = delta(d, "offline", "ready")
            fill_manifest = fill["manifest_bytes"]
            fill_read = d["fill"]["hub"]["object_bytes_read"]
            fill_pulls = fill["transferred"]
            assert sum(extra) == fill["payload_bytes"] and sum(new) == send["payload_bytes"]
            ops.append(d["fill"])
            rounds += 1
            sent = new
        else:
            assert "fill" not in d and send["base"] == row["basis"]["head"]
            assert send["history_bytes"] == sum(new[2:]) and send["blob_bytes"] == new[0]
            sent = [send["blob_bytes"], send["path_bytes"], *new[2:]]
        ops.extend([d["transfer"], d["publication"]])
        peak = max(d["record_peak"], *(v["store_bytes"] for v in d.values()
                                      if isinstance(v, dict) and "store_bytes" in v))
        out.update({f"{who}_{key}": value for key, value in {
            "initial": sum(initial), "fetched": fetched, "extra": extra, "fill_list": fill_manifest,
            "sent": sent, "list": send["manifest_bytes"], "need": send.get("need_bytes", 0),
            "peak": peak, "calls": rounds + 1, "record_us": sum(o["us"] for o in records),
            "peer_read": [src["object_bytes_read"], fill_read, d["transfer"]["terminal"]["object_bytes_read"]],
            "pulls": [fill_pulls, send.get("transferred", send.get("blobs"))],
            "retained": sum(obj[1] for obj in d["end"]["objects"].values()),
            "submit_us": sum(d[k]["us"] for k in ("fill", "transfer", "publication") if k in d),
            "publish_us": d["publication"]["us"],
        }.items()})
    out["us"] = sum(o["us"] for o in ops)
    for side in ("terminal", "hub"):
        for k in ("object_bytes_read", "object_bytes_written", "rows_written", "node_reads",
                  "commit_reads", "closure_files", "paths_enumerated", "path_lookups"):
            out[f"{side}_{k}"] = sum(o[side][k] for o in ops)
    out["writes"] = sum(out[f"{s}_object_bytes_written"] for s in ("terminal", "hub"))
    return out


def report(path):
    runs = [json.loads(line) for line in path.read_text().splitlines()]
    assert len({r["sha256"] for r in runs}) == 1
    snapshots = {}
    groups = {}
    keys = [tuple(r[k] for k in ("n", "large", "h", "steps", "amend", "mode")) for r in runs]
    assert Counter(keys) == Counter((*case, mode) for case in CASES for mode in ("p8", "p9"))
    for key, r in zip(keys, runs):
        if "failed" in r:
            assert r["failed"] == "b.fill" and key[0] == 400000 and key[-1] == "p8"
            assert r["b"]["fill"]["error"] == "bundle too large"
            print(*key, "b.fill: bundle too large")
            continue
        assert snapshots.setdefault(key[:3], r["snapshot"]) == r["snapshot"]
        groups.setdefault(key, []).append(summarize(r))
    for key, group in groups.items():
        def typical(k, samples=group):
            values = [r[k] for r in samples]
            if isinstance(values[0], list):
                assert all(v == values[0] for v in values)
                return values[0]
            return statistics.median(values)
        print(*key, len(group), json.dumps({k: typical(k) for k in group[0]}))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    if len(sys.argv) != 2 or Path(sys.argv[1]).name != sys.argv[1]:
        sys.exit("usage: python3 -B tools/p9_flow.py BINARY_NAME | REPORT.jsonl (in target/p9)")
    source = OUT / sys.argv[1]
    if source.suffix != ".jsonl":
        run(source, CASES)
        source = source.with_suffix(".jsonl")
    report(source)
