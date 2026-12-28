"""Run from the repository root after building the release binaries (macOS)."""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path
from time import perf_counter_ns

BIN = Path("target/release").resolve()


def emit(**row):
    print(json.dumps(row), file=output, flush=True)


def run(*args, cwd, stdout=subprocess.PIPE):
    return subprocess.run(args, cwd=cwd, env=env, stdout=stdout, check=True).stdout


def scale(root, n):
    # One process per N so CPU time and peak RSS include seeding, checks and teardown.
    try:
        stats = subprocess.run(
            ["/usr/bin/time", "-lp", BIN / "examples/scale", str(n)],
            cwd=root,
            check=True,
            env=env,
            stdout=output,
            stderr=subprocess.PIPE,
            text=True,
        ).stderr
    except subprocess.CalledProcessError as error:
        print(error.stderr, file=sys.stderr)
        raise

    def field(pattern):
        return re.search(pattern, stats, re.MULTILINE)[1]

    emit(
        op="resources",
        n=n,
        user=float(field(r"^user\s+([0-9.]+)")),
        system=float(field(r"^sys\s+([0-9.]+)")),
        rss=int(field(r"(\d+)\s+maximum resident set size")),
    )


def controls(root):
    source = root / "seed"
    source.mkdir()
    run("git", "init", "-q", "-b", "main", cwd=source)
    run("git", "config", "uploadpack.allowFilter", "true", cwd=source)
    files = [f"docs/{i // 1000:03}/{i % 1000:03}" for i in range(4000)]
    for name in files:
        (source / name).parent.mkdir(exist_ok=True, parents=True)
        (source / name).write_text(name + "\n")
    run("git", "add", "docs", cwd=source)
    run("git", "commit", "-qm", "base", cwd=source)
    db = root / "db"
    cli = [BIN / "tabula-rasa", "--db", db]
    run(*cli, "init", cwd=root)
    receipt = root / "plan"
    receipt.write_bytes(run(*cli, "check", "work", source, *files, cwd=root))
    run(*cli, "record", receipt, source, "base", "seed", cwd=root)
    changed = files[:2]
    for name in ["git-wt", "git-sparse", "jj-sparse", "tabula-cli"]:
        path = root / name
        start = perf_counter_ns()
        if name == "git-wt":
            run("git", "worktree", "add", "-q", "--detach", path, "HEAD", cwd=source)
        elif name == "git-sparse":
            run(
                "git",
                "clone",
                "-q",
                "--filter=blob:none",
                "--no-checkout",
                source.as_uri(),
                path,
                cwd=root,
            )
            run("git", "sparse-checkout", "init", "--cone", "--sparse-index", cwd=path)
            run("git", "sparse-checkout", "set", "docs/000", cwd=path)
            run("git", "checkout", "-q", "--detach", cwd=path)
        elif name == "jj-sparse":
            run("jj", "git", "clone", "--no-colocate", str(source), str(path), cwd=root)
            run("jj", "sparse", "set", "--clear", "--add", "docs/000", cwd=path)
        else:
            run(*cli, "view", "work", path, *changed, cwd=root)
        init_us = (perf_counter_ns() - start) // 1000
        count = sum(p.is_file() for p in (path / "docs").rglob("*"))
        assert (
            count
            == {"git-wt": 4000, "git-sparse": 1000, "jj-sparse": 1000, "tabula-cli": 2}[
                name
            ]
        )
        emit(op="control-init", tool=name, files=count, us=init_us)
        for i in range(21):
            for p in changed:
                (path / p).write_text(f"w1-k2-0/{i}/{p}\n")
            start = perf_counter_ns()
            if name.startswith("git"):
                run("git", "status", "--porcelain", "--", *changed, cwd=path)
                run("git", "commit", "-qm", "measured", "--", *changed, cwd=path)
            elif name == "jj-sparse":
                run("jj", "status", cwd=path)
                run("jj", "commit", "--quiet", "-m", "measured", cwd=path)
            else:
                receipt.write_bytes(
                    run(*cli, "check", "work", path, *changed, cwd=root)
                )
                run(*cli, "record", receipt, path, f"op-{i}", "measured", cwd=root)
            emit(op="control", tool=name, i=i, us=(perf_counter_ns() - start) // 1000)
        if name.startswith("git"):
            assert run("git", "rev-list", "--count", "HEAD", cwd=path).strip() == b"22"
        elif name == "jj-sparse":
            assert (
                run(
                    "jj",
                    "log",
                    "--no-graph",
                    "-r",
                    "ancestors(@)",
                    "-T",
                    "description",
                    cwd=path,
                ).count(b"measured")
                == 21
            )
        else:
            assert json.loads(run(*cli, "tip", "work", cwd=root))["generation"] == 22


if __name__ == "__main__":
    out = Path(sys.argv[1])
    out.parent.mkdir(parents=True, exist_ok=True)
    with (
        out.open("x") as output,
        tempfile.TemporaryDirectory(prefix="tabula-measure-") as tmp,
    ):
        root = Path(tmp).resolve()
        env = {
            "HOME": str(root),
            "PATH": os.environ["PATH"],
            "TMPDIR": str(root),
            "LC_ALL": "C",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "bench",
            "GIT_COMMITTER_NAME": "bench",
            "GIT_AUTHOR_EMAIL": "bench@example.invalid",
            "GIT_COMMITTER_EMAIL": "bench@example.invalid",
            "JJ_USER": "bench",
            "JJ_EMAIL": "bench@example.invalid",
        }
        for arg in sys.argv[2:] or ["4000", "40000", "400000", "controls"]:
            if arg == "controls":
                controls(root)
            else:
                scale(root, int(arg))
            print("finished", arg, flush=True)
    assert not root.exists()
    print("scratch removed")
