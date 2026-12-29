"""Serial P16/P17/P19 representative reruns; never append to a previous result.

Build release p16_batch and p9_record and save the two CLI variants first.
Each phase is optional so a load-guard stop can be retried in a new directory
without remeasuring unrelated inputs. No pilot data or thresholds are written.
"""

import argparse
import hashlib
import json
import os
import shutil
import signal
import statistics as st
import subprocess
import sys
import tempfile
import time
from contextlib import suppress
from pathlib import Path

from p19_report import read, trial

ROOT = Path(__file__).resolve().parents[1]
ARCHIVE = ROOT / "target/p19"


def guard(root=ARCHIVE):
    load = os.getloadavg()[0]
    free = shutil.disk_usage(root).free
    cpus = os.cpu_count() or 1
    limit = min(14, cpus)
    allowed = load < limit and free > 10 * 2**30
    sample = {
        "time_ns": time.time_ns(),
        "cpu_count": cpus,
        "limit": limit,
        "load1": load,
        "free_bytes": free,
        "allowed": allowed,
    }
    if log := os.environ.get("P19_GUARD_LOG"):
        with Path(log).open("a") as f:
            print(json.dumps(sample), file=f)
    if not allowed:
        raise RuntimeError(
            f"resource stop before next phase: load={load:.2f} free_GiB={free // 2**30}"
        )
    return sample


def run_wave(cmd, timeout, **options):
    # The driver cannot clean up Lab.open() if it is killed. Keep the outer
    # temporary directory and the fresh process group under the caller's control.
    with (
        tempfile.TemporaryDirectory(dir=ARCHIVE) as scratch,
        subprocess.Popen(
            [*cmd, "--trial-parent", scratch], start_new_session=True, **options
        ) as child,
    ):
        try:
            code = child.wait(timeout=timeout)
        except BaseException:
            # Signal only this trial's group, including CLI and hub children.
            with suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGKILL)
            child.wait()
            raise
        if code:
            raise subprocess.CalledProcessError(code, cmd)


def run(log, script, *args, timeout=480, stats=False):
    guard()
    env = dict(os.environ, TMPDIR=str(ARCHIVE))
    for key in ("TABULA_TRIAL_FRAMES", "TABULA_TRIAL_STATS"):
        env.pop(key, None)
    if stats:
        env["TABULA_TRIAL_STATS"] = "1"
    with log.open("xb") as out, log.with_suffix(".err").open("xb") as err:
        cmd = [sys.executable, "-B", ROOT / "tools" / script, *args]
        options = {"cwd": ROOT, "env": env, "stdout": out, "stderr": err}
        if script == "p19_mixed.py":
            run_wave(cmd, timeout, **options)
        else:
            subprocess.run(cmd, check=True, timeout=timeout, **options)


