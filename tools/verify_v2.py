"""Compare real b9f5377 stores and their migrations. Pass prebuilt CLI and importer paths."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from build_v2_reader import build

ROOT = Path(__file__).resolve().parents[1]


def expect(actual, expected, label):
    if actual != expected:
        raise AssertionError(f"{label}: expected {expected!r}, got {actual!r}")


def run(*args, failure=None, data=None, timeout=90):
    result = subprocess.run(
        args, input=data, capture_output=True, check=False, timeout=timeout
    )
    if failure is None:
        if result.returncode:
            raise RuntimeError(f"{args}: {result.stderr.decode()}")
    elif result.returncode <= 0 or failure.encode() not in result.stderr:
        raise AssertionError(f"{args}: expected failure {failure!r}, got {result!r}")
    return result.stdout


def cli(binary, db, *args, **kwargs):
    raw = run(binary, "--db", db, *args, **kwargs)
    return json.loads(raw) if raw else None


def hashes(directory):
    return {
        p.relative_to(directory): hashlib.sha256(p.read_bytes()).hexdigest()
        for p in directory.rglob("*")
        if p.is_file()
    }


def migrate(root, importer, exporter):
    source, dest = root / "source", root / "new"
    dest.mkdir()
    before = hashes(source)
    converter = [sys.executable, "-I", ROOT / "tools/migrate_v2.py"]
    reader = [*converter, "--reader", exporter]
    for name in ("hub", "terminal"):
        db = dest / name
        args = [*reader, source / name, db, "--importer"]
        if name == "hub":
            # tee receives the destination argument like the importer. Feed the
            # real importer all rows, then close its pipe before the checksum.
            stream = run(
                *reader, source / name, root / "stream", "--importer", "/usr/bin/tee"
            )
            run(importer, db, data=stream[:-65], failure="failed to fill whole buffer")
            expect(list(dest.iterdir()), [], "interrupted publication")
        if name == "hub":
            # Exercise the public default: build from the pinned archive inside
            # the converter. The terminal reuses a separately built exporter.
            run(*converter, source / name, db, "--importer", importer, timeout=480)
        else:
            run(*args, importer)
        expect(
            (db / "TABULA").read_bytes(),
            b"Tabula Rasa 3; pending-index; sync-wal\n",
            "migrated WAL format",
        )
        expect((db / "TABULA-SYNC").exists(), False, "no legacy sync floor")
        ack = (db / "TABULA-ACK").read_bytes()
        expect(len(ack), 16, "recovery watermark size")
        number = int.from_bytes(ack[:8], "big")
        expect(number > 0, True, "migration sealed")
        expect(number ^ int.from_bytes(ack[8:], "big"), 2**64 - 1, "watermark check")
        published = hashes(db)
        run(*args, importer, failure="destination must be a new")
        if name == "hub":
            run(importer, db, data=stream, failure="destination already exists")
        expect(hashes(db), published, "no overwrite")
        expect(hashes(source), before, "offline SQLite files and sidecars")
    return before


def verify(root, old, new, importer, exporter):
    source = root / "source"
    source.mkdir()
    hub = source / "hub"
    work = root / "work"
    work.mkdir()
    (work / "src").mkdir()
    (work / "src/a").write_bytes(b"alpha\n")
    (work / "cfg").write_bytes(b"\x00\xff\n")
    (work / "cfg").chmod(0o755)
    (work / "later").write_text("pending\n")

    def seed(*args):
        return cli(old, hub, *args)

    seed("init")
    plan = root / "plan.json"
    plan.write_text(json.dumps(seed("check", "work", work, "src/a", "cfg")))
    record = ("record", plan, work, "create", "first snapshot")
    base = seed(*record)
    branch = seed("branch", "topic", base["head"])
    pending = seed(
        "record-fast",
        "topic",
        branch["head"],
        str(branch["generation"]),
        work,
        "later",
        "independent",
        "later",
    )
    tip = base
    for a, b in [("a", "b"), ("b", "c")]:
        tip = seed(
            "record-fast",
            "work",
            tip["head"],
            str(tip["generation"]),
            work,
            "move-" + b,
            "move",
            "--rename",
            f"src/{a}:src/{b}",
        )
    rewrite = (
        "rewrite",
        "work",
        tip["head"],
        str(tip["generation"]),
        "combine",
        "squash",
        "moves",
    )
    rewritten = seed(*rewrite)
    head = rewritten["head"]
    submit = ("submit", "main", head, "first")
    seed(*submit)
    candidate = seed("batch", "main")["candidate"]
    proof = seed("verify", candidate, "cfg", "--", "/bin/test", "-s", "cfg")
    adopt = ("adopt", proof, "publish")
    published = seed(*adopt)
    seed("submit", "main", pending["head"], "second", "--after", "first")
    terminal = source / "terminal"
    cli(old, terminal, "init", "--terminal")
    paused = cli(
        old,
        terminal,
        "sync",
        hub,
        head,
        "pull",
        "--max-objects",
        "2",
        failure="sync paused",
    )
    expect(paused["transferred"], 2, "partial sync")
    expect(paused["complete"], False, "partial sync")

    before = migrate(root, importer, exporter)
    # Prove a pre-cutover rollback on a byte-identical copy, never reopen the source.
    oracle = shutil.copytree(source, root / "oracle")
    expect(hashes(oracle), before, "rollback copy")
    expect(cli(old, oracle / "hub", "tip", "main"), published, "rollback tip")
    expect(cli(old, oracle / "hub", *adopt), published, "rollback replay")

    def compare(*args, db="hub"):
        expected = cli(old, oracle / db, *args)
        actual = cli(new, root / "new" / db, *args)
        expect(actual, expected, args)
        return actual

    for task in ("main", "work", "topic"):
        compare("tip", task)
    compare("show", head)
    compare("diff", base["head"], head)
    compare("file-log", head, "src/c")
    identity = compare("file-id", head, "src/c")
    expect(
        identity["file_id"],
        compare("file-id", base["head"], "src/a")["file_id"],
        "move identity",
    )
    compare("successors", tip["head"])
    compare("candidate", candidate)
    compare("proof", proof)
    expect(compare(*record), base, "record replay")
    expect(compare(*rewrite), rewritten, "rewrite replay")
    expect(compare(*submit)["adopted"], published, "submission replay")
    expect(compare(*adopt), published, "publication replay")
    expect(compare("status", "main", "second")["adopted"], None, "pending receipt")
    batch = compare("ready-batch", "main")
    expect(batch["included"], ["second"], "ready queue")
    fresh = compare(
        "verify", batch["candidate"], "later", "--", "/bin/test", "-s", "later"
    )
    adopted = compare("adopt", fresh, "publish-second")
    expect(compare("status", "main", "second")["adopted"], adopted, "fresh publication")
    compare("audit", adopted["head"])

    def sync(binary, stores):
        return cli(binary, stores / "terminal", "sync", stores / "hub", head, "pull")

    for replay in (False, True):
        report = sync(new, root / "new")
        expect(report, sync(old, oracle), "resume sync")
        expect(report["complete"], True, "complete sync")
        expect(report["replay"], replay, "sync replay")
        expect(
            report["transferred"], 0 if replay else paused["remaining"], "resume cursor"
        )
    compare("audit", head, db="terminal")
    compare("file-id", head, "src/c", db="terminal")

    # Race two CLI processes at the same imported generation. Apply only the
    # winner to the old copy, then compare replays and stale writes on both.
    (work / "cfg").write_bytes(b"different\n")
    write = ("record-fast", "work", head, str(rewritten["generation"]), work)
    requests = [(*write, key, key, "cfg") for key in ("race-a", "race-b")]
    converted = root / "new" / "hub"

    def compete(args):
        return subprocess.run(
            [new, "--db", converted, *args],
            capture_output=True,
            check=False,
            timeout=90,
        )

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(compete, requests))
    winners = [i for i, result in enumerate(results) if result.returncode == 0]
    expect(len(winners), 1, "single successful writer")
    won = winners[0]
    expect(b"stale tip" in results[1 - won].stderr, True, "conflict")
    result = json.loads(results[won].stdout)
    expect(result["generation"], rewritten["generation"] + 1, "single advance")
    expect(compare(*requests[won]), result, "winner replay")
    for db, binary in [(converted, new), (oracle / "hub", old)]:
        cli(binary, db, *requests[1 - won], failure="stale tip")
    expect(compare("tip", "work"), result, "stable after conflict")
    compare("audit", result["head"])
    expect(hashes(source), before, "source unchanged")
    print(
        "Verified b9f5377 migration, interruption/retry, receipts, identity, queue, terminal sync and racing writers:",
        before,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--importer", type=Path, required=True)
    parser.add_argument(
        "--scratch", type=Path, required=True, help="existing isolated workspace"
    )
    args = parser.parse_args()
    new, importer = args.cli.resolve(strict=True), args.importer.resolve(strict=True)
    scratch = args.scratch.resolve(strict=True)
    if not scratch.is_dir() or shutil.disk_usage(scratch).free < 20 * 1024**3:
        parser.error("requires a scratch directory with at least 20 GiB free")
    with tempfile.TemporaryDirectory(dir=scratch, prefix="verify-v2-") as tmp:
        root = Path(tmp)
        os.environ.update(
            TMPDIR=tmp,
            CARGO_TARGET_DIR=str(root / "target"),
            CARGO_BUILD_BUILD_DIR=str(root / "build"),
            CARGO_PROFILE_DEV_DEBUG="0",
        )
        exporter = build(root, with_cli=True)
        verify(root, root / "target/debug/tabula-rasa", new, importer, exporter)
    expect(root.exists(), False, "scratch cleanup")


if __name__ == "__main__":
    main()
