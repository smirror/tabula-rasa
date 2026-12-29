"""Isolate worker attribution cost, not the P15 acceptance test.

Run from the project root with a release p9_record and a new output directory.
Use one closed seed, independent copies and the same binary in both orders.
"""

import argparse
import hashlib
import json
import os
import shutil
import statistics
import subprocess
import tempfile
from collections import Counter
from pathlib import Path

from p19_record import DEADLINE, ROUNDS, parse, require
from p19_remeasure import guard
from p20_record_probe import compare


def write(path, data):
    with path.open("x") as f:
        json.dump(data, f, indent=2)


def launch(out, binary, seed, label, store, width, make_seed=False):
    rounds = 1 if make_seed else ROUNDS
    args = [
        str(binary),
        "40000",
        "2",
        str(width),
        "--api",
        "p9",
        "--worker-store",
        store,
        "--trials",
        "1",
        "--rounds",
        str(rounds),
    ]
    write(out / f"{label}.json", {"command": args, "resources": guard(out)})
    with tempfile.TemporaryDirectory(dir=seed.parent) as work:
        local = Path(work) / "copy"
        if not make_seed:
            shutil.copyfile(seed, local)
        with (out / f"{label}.jsonl").open("xb") as f:
            subprocess.run(
                args,
                cwd=work,
                stdout=f,
                timeout=DEADLINE,
                check=True,
                env={"P9_SEED": str(local), "TMPDIR": work},
            )
        if make_seed:
            require(not Path(str(local) + "-wal").exists(), "uncheckpointed seed")
            local.rename(seed)
    require(not Path(work).exists(), "remaining worker scratch")
    rows = [
        json.loads(line) for line in (out / f"{label}.jsonl").read_bytes().splitlines()
    ]
    return rows, parse(rows, width, rounds=rounds)[0]


def paired(out, binary, width):
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    out.mkdir(mode=0o700)
    stores = ["ledger", "terminal"]
    pairs = []
    with tempfile.TemporaryDirectory(dir=out) as root:
        seed = Path(root) / "seed"
        source, _ = launch(out, binary, seed, "seed", "ledger", 1, True)
        write(
            out / "version.json",
            {
                "binary_sha256": digest,
                "seed_head": source[0]["base"],
                "commit": subprocess.check_output(
                    ["git", "rev-parse", "HEAD"], text=True
                ).strip(),
            },
        )
        for n in range(1, 10):
            order = stores if n % 2 else stores[::-1]
            traces, results = {}, {}
            for store in order:
                traces[store], results[store] = launch(
                    out, binary, seed, f"{n}-{store}", store, width
                )
                require(traces[store][0]["base"] == source[0]["base"], "changed seed")
            bound = list(compare(traces["terminal"], traces["ledger"], width * ROUNDS))
            require(len(bound) == width * ROUNDS, "incomplete pairing")
            changes = Counter(
                p["ledger"]["stats"]["rows_written"]
                - p["terminal"]["stats"]["rows_written"]
                for p in bound
            )
            # The slowest 5% of either side, each with its matching request.
            slow = list(compare(traces["terminal"], traces["ledger"], width * 2))
            write(
                out / f"{n}-slow.json", [p for p in slow if not p["terminal"]["first"]]
            )
            pairs.append({"order": order, "extra_rows": changes, **results})
    require(not Path(root).exists(), "remaining seed")
    require(hashlib.sha256(binary.read_bytes()).hexdigest() == digest, "binary changed")
    ratios = {
        k: statistics.median(p["terminal"][k] / p["ledger"][k] for p in pairs)
        for k in pairs[0]["ledger"]
        if all(p["ledger"][k] for p in pairs)
    }
    write(out / "report.json", {"pairs": pairs, "terminal_over_ledger": ratios})
    print(
        {
            k: ratios[k]
            for k in (
                "continuation.elapsed_us.p95",
                "continuation.vfs_write_bytes.per_record",
                "records_s",
            )
        }
    )


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("out", type=Path)
    p.add_argument("binary", type=Path)
    p.add_argument("--width", type=int, choices=[1, 4, 16], default=16)
    args = p.parse_args()
    require(__debug__, "run without -O")
    os.umask(0o077)
    paired(args.out.resolve(), args.binary.resolve(strict=True), args.width)
