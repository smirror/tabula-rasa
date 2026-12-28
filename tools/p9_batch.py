"""Pair the same release harness with P8/P9 or a specified baseline and current tree."""

import argparse
import hashlib
import io
import json
import math
import os
import platform
import shutil
import signal
import subprocess
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target/p9"
P8 = "2ef86a48b815c21eb556fcf482b151f5a1754637"
HARNESS = Path("examples/p9_batch.rs")
INPUTS = ("src", "Cargo.toml", "Cargo.lock")
CASES = [(w, mode) for w in (1, 4, 16) for mode in ("ordinary", "race", "burst", "mixed")
         if w > 1 or mode != "mixed"]


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def build(label, ref, scratch, out):
    source = scratch / label
    source.mkdir()
    revision = git("rev-parse", "--verify", f"{ref or 'HEAD'}^{{commit}}").decode().strip()
    if ref:
        archive = git("archive", revision, *INPUTS)
        with tarfile.open(fileobj=io.BytesIO(archive)) as tree:
            tree.extractall(source, filter="data")
    else:
        shutil.copytree(ROOT / "src", source / "src")
        for name in INPUTS[1:]:
            shutil.copy2(ROOT / name, source / name)
    (source / "examples").mkdir()
    shutil.copy2(scratch / HARNESS.name, source / HARNESS)
    files = [p for p in sorted(source.rglob("*")) if p.is_file()]
    hashes = {str(p.relative_to(source)): hashlib.sha256(p.read_bytes()).hexdigest() for p in files}
    subprocess.run(["cargo", "build", "--quiet", "--locked", "--offline", "--release",
                    "--example", HARNESS.stem], cwd=source, timeout=600, check=True,
                   env={**os.environ, "CARGO_TARGET_DIR": str(source / "target")})
    binary = out / label
    shutil.copy2(source / "target/release/examples" / HARNESS.stem, binary)
    return {"revision": revision, "working_tree": not ref, "inputs": hashes,
            "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}


def quantiles(values):
    ordered = sorted(values)
    return [ordered[math.ceil(len(ordered) * q / 100) - 1] for q in (50, 95, 100)] if ordered else None


def summarize(group):
    rows = [request for trial in group for request in trial["requests"]]
    adopted = [row for row in rows if row["adopted"]]
    pending = [row for row in rows if not row["adopted"]]
    n = len(adopted)
    wall = sum(t["wall_us"] for t in group)
    retries = [t["attempts"][1] for t in group if len(t["attempts"]) == 2]
    summary = {
        "trials": len(group), "submitted": len(rows), "adopted": n, "pending": len(pending),
        "min_peak_submits": min(t["peak_submits"] for t in group),
        "unrelated_adopted": sum(not r["shared"] for r in adopted),
        "adopted_per_s": round(n * 1e6 / wall, 2), "wall_us": wall,
        "submit_to_adopt_us": quantiles(r["elapsed_us"] for r in adopted),
        "pending_age_us": quantiles(r["elapsed_us"] for r in pending),
        "receipt_to_adopt_us": quantiles(r["after_receipt_us"] for r in adopted),
        "pending_after_receipt_us": quantiles(r["after_receipt_us"] for r in pending),
        "unrelated_us": quantiles(r["elapsed_us"] for r in adopted if not r["shared"]),
        "receipt_us": quantiles(r["receipt_us"] for r in rows),
        "submit_lock_us": quantiles(r["lock_us"] for r in rows),
        "queue_us": quantiles(r["queue_us"] for r in rows),
        "rebuilds": len(retries), "rebuilds_per_adopted": len(retries) / n,
        "first_batch_us": quantiles(t["attempts"][0]["batch_us"] for t in group),
        "retry_batch_us": quantiles(a["batch_us"] for a in retries),
        "reverify_us": quantiles(a["verify_us"] for a in retries),
    }
    if retries:
        summary["identify_us"] = quantiles(t["identify_us"] for t in group)
        for k in ("delete_us", "compact_us", "db_before", "db_after"):
            summary[k] = quantiles(t["recovery"][k] for t in group)
    # Unique inserts by stage. Divide summed integers by adopted receipts, not
    # by the number of publications. The competitor is outside this workload.
    stages = ("recorded", "competitor", "first", "retry", "generated", "stale", "retained",
              "outside_history", "in_history")
    kinds = {"blob", "node", "commit", "candidate", "verified"}
    kinds.update(k for t in group for stage in stages for k in t[stage])
    totals = {stage: {k: [sum(t[stage].get(k, [0, 0])[i] for t in group) for i in (0, 1)]
                      for k in sorted(kinds)} for stage in stages}
    totals["recorded_plus_generated"] = {
        k: [a + b for a, b in zip(totals["recorded"][k], totals["generated"][k])] for k in sorted(kinds)
    }
    for k in kinds:
        for a, b, total in (("first", "retry", "generated"), ("stale", "retained", "generated"),
                            ("outside_history", "in_history", "recorded_plus_generated")):
            if [x + y for x, y in zip(totals[a][k], totals[b][k])] != totals[total][k]:
                raise ValueError(f"inconsistent {total} {k}")
    summary["stale_bytes_per_adopted"] = sum(size for _, size in totals["stale"].values()) / n
    summary["totals"] = totals
    summary["per_adopted"] = {stage: {k: [x / n for x in pair] for k, pair in sums.items()}
                              for stage, sums in totals.items() if stage != "competitor"}
    return summary


def measure(out, scratch, runs, labels=("p8", "p9")):
    groups = {(label, w, mode): [] for label in labels for w, mode in CASES}
    with (out / "requests.jsonl").open("x") as raw:
        for i in range(runs):
            for label in (labels[::-1] if i % 2 else labels):
                with tempfile.TemporaryDirectory(dir=scratch) as tmp:
                    data = subprocess.check_output([out / label], cwd=tmp, timeout=180,
                                                   env={**os.environ, "TMPDIR": tmp})
                trials = [json.loads(line) for line in data.splitlines()]
                if [(t["w"], t["mode"]) for t in trials] != CASES:
                    raise ValueError("incomplete trial")
                for t in trials:
                    w, mode = t["w"], t["mode"]
                    if len(t["requests"]) != w or len(t["attempts"]) != 1 + (mode == "race"):
                        raise ValueError("wrong request/attempt count")
                    groups[label, w, mode].append(t)
                    print(json.dumps(dict(t, label=label, pair=i + 1)), file=raw, flush=True)
    return {f"{label}-{mode}-{w}": summarize(group) for (label, w, mode), group in groups.items()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--baseline", help="Compare this Git revision with the current tree instead of P8 vs P9")
    parser.add_argument("--p9-ref", "--current-ref", help="Git revision (default: current working tree)")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    OUT.mkdir(parents=True, exist_ok=True)
    out = Path(tempfile.mkdtemp(dir=OUT, prefix="batch-results-"))
    print(out, flush=True)
    meta = {"platform": platform.platform(), "rustc": subprocess.check_output(["rustc", "-V"], text=True).strip(),
            "runs": args.runs, "script_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest()}
    with tempfile.TemporaryDirectory(dir=OUT, prefix="batch-tmp-") as tmp:
        os.environ["TMPDIR"] = tmp
        scratch = Path(tmp)
        shutil.copy2(ROOT / HARNESS, scratch / HARNESS.name)
        labels = ("baseline", "current") if args.baseline else ("p8", "p9")
        for label, ref in ((labels[1], args.p9_ref), (labels[0], args.baseline or P8)):
            meta[label] = build(label, ref, scratch, out)
        (out / "versions.json").write_text(json.dumps(meta, indent=2) + "\n")
        summary = measure(out, scratch, args.runs, labels)
    if scratch.exists():
        raise RuntimeError("scratch not removed")
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    for case, s in summary.items():
        print(case, "adopted/pending", s["adopted"], s["pending"], "p50/p95/max us",
              s["submit_to_adopt_us"], "pending age us", s["pending_age_us"], "adopted/s", s["adopted_per_s"])


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    main()
