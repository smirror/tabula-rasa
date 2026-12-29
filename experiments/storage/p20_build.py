"""Build the archived P20 comparison; redirect stdout to keep the JSON build record."""

import argparse
import difflib
import hashlib
import io
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

import tomllib

STORAGE = Path(__file__).resolve().parent
ROOT = STORAGE.parents[1]
PIN = "d70c7aa912206d78539638e3da12ef901f5f64d0"
TARGET = ROOT / "target/selection/cargo"
ACCESSOR = """    pub fn audit_keys(&self) -> impl Iterator<Item = &[u8]> {
        self.index.values.keys().map(Vec::as_slice)
    }

"""


def stage(root):
    data = subprocess.check_output(
        ["git", "--no-replace-objects", "archive", "--format=tar", PIN],
        cwd=ROOT,
        env={**os.environ, "GIT_NO_LAZY_FETCH": "1"},
    )
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as archive:
        if any(not (m.isfile() or m.isdir()) for m in archive):
            raise ValueError("unexpected link or special archive entry")
        archive.extractall(root, filter="data")

    segment = root / "src/segment.rs"
    source = segment.read_text()
    anchor = "impl Transaction<'_> {\n"
    if source.count(anchor) != 1:
        raise ValueError("unexpected Transaction implementation")
    segment.write_text(source.replace(anchor, anchor + ACCESSOR))

    storage = root / "experiments/storage"
    shutil.rmtree(storage)
    shutil.copytree(
        STORAGE, storage, ignore=shutil.ignore_patterns("target", "__pycache__")
    )
    return storage


def root_deps(lock):
    (package,) = [
        p for p in tomllib.loads(lock)["package"] if p["name"] == "tabula-rasa"
    ]
    return package["dependencies"]


def prepare_lock(root, storage):
    path = storage / "Cargo.lock"
    before = path.read_text()
    expected = root_deps((root / "Cargo.lock").read_text())
    actual = root_deps(before)
    after = before
    if actual != expected:
        extra = [d for d in expected if d.startswith("getrandom 0.4.") or d == "libc"]
        if len(extra) != 2 or actual != [d for d in expected if d not in extra]:
            changes = difflib.ndiff(actual, expected)
            raise ValueError(
                "unexpected tabula-rasa lock changes:\n" + "\n".join(changes)
            )
        pos = before.index(' "rusqlite",\n', before.index('name = "tabula-rasa"'))
        after = before[:pos] + "".join(f' "{d}",\n' for d in extra) + before[pos:]
        if root_deps(after) != expected:
            raise ValueError("unexpected lock layout")
        path.write_text(after)
    return "".join(
        difflib.unified_diff(
            before.splitlines(True),
            after.splitlines(True),
            "checkout/Cargo.lock",
            "archive/Cargo.lock",
        )
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new P20 executable path")
    output = parser.parse_args().output.absolute()
    if os.path.lexists(output) or not output.parent.is_dir():
        parser.error("output must be a new file in an existing directory")
    with tempfile.TemporaryDirectory(prefix="p20-", dir=TARGET.parent) as tmp:
        root = Path(tmp)
        storage = stage(root)
        diff = prepare_lock(root, storage)
        lock = (storage / "Cargo.lock").read_bytes()
        env = dict(
            os.environ,
            SELECTION_P20="1",
            SELECTION_SCRATCH=str(ROOT / "target/p9"),
            CARGO_TARGET_DIR=str(TARGET),
            LIBCLANG_PATH="/opt/homebrew/opt/llvm/lib",
        )
        subprocess.run(
            [
                "cargo",
                "build",
                "--bin",
                "p9-storage",
                "--features",
                "selection,sync-meter",
                "--offline",
                "--locked",
                "-j2",
                "--release",
            ],
            cwd=storage,
            env=env,
            check=True,
        )
        if (storage / "Cargo.lock").read_bytes() != lock:
            raise ValueError("lock changed during build")
        binary = TARGET / "release/p9-storage"
        with binary.open("rb") as src, output.open("xb") as dst:
            shutil.copyfileobj(src, dst)
            os.fchmod(dst.fileno(), binary.stat().st_mode & 0o777)
        with output.open("rb") as exe:
            digest = hashlib.file_digest(exe, "sha256").hexdigest()
        print(
            json.dumps(
                {
                    "root": PIN,
                    "output": str(output),
                    "sha256": digest,
                    "lock_sha256": hashlib.sha256(lock).hexdigest(),
                    "lock_diff": diff,
                }
            )
        )


if __name__ == "__main__":
    main()
