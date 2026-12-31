"""Opt-in process interruption trial on disposable CLI stores, not a CI timing gate."""

import argparse
import json
import os
import signal
import subprocess
import tempfile
import time
from pathlib import Path

MIB = 1024**2


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def trial(binary, root, threshold):
    env = dict(os.environ, TMPDIR=str(root))
    db = root / "db"
    command = [binary, "--db", "db"]

    def run(*args):
        output = subprocess.check_output(
            [*command, *args], cwd=root, env=env, timeout=60
        )
        return json.loads(output) if output.strip() else None

    edit = root / "edit"
    edit.mkdir()
    run("init")
    (edit / "x").write_bytes(b"first")
    (root / "a").write_text(json.dumps(run("check", "work", "edit", "x")))
    first = ["record", "a", "edit", "first", "first"]
    old = run(*first)
    ticket = run("submit", "main", old["head"], "saved")
    data = b"Z" * (8 * MIB)
    (edit / "y").write_bytes(data)
    (root / "b").write_text(json.dumps(run("check", "work", "edit", "y")))
    second = ["record", "b", "edit", "second", "second"]
    ack = (db / "TABULA-ACK").read_bytes()
    # Only terminate our own child. Reject a missed timing window instead of
    # treating an already-finished write as an interrupted append.
    with subprocess.Popen(
        [*command, *second], cwd=root, env=env, stdout=subprocess.DEVNULL
    ) as child:
        deadline = time.monotonic() + 30
        try:
            while child.poll() is None and time.monotonic() < deadline:
                try:
                    size = max((f.stat().st_size for f in db.glob("*.log")), default=0)
                except FileNotFoundError:  # WAL rotation while opening
                    continue
                if size >= threshold * MIB:
                    child.kill()
                    break
                time.sleep(0.0005)
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
    size = max(f.stat().st_size for f in db.glob("*.log"))
    require(child.returncode == -signal.SIGKILL, "child exited before interruption")
    require(threshold * MIB <= size < len(data), f"missed partial write: {size}")
    require((db / "TABULA-ACK").read_bytes() == ack, "ack advanced")
    require(run("tip", "work") == old, "wrong recovered tip")
    require(run("status", "main", "saved") == ticket, "lost submission receipt")
    require(run(*first) == old, "first replay changed")
    new = run(*second)
    require(new["generation"] == old["generation"] + 1, "wrong new generation")
    require(run(*second) == new == run("tip", "work"), "second replay changed")
    run("audit", new["head"])
    run("restore-all", new["head"], "restored")
    require((root / "restored/x").read_bytes() == b"first", "lost initial file")
    require((root / "restored/y").read_bytes() == data, "wrong second file")
    return {
        "wal_bytes": size,
        "recovered": old["generation"],
        "replayed": new["generation"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--scratch", required=True, type=Path)
    args = parser.parse_args()
    binary = args.cli.resolve(strict=True)
    for threshold in (1, 3, 5):
        with tempfile.TemporaryDirectory(dir=args.scratch, prefix="p21-wal-") as tmp:
            result = trial(binary, Path(tmp).resolve(), threshold)
        require(not Path(tmp).exists(), "trial cleanup failed")
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    main()
