"""Compare two raw p9_record JSONL files from the same binary and P9_SEED.

Use 40000 2 W --api p9 with identical trials/rounds, first with the default
terminal and then --worker-store ledger (or reverse the order).
python3 -B tools/p20_record_probe.py terminal.jsonl ledger.jsonl --top 5

Emit JSONL pairs for the union of each side's slowest requests per trial,
separating first from continuation. Rank 1 is slowest; ties use worker/round.
Times overlap: record_lock_us includes commit, VFS times are ns (not device
I/O), cpu_us is thread CPU. rows_written counts logical changes, not pages.
"""

import argparse
import json
from collections import defaultdict
from pathlib import Path

from p19_record import Invalid, parse, require


def index(data, store):
    cell = data[0]["cell"]
    # Keep P19's checks for worker-major order, complete verified histories,
    # real file payloads (including rereads), thread CPU and durability counters.
    parse(data, cell["w"], cell["trials"], cell["rounds"])
    groups = defaultdict(dict)
    for row in data:
        require(row["worker_store"] == store, "unexpected worker store")
        if row["op"] != "record":
            continue
        request = row["request"]
        require(request == f"op-{row['i']:06}", "wrong request ID")
        changes = row["stats"]["rows_written"]
        require(type(changes) is int and changes > 0, "invalid rows_written")
        key = row["who"], row["i"], request
        groups[row["trial"], row["first"]][key] = row
    return groups


def ranks(rows):
    order = sorted(rows, key=lambda key: (-rows[key]["elapsed_us"], key))
    return {key: rank for rank, key in enumerate(order, 1)}


def compare(terminal, ledger, top):
    require(top > 0 and terminal and ledger, "need positive top and two traces")
    for field in ("cell", "base", "sqlite", "os", "arch", "revision_label"):
        require(terminal[0][field] == ledger[0][field], f"different {field}")
    left = index(terminal, "terminal")
    right = index(ledger, "ledger")
    require(left and left.keys() == right.keys(), "different trials")
    for group, rows in left.items():
        require(rows.keys() == right[group].keys(), "different requests")
    for group, rows in left.items():
        a, b = ranks(rows), ranks(right[group])
        for key in sorted(rows, key=lambda k: (min(a[k], b[k]), k)):
            if min(a[key], b[key]) > top:
                break
            yield {
                "terminal_rank": a[key],
                "ledger_rank": b[key],
                "terminal": rows[key],
                "ledger": right[group][key],
            }


def load(path):
    with path.open() as source:
        return [json.loads(line) for line in source]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("terminal", type=Path)
    parser.add_argument("ledger", type=Path)
    parser.add_argument("--top", type=int, default=5)
    args = parser.parse_args()
    try:
        for pair in compare(load(args.terminal), load(args.ledger), args.top):
            print(json.dumps(pair, allow_nan=False))
    except (Invalid, OSError, ValueError, KeyError, TypeError, IndexError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
