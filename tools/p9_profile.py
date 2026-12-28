"""Attribute hash/index costs on disposable, instrumented copies, not the primary builds."""
import io
import json
import os
import signal
import statistics
import subprocess
import tarfile
import tempfile
from pathlib import Path

from p9_cost import OUT, ROOT, sample, stop
from p9_reference import PILOT

# The timer scopes nest. In particular node() includes checking the address.
PROBES = '''
thread_local! {
    pub(crate) static PROFILE: std::cell::Cell<[u64;6]>=const {std::cell::Cell::new([0;6])};
}
pub(crate) fn probe<T>(i:usize,run:impl FnOnce()->T)->T{
    let begin=std::time::Instant::now();
    let v=run();
    let ns=begin.elapsed().as_nanos() as u64;
    PROFILE.with(|s|{let mut p=s.get();p[i]+=1;p[i+1]+=ns;s.set(p)});
    v
}
'''


def wrap(text, name, slot):
    # Limit instrumentation to a unique, single-line signature.
    assert text.count(name) == 1, name
    start = text.index(name)
    indent = text[text.rfind("\n", 0, start) + 1:start]
    assert not indent.strip()
    body = text.index("{", start) + 1
    end = text.index("\n" + indent + "}", body)
    return text[:body] + f"crate::store::probe({slot},||{{" + text[body:end] + "})" + text[end:]


def profile(root, api, revision, directory):
    files = subprocess.run(["git", "archive", revision, "src", "Cargo.toml", "Cargo.lock", "examples/p9_record.rs"],
                           capture_output=True, cwd=ROOT, check=True).stdout
    with tarfile.open(fileobj=io.BytesIO(files)) as source:
        source.extractall(root, filter="data")
    store = root / "src/store.rs"
    text = wrap(store.read_text(), "pub(crate) fn digest(", 0)
    text = text.replace("pub lock_wait_us: u64,", "pub lock_wait_us: u64, pub probes: [u64;6],")
    needle = "pub fn take_stats(&self) -> Stats {"
    assert text.count(needle) == 1
    text = text.replace(needle, needle + "self.count(|s| s.probes=PROFILE.with(|p|p.take()));")
    store.write_text(text + PROBES)
    tree = root / "src/tree.rs"
    text = wrap(tree.read_text(), "pub(crate) fn node(", 2)
    tree.write_text(wrap(text, "pub(crate) fn " + ("patch(" if api == "p8" else "prepare_patch("), 4))
    subprocess.run(["cargo", "build", "--locked", "--offline", "--release", "--example", "p9_record"],
                   cwd=root, env={**os.environ, "TMPDIR": str(root), "CARGO_TARGET_DIR": str(root.parent / "build")}, check=True)
    binary = root.parent / "build/release/examples/p9_record"
    rows, _ = sample(directory, api, (4000, 2, 1), 0, 51, None, binary, revision)
    probes = [r["stats"]["probes"] for r in rows if not r["first"]]
    assert all(all(row) for row in probes)
    return [statistics.median(column) for column in zip(*probes, strict=True)]


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    signal.signal(signal.SIGTERM, stop)
    results = {}
    with tempfile.TemporaryDirectory(dir=OUT) as tmp:
        directory = Path(tmp)
        for api, ref in [("p8", PILOT), ("p9", "bcabe3c")]:
            root = directory / api
            root.mkdir()
            results[api] = profile(root, api, ref, directory)
    assert not directory.exists()
    print(json.dumps(results))
