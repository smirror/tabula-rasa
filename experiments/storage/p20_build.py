"""Build the archived P20 comparison and emit the adjacent .build.json record."""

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
from contextlib import ExitStack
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
    return storage, hashlib.sha256(data).hexdigest()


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


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def source_digest(root):
    # Include the patched archive and checkout overlay, even for uncommitted inputs.
    files = {
        str(path.relative_to(root)): digest(path)
        for path in sorted(root.rglob("*"))
        if path.is_file()
    }
    return hashlib.sha256(json.dumps(files).encode()).hexdigest()


def meter_dependency(binary):
    listing = subprocess.check_output(
        ["/usr/bin/otool", "-L", binary], text=True, timeout=30
    )
    names = (
        line.lstrip().rpartition(" (compatibility version ")[0]
        for line in listing.splitlines()[1:]
    )
    (meter,) = [
        name
        for name in names
        if name.endswith(("/libselection_meter.dylib", ".meter.dylib"))
    ]
    return meter


def copy_new(src, dst, cleanup):
    with src.open("rb") as reader, dst.open("xb") as writer:
        cleanup.callback(dst.unlink, missing_ok=True)
        shutil.copyfileobj(reader, writer)
        os.fchmod(writer.fileno(), os.fstat(reader.fileno()).st_mode & 0o777)


def install(output, meter, cleanup):
    binary = TARGET / "release/p9-storage"
    copy_new(binary, output, cleanup)
    old = Path(meter_dependency(output))
    if (
        old.name != "libselection_meter.dylib"
        or not old.is_absolute()
        or not old.resolve().is_relative_to((TARGET / "release/build").resolve())
    ):
        raise ValueError(f"unexpected meter location: {old}")
    copy_new(old, meter, cleanup)
    new = f"@executable_path/{meter.name}"
    for command in (
        ["/usr/bin/install_name_tool", "-change", old, new, output],
        ["/usr/bin/codesign", "--force", "--sign", "-", output],
    ):
        subprocess.run(command, check=True, stdout=subprocess.PIPE, timeout=30)
    if meter_dependency(output) != new:
        raise ValueError("meter relocation failed")
    info = subprocess.check_output([output, "--selection-info"], timeout=30)
    if json.loads(info).get("p20_archive") is not True:
        raise ValueError("not a P20 archive build")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new P20 executable path")
    parser.add_argument("--scratch", type=Path, help="existing dedicated scratch root")
    parser.add_argument(
        "--rocks-maintenance",
        action="store_true",
        help="separate 2 MiB write-buffer probe",
    )
    parser.add_argument(
        "--intervals",
        action="store_true",
        help="synchronized RocksDB long diagnostic only",
    )
    args = parser.parse_args()
    if args.intervals and not (args.rocks_maintenance and args.scratch):
        parser.error("--intervals requires --rocks-maintenance and --scratch")
    output = args.output.absolute()
    scratch = args.scratch.resolve(strict=True) if args.scratch else ROOT / "target/p9"
    if args.scratch and not scratch.is_dir():
        parser.error("scratch is not a directory")
    meter = Path(f"{output}.meter.dylib")
    record = Path(f"{output}.build.json")
    if not output.parent.is_dir() or any(
        os.path.lexists(path) for path in (output, meter, record)
    ):
        parser.error("output and sidecars must be new files in an existing directory")
    source_commit = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, timeout=30
    ).strip()
    with tempfile.TemporaryDirectory(prefix="p20-", dir=TARGET.parent) as tmp:
        root = Path(tmp)
        storage, archive_sha256 = stage(root)
        diff = prepare_lock(root, storage)
        source_sha256 = source_digest(root)
        lock = (storage / "Cargo.lock").read_bytes()
        env = dict(
            os.environ,
            SELECTION_P20="1",
            SELECTION_SCRATCH=str(scratch),
            SELECTION_ROCKS_MAINTENANCE="1" if args.rocks_maintenance else "0",
            SELECTION_INTERVALS="1" if args.intervals else "0",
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
    with ExitStack() as cleanup:
        install(output, meter, cleanup)
        result = json.dumps(
            {
                "root": PIN,
                "archive_sha256": archive_sha256,
                "source_commit": source_commit,
                "scratch": str(scratch),
                "rocks_maintenance": args.rocks_maintenance,
                "intervals": args.intervals,
                "source_sha256": source_sha256,
                "output": str(output),
                "sha256": digest(output),
                "meter_path": str(meter),
                "meter_sha256": digest(meter),
                "lock": lock.decode(),
                "lock_sha256": hashlib.sha256(lock).hexdigest(),
                "lock_diff": diff,
            }
        )
        with record.open("x") as f:
            cleanup.callback(record.unlink, missing_ok=True)
            f.write(result + "\n")
        cleanup.pop_all()
    print(result)


if __name__ == "__main__":
    main()
