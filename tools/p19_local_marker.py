"""Old hub: a missing unchecked candidate. New CLI: fresh local verification."""

import argparse
import json
import time
from pathlib import Path

from p19_remeasure import guard
from p19_resume import Probe, partial_copy


def exercise(lab, binary, before):
    seed = lab.seed({"check": b"ok", "x": b"old"})
    base = seed["head"]
    lab.start()
    source = lab.work("a", base, {"x": b"new"})
    assert lab.rpc("a", "push", base, source, "work")["complete"]
    lab.hub("a", "submit", source, "job")
    first = lab.hub("op", "select", "hub/a/job")["candidate"]
    lab.stop()
    partial_copy(lab, {first})
    lab.start()
    lab.hub("op", "check", first, fail=True)
    assert lab.gap and lab.gap["object"] == first
    assert lab.hub("op", "select", "hub/a/job")["candidate"] == first
    lab.stop()
    assert (
        lab.scalar(
            "hub",
            f"SELECT count(*) FROM hub_attempts WHERE candidate='{first}' AND incomplete=1 AND attempt IS NULL AND proof IS NULL",
        )
        == 1
    )
    # Switch executables only after stopping the old synthetic server.
    lab.binary = binary.resolve(strict=True)
    verified = lab.cli("hub", "verify-rule", first, "../rule.json")
    assert not verified["reused"]
    adopted = lab.cli("hub", "adopt", verified["proof"], "local", fail=before)
    tip = lab.cli("hub", "tip", "main")
    if before:
        assert tip == seed
    else:
        assert tip == adopted == {"generation": seed["generation"] + 1, "head": source}
        lab.cli("hub", "audit", source)
        lab.cli("hub", "restore-all", source, "out")
        assert (lab.root / "hub/out/x").read_bytes() == b"new"
    return {
        "legacy_unknown": True,
        "fresh_check": True,
        "adopted": not before,
        "restored": int(not before),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--before", action="store_true")
    args = parser.parse_args()
    assert __debug__
    guard()
    start = time.monotonic()
    with Probe.open(args.old) as lab:
        result = exercise(lab, args.binary, args.before)
    assert time.monotonic() - start < 60
    print(json.dumps(result))


if __name__ == "__main__":
    main()
