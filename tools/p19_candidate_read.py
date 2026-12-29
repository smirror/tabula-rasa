"""Ordinary CLI: compare restored bytes with restored verification authority."""

import argparse
import json
import sqlite3
from contextlib import closing
from pathlib import Path

from p19_managed_gap import restore_proof
from p19_remeasure import guard
from p19_resume import Probe, partial_copy


def attempt(lab, key):
    with closing(sqlite3.connect(f"file:{lab.root}/hub/repo?mode=ro", uri=True)) as db:
        return db.execute(
            "SELECT attempt FROM check_attempts WHERE candidate=?", (key,)
        ).fetchone()[0]


def damage(lab, key, corrupt):
    partial_copy(lab, {key})
    if corrupt:
        restore_proof(lab, key, "candidate")
        with closing(sqlite3.connect(lab.root / "hub/repo")) as db:
            assert (
                db.execute("UPDATE objects SET data=x'00' WHERE id=?", (key,)).rowcount
                == 1
            )
            db.commit()


def repair(lab, key, corrupt):
    assert lab.server is None
    if corrupt:
        with closing(sqlite3.connect(lab.root / "hub/repo")) as db:
            assert (
                db.execute(
                    "DELETE FROM objects WHERE id=? AND data=x'00'", (key,)
                ).rowcount
                == 1
            )
            db.commit()
    restore_proof(lab, key, "candidate")


def run(lab, mode, fault, before):
    def cli(*args, **kwargs):
        return lab.cli("hub", *args, **kwargs)

    seed = lab.seed({"check": b"ok", "x": b"old"})
    head = lab.save("hub", "work", "second", {"x": b"new"})
    a = cli("propose", "main", head)
    rule = "../rule.json"
    old = cli("verify-rule", a, rule)["proof"]
    b = cli("propose", "main", lab.save("hub", "work", "third", {"y": b"other"}))
    assert attempt(lab, a) == 1 and b != a
    failed = fault in ("missing", "corrupt")
    if failed:
        damage(lab, a, fault == "corrupt")
    target = {"unknown": "f" * 64, "different": b}.get(fault, a)
    if mode == "verify":
        cli(
            mode,
            target,
            "check",
            "--",
            "/bin/test",
            "-s",
            "check",
            fail=failed or fault == "unknown",
        )
    else:
        cli(mode, target, rule, fail=failed or fault == "unknown")
    observed = attempt(lab, a)
    valid = fault in ("unknown", "different") or (failed and before)
    assert observed == (1 if valid else 2)
    if failed:
        repair(lab, a, fault == "corrupt")
    other = cli("propose", "main", lab.save("hub", "work", "fourth", {"z": b"z"}))
    reused = cli("verify-rule", other, rule, "--prior", old)["reused"]
    assert reused == valid and cli("tip", "main") == seed
    adopted = cli("adopt", old, "done", fail=not valid)
    if not valid:
        assert cli("tip", "main") == seed
        fresh = cli("verify-rule", a, rule, "--prior", old)
        assert not fresh["reused"] and fresh["proof"] != old and attempt(lab, a) == 3
        cli("adopt", old, "done", fail=True)
        adopted = cli("adopt", fresh["proof"], "done")
    assert adopted == {"head": head, "generation": seed["generation"] + 1}
    cli("send", head, "new.bundle")
    lab.cli("op", "receive", "../hub/new.bundle", "copy")
    for folder, version, body in [
        ("base", seed["head"], b"old"),
        ("final", head, b"new"),
    ]:
        lab.cli("op", "audit", version)
        lab.cli("op", "restore-all", version, folder)
        assert (lab.root / "op" / folder / "x").read_bytes() == body
    return {
        "mode": mode,
        "fault": fault,
        "attempt": observed,
        "old_reused": reused,
        "old_adopted": valid,
        "restored": 2,
    }


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--before", action="store_true")
    args = p.parse_args()
    assert __debug__
    rows = []
    for mode in ("verify", "verify-rule"):
        for fault in ("missing", "corrupt", "intact", "unknown", "different"):
            guard()
            with Probe.open(args.binary) as lab:
                rows.append(run(lab, mode, fault, args.before))
    print(json.dumps(rows))