def mixed(out, initial, fast, isolated_submit=False):
    pairs = []
    metrics = {m: [] for m in ("initial", "fast")}
    for i in range(7):
        pair = {"trial": i}
        for mode in ["initial", "fast"] if i % 2 == 0 else ["fast", "initial"]:
            f = out / f"16-{i}-{mode}.json"
            b, flags = (initial, ["--initial"]) if mode == "initial" else (fast, [])
            run(
                f.with_suffix(".txt"),
                "p19_mixed.py",
                f,
                b,
                "--width",
                "16",
                *(["--isolated-submit"] if isolated_submit else []),
                *flags,
                timeout=90,
            )
            d = read(f)
            rows = d["rows"]
            overlap = min(row["accepted"] for row in rows) - max(
                row["start_submit"] for row in rows
            )
            wave = d["waves"][0]
            assert wave["launch"] == ("spawn" if isolated_submit else "thread")
            assert wave["submit_overlap_us"] == overlap > 0
            if isolated_submit:
                calls = [c for c in d["calls"] if c["op"] == "hub submit"]
                assert len(calls) == len({c["who"] for c in calls}) == 16
                cli_overlap = min(c["start_us"] + c["elapsed_us"] for c in calls) - max(
                    c["start_us"] for c in calls
                )
                assert wave["submit_cli_overlap_us"] == cli_overlap > 0
            assert d["deadline_ms"] == 1100 and d["full_restore"]
            assert d["sha256"] == hashlib.sha256(b.read_bytes()).hexdigest()
            r = trial(d)
            assert all(
                s["checks"] == 1
                and s["rechecks"] == 0
                and s["confirmed"] >= s["adopted"]
                for s in rows
            )
            assert len({s["candidate_group"] for s in rows}) == 8
            v = [s["adopted"] - s["start_submit"] for s in rows]
            assert len(v) == 16 and max(v) == r["all_successful_us_95"]
            pair[mode] = {
                "launch": wave["launch"],
                "overlap_us": overlap,
                "start_skew_us": wave["submit_start_skew_us"],
                "cli_overlap_us": wave["submit_cli_overlap_us"],
                "submitted": len(v),
                "adopted": sum(s["confirmed"] >= s["adopted"] for s in rows),
                "p95_us": max(v),
                "within_1100ms": sum(t <= 1100000 for t in v),
            }
            metrics[mode].append(r)
        pair["ratio"] = pair["fast"]["p95_us"] / pair["initial"]["p95_us"]
        pairs.append(pair)
    summary = {"pairs": pairs}
    for k in (
        "all_successful_us_95",
        "independent_successful_us_50",
        "independent_successful_us_95",
        "within",
        "rate",
    ):
        a, b = ([r[k] for r in metrics[m]] for m in ["initial", "fast"])
        summary[k] = [
            st.median(a),
            st.median(b),
            st.median(y / x for x, y in zip(a, b, strict=True)),
            sum(x > y for x, y in zip(a, b, strict=True)),
            [sum(a), sum(b)] if k == "within" else None,
        ]
    with (out / "mixed-summary.json").open("x") as f:
        json.dump(summary, f, indent=2)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("name", help="new result directory name directly under target/p19")
    p.add_argument("normal", type=Path)
    p.add_argument("trials", type=Path)
    phases = ["retry", "latency", "mixed", "record"]
    p.add_argument("--phase", choices=phases, action="append")
    p.add_argument(
        "--isolated-submit",
        action="store_true",
        help="use independent W16 launchers on both sides of all pairs",
    )
    args = p.parse_args()
    if not __debug__ or not args.name.replace("-", "").isalnum():
        p.error("use Python assertions and a new alphanumeric or hyphenated name")
    normal = args.normal.resolve(strict=True)
    fast = args.trials.resolve(strict=True)
    out = ARCHIVE / args.name
    record = ARCHIVE / (args.name + "-record")
    initial = ARCHIVE / "p17-initial/trials"
    base = ARCHIVE / "base"
    batch = ROOT / "target/release/examples/p16_batch"
    if record.exists():
        p.error("record output exists")
    guard()
    out.mkdir(mode=0o700)

    def hashes():
        return {
            str(b.name): hashlib.sha256(b.read_bytes()).hexdigest()
            for b in [normal, fast, batch]
        }

    before = hashes()
    with (out / "binaries.json").open("x") as f:
        json.dump(before, f)
    for phase in args.phase or phases:
        if phase == "retry":
            run(
                out / "retry.txt",
                "p16_trials.py",
                out / "retry",
                "12",
                f"base={base}/p16_batch",
                *[
                    f"{key}={batch}:{key}"
                    for key in [
                        "calc",
                        "full",
                        "closed-full",
                        "closed-calc",
                        "closed-reuse",
                    ]
                ],
            )
            run(out / "retry/report.json", "p16_report.py", out / "retry")
        elif phase == "latency":
            run(
                out / "latency.txt",
                "p17_latency.py",
                out / "latency",
                "12",
                f"initial={initial}",
                f"fast={fast}",
                f"p15={base}/tabula-rasa",
                f"local={normal}",
                stats=True,
            )
        elif phase == "mixed":
            mixed(out, initial, fast, args.isolated_submit)
        else:
            run(out / "record.txt", "p19_record.py", record, "--reps", "9")
            raw = (record / "report.json").read_bytes()
            data = {
                k: v["paired_working_over_base"]["median"]
                for k, v in json.loads(raw)["summary"]["16"].items()
                if k == "records_s" or ".elapsed_us.p" in k and "per" not in k
            }
            with (out / "record16.json").open("x") as f:
                json.dump(
                    {
                        "source_sha256": hashlib.sha256(raw).hexdigest(),
                        "paired_medians": data,
                    },
                    f,
                )
        assert before == hashes()
        print(phase, "done", flush=True)


if __name__ == "__main__":
    main()
