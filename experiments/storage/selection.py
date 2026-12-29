"""Run one bounded matrix slice; persist evidence, never reuse a writer for audit."""

import argparse
import hashlib
import itertools
import json
import os
import platform
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TMP = ROOT / "target/p9"
MODES = [
    "sqlite",
    "sqlite-full",
    "fjall",
    "fjall-group",
    "redb",
    "log",
    "log-group",
    "p20",
    "rocksdb",
    "lmdb",
]
GROUPS = ("fjall-group", "log-group")
WIDTHS = (1, 4, 8, 16, 32)


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def execute(exe, spec, action, cwd):
    p = subprocess.run(
        [exe, "--selection", json.dumps(dict(spec, action=action))],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(p.stdout)


def trials(args):
    if args.phase == "pilot":
        shapes = [(4000, 2, 2, 4)]
    elif args.phase == "sync":
        shapes = [(40000, 2, 1, 32)]
    elif args.phase == "tune":
        shapes = [(40000, 2, w, 64) for w in (1, 16, 32)]
    elif args.phase == "scale":
        shapes = [(n, k, 1, 448) for n, k in itertools.product([4000, 400000], [1, 10])]
    elif args.phase == "long":
        shapes = [(40000, 2, 4, 4096)]
    else:
        shapes = [(40000, 2, w, 448) for w in WIDTHS]
    configs = json.loads(args.settings.read_text()) if args.settings else {}
    for n, k, w, steps in shapes:
        if args.width and w != args.width:
            continue
        cases = []
        for mode in args.modes:
            if args.phase == "tune":
                settings = [(1, 0)] + list(
                    itertools.product((4, 16, 32), (0, 100, 300))
                )
            elif mode in GROUPS and args.phase not in ("pilot", "sync"):
                settings = [configs[mode]]
            else:
                settings = [(16, 0)] if mode in GROUPS else [(1, 0)]
            for limit, wait_us in settings:
                for independent in args.layout:
                    cases.append(
                        {
                            "n": n,
                            "k": k,
                            "w": w,
                            "steps": steps,
                            "mode": mode,
                            "independent": independent,
                            "limit": limit,
                            "wait_us": wait_us,
                        }
                    )
        yield cases


def scratch():
    return tempfile.TemporaryDirectory(prefix="storage-tmp-", dir=TMP)


def run(args, save):
    for cases in trials(args):
        with scratch() as fixture:
            meta = execute(args.bin, cases[0], "prepare", fixture)
            save(dict(event="fixture", spec=cases[0], **meta))
            for rnd in range(1, 2 if args.phase == "pilot" else 4):
                order = (
                    cases
                    if rnd == 1
                    else list(reversed(cases))
                    if rnd == 2
                    else cases[1:] + cases[:1]
                )
                for spec in order:
                    if shutil.disk_usage(TMP).free < 20 * 1024**3:
                        raise RuntimeError("low scratch space")
                    t = time.monotonic()
                    save(
                        {
                            "event": "start",
                            "round": rnd,
                            "spec": spec,
                            "load": os.getloadavg(),
                        }
                    )
                    with scratch() as cell:
                        os.link(Path(fixture) / "input", Path(cell) / "input")
                        record = execute(args.bin, spec, "measure", cell)
                        audit = execute(args.bin, spec, "audit", cell)
                        if not (
                            audit["verified"]
                            and record["sha256"] == audit["sha256"] == meta["sha256"]
                            and record["records"] == spec["w"] * spec["steps"]
                            and [len(s) for s in record["samples_ns"]]
                            == [spec["steps"]] * spec["w"]
                        ):
                            raise ValueError("cell verification failed")
                        save(
                            dict(
                                event="cell",
                                spec=spec,
                                round=rnd,
                                wall_s=time.monotonic() - t,
                                **(record | audit),
                            )
                        )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("bin", type=Path)
    p.add_argument(
        "phase", choices=["pilot", "sync", "tune", "common", "long", "scale"]
    )
    p.add_argument("output", type=Path)
    p.add_argument("--width", type=int, choices=WIDTHS)
    p.add_argument("--modes", nargs="+", choices=MODES)
    p.add_argument("--layout", choices=["shared", "independent", "both"])
    p.add_argument(
        "--settings", type=Path, help="selected group settings: mode -> [limit,wait_us]"
    )
    args = p.parse_args()
    args.bin = args.bin.resolve(strict=True)
    args.modes = args.modes or (GROUPS if args.phase == "tune" else MODES)
    args.layout = {"both": [False, True], "shared": [False], "independent": [True]}[
        args.layout or ("shared" if args.phase in ("tune", "long") else "both")
    ]
    if args.phase == "tune" and (
        args.layout != [False] or set(args.modes) - set(GROUPS)
    ):
        p.error("tuning requires shared group writers")
    if not list(trials(args)):
        p.error("no matching cells")
    TMP.mkdir(parents=True, exist_ok=True)
    with args.output.open("x") as f:

        def save(row):
            print(json.dumps(row, separators=(",", ":")), file=f, flush=True)

        save(
            {
                "event": "run",
                "os": platform.platform(),
                "phase": args.phase,
                "bin_sha256": digest(args.bin),
                "commit": subprocess.check_output(
                    ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True
                ).strip(),
                "lock": digest(Path(__file__).with_name("Cargo.lock")),
                "started": time.time(),
            }
        )
        try:
            run(args, save)
        except subprocess.CalledProcessError as e:
            save({"event": "failure", "code": e.returncode, "stderr": e.stderr[-3000:]})
            raise SystemExit(e.stderr[-1000:]) from e
        save({"event": "end", "finished": time.time()})


if __name__ == "__main__":
    main()
