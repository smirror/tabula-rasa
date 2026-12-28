"""Build the two P8 controls from local Git objects, without changing the checkout."""
import io
import os
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target/p9"
P8 = "2ef86a48b815c21eb556fcf482b151f5a1754637"
PILOT = "b1aa862"


def instrument(root):
    # Instrument only the auxiliary control. The primary gate uses untouched P8.
    store = root / "src/store.rs"
    text = store.read_text()
    assert text.count("pub lock_wait_us: u64,") == 1
    store.write_text(text.replace("pub lock_wait_us: u64,", "pub lock_wait_us: u64, pub record_lock_us: u64,"))
    record = root / "src/record.rs"
    text = record.read_text()
    for needle, suffix in [
        ("let tx = self.write()?;", "let held = std::time::Instant::now();"),
        ("tx.commit()?;", "self.count(|s| s.record_lock_us += held.elapsed().as_micros() as u64);"),
    ]:
        assert text.count(needle) == 1
        text = text.replace(needle, f"{needle}\n        {suffix}")
    record.write_text(text)
    harness = root / "examples/p9_record.rs"
    text = harness.read_text()
    needle = 'let source = Repo::init(tmp.path().join("source"))?;\n    let base = seed(&source, cell.n)?;'
    assert text.count(needle) == 1
    harness.write_text(text.replace(needle, '''let path = std::env::var_os("P9_SEED").map(PathBuf::from)
        .unwrap_or_else(||tmp.path().join("source"));
    let existing = path.exists();
    let source = if existing {Repo::open(path)?} else {Repo::init(path)?};
    let base = if existing {source.tip("work")?.head} else {seed(&source, cell.n)?};'''))


def main():
    OUT.mkdir(exist_ok=True, parents=True)
    subprocess.run(["git", "diff", "--exit-code", P8, PILOT, "--", "src", "Cargo.toml", "Cargo.lock"], cwd=ROOT, check=True)
    archive = subprocess.run(["git", "archive", PILOT, "src", "Cargo.toml", "Cargo.lock", "examples/p9_record.rs"],
                             cwd=ROOT, capture_output=True, check=True).stdout
    outputs = ("reference-cli", "reference-record", "reference-extra")
    if any((OUT / name).exists() for name in outputs):
        raise FileExistsError("preserve existing controls; use a clean target/p9")
    with tempfile.TemporaryDirectory(dir=OUT) as tmp:
        root = Path(tmp)
        with tarfile.open(fileobj=io.BytesIO(archive)) as source:
            source.extractall(root, filter="data")
        for extra in (False, True):
            if extra:
                instrument(root)
            subprocess.run(["cargo", "build", "--locked", "--offline", "--release", "--bins", "--example", "p9_record"],
                           cwd=root, env={**os.environ, "TMPDIR":tmp, "CARGO_TARGET_DIR":str(root / "target")}, check=True)
            release = root / "target/release"
            if not extra:
                shutil.copy2(release / "tabula-rasa", OUT / outputs[0])
            shutil.copy2(release / "examples/p9_record", OUT / outputs[1 + int(extra)])
    assert not root.exists()


if __name__ == "__main__":
    main()
