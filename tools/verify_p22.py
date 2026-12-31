"""Replay and publish a real pre-ACK v3 submission on a closed store's copy."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def store_hash(root):
    files = {
        str(p.relative_to(root)): sha256(p) for p in root.rglob("*") if p.is_file()
    }
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def trial(root, old, new, checks):
    original, copy = root / "original", root / "copy"
    env = dict(os.environ, TMPDIR=str(root))

    def expect(label, expected, actual):
        checks[label] = {"expected": expected, "actual": actual}
        if expected != actual:
            raise AssertionError(label)

    def run(binary, db, *args):
        output = subprocess.check_output(
            [binary, "--db", db, *args], cwd=root, env=env, timeout=60
        )
        return json.loads(output) if output.strip() else None

    def before(*args):
        return run(old, original, *args)

    def after(*args):
        return run(new, copy, *args)

    before("init")
    initial = before("tip", "main")
    edit = root / "edit"
    edit.mkdir()
    (edit / "doc").write_bytes(b"original")
    plan = before("check", "work", "edit", "doc")
    (root / "plan").write_text(json.dumps(plan))
    work = before("record", "plan", "edit", "one", "first")
    submit = ("submit", "main", work["head"], "entry")
    status = ("status", "main", "entry")
    pending = {
        "target": "main",
        "submission": {"request": "entry", "source": work["head"], "after": []},
        "adopted": None,
    }
    expect("old submit", pending, before(*submit))
    expect("old status", pending, before(*status))
    # The dependent arrives first and names its dependencies out of order.
    heads = {}
    for name in ("other", "last"):
        before("branch", name, initial["head"])
        (root / name).mkdir()
        (root / name / name).write_text(name)
        plan = before("check", name, name, name)
        (root / f"{name}-plan").write_text(json.dumps(plan))
        heads[name] = before("record", f"{name}-plan", name, name, name)["head"]
    late = ("submit", "main", heads["last"], "last")
    late += ("--after", "other", "--after", "entry")
    dependent = {
        "target": "main",
        "submission": {
            "request": "last",
            "source": heads["last"],
            "after": ["entry", "other"],
        },
        "adopted": None,
    }
    expect("old dependent submit", dependent, before(*late))
    before("submit", "main", heads["other"], "other")
    expect(
        "old marker",
        "Tabula Rasa 3; pending-index; sync-wal\n",
        (original / "TABULA").read_text(),
    )
    expect("old ACK present", False, (original / "TABULA-ACK").exists())

    # Each CLI process exits before the next step. Never reopen the original.
    saved = store_hash(original)
    shutil.copytree(original, copy)
    expect("closed copy", saved, store_hash(copy))
    try:
        expect("pending status", pending, after(*status))
        expect("pending replay", pending, after(*submit))
        expect("work", work, after("tip", "work"))
        expect("dependent replay", dependent, after(*late))
        batch = after("batch", "main", "--limit", "1")
        expect("included", ["entry"], batch["included"])
        proof = after(
            "verify",
            batch["candidate"],
            "doc",
            "--",
            "/bin/sh",
            "-ec",
            'test "$(cat doc)" = original',
        )
        expect("before adoption", initial, after("tip", "main"))
        expect("verified status", pending, after(*status))
        # This single change fast-forwards main to the original source ID.
        tip = {"head": work["head"], "generation": initial["generation"] + 1}
        published = dict(pending, adopted=tip)
        adopt = ("adopt", proof, "publish")
        expect("adopt", tip, after(*adopt))
        expect("published status", published, after(*status))
        expect("adopt replay", tip, after(*adopt))
        expect("published replay", published, after(*submit))
        expect("final status", published, after(*status))
        expect("final tip", tip, after("tip", "main"))
        after("restore-all", tip["head"], "restored")
        expect(
            "restored doc", "original", (root / "restored/doc").read_bytes().decode()
        )
        expect("dependent still pending", dependent, after("status", "main", "last"))
        batch = after("batch", "main")
        expect("dependent included", ["other", "last"], batch["included"])
        check = 'test "$(cat doc other last)" = originalotherlast'
        paths = ("doc", "other", "last")
        proof = after(
            "verify", batch["candidate"], *paths, "--", "/bin/sh", "-ec", check
        )
        final = after("adopt", proof, "publish-last")
        expect("dependent generation", tip["generation"] + 1, final["generation"])
        expect("dependent adopt replay", final, after("adopt", proof, "publish-last"))
        settled = dict(dependent, adopted=final)
        expect("dependent published replay", settled, after(*late))
        expect("first receipt unchanged", published, after(*status))
        expect("dependent final tip", final, after("tip", "main"))
    finally:
        expect("original unchanged", saved, store_hash(original))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for role in ("old", "new"):
        parser.add_argument(f"--{role}", required=True, type=Path)
        parser.add_argument(
            f"--{role}-revision", help="build label (CLI has no --version)"
        )
    args = parser.parse_args()
    report = {"checks": {}}
    try:
        old, new = args.old.resolve(strict=True), args.new.resolve(strict=True)
        report["old"] = {"revision": args.old_revision, "sha256": sha256(old)}
        report["new"] = {"revision": args.new_revision, "sha256": sha256(new)}
        if report["old"]["sha256"] == report["new"]["sha256"]:
            raise ValueError("expected two different CLI builds")
        with tempfile.TemporaryDirectory(prefix="p22-") as tmp:
            trial(Path(tmp).resolve(), old, new, report["checks"])
        report["ok"] = True
    except Exception as exc:
        report.update(ok=False, error=str(exc))
        raise
    finally:
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
