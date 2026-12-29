"""One live remote resolution, with a separate operator making the actual decision.

Start `setup DIR`, then `ask DIR` (in the decision maker's terminal),
`run DIR BINARY` in the coordinator, and `reply DIR ANSWER` once shown.
Only a synthetic, scoped conflict crosses these two private local FIFOs.
"""

import json
import os
import signal
import stat
import sys
import time
from pathlib import Path

from p16_service import Lab
from p17_flow import answer, publish


def now():
    return time.monotonic_ns() // 1000


def live(lab, root):
    seed = lab.seed({"check": b"ok", "notice": b"The desk is open weekdays."})["head"]
    lab.start()
    for who, msg in [
        ("b", b"The desk is open weekdays from 9 to 5."),
        ("a", b"The desk is open weekdays except public holidays."),
    ]:
        head = lab.work(who, seed, {"notice": msg})
        assert lab.rpc(who, "push", seed, head, "send")["complete"]
        lab.hub(who, "submit", head, "job")
        if who == "b":
            publish(lab, "hub/b/job", "first")
    before = now()
    conflict = lab.hub("a", "inspect", "job")["conflict"]
    choices = conflict["paths"]["notice"]
    required = {
        k: bytes(choices[k]["data"]).decode() for k in ("base", "left", "right")
    }
    with (root / "prompt").open("w") as out:
        shown = now()
        print(json.dumps(required), file=out, flush=True)
    with (root / "answer").open() as inp:
        text = inp.readline(240).strip()
    replied = now()
    assert all(word in text.lower() for word in ["weekday", "9", "5", "holiday"])
    assert lab.hub(
        "a", "answer", "job", conflict["id"], answer("notice", text.encode())
    )["accepted"]
    tip = lab.hub("op", "settle", "hub/a/job", "accepted")["adopted"]
    published = now()
    status = lab.hub("a", "status", "job")
    confirmed = now()
    assert status["adopted"] == tip
    lab.rpc("a", "fetch", tip["head"], "notice")
    lab.cli("a", "branch", "result", tip["head"])
    lab.cli("a", "view", "result", "out", "notice")
    assert (lab.root / "a" / "out" / "notice").read_text() == text
    return {
        "answers": 1,
        "verified": 1,
        "adopted": 1,
        "presentation_us": shown - before,
        "decision_wait_us": replied - shown,
        "after_reply_us": published - replied,
        "to_result_us": confirmed - before,
        "confirmation_us": confirmed - published,
        "readback": True,
    }


def timeout(*_):
    raise TimeoutError("operator deadline")


if __name__ == "__main__":
    op, dirname, *rest = sys.argv[1:]
    root = Path(dirname).resolve()
    assert root.parent == Path("target/p19").resolve()
    if op == "setup":
        root.mkdir(mode=0o700)
        for f in ("prompt", "answer"):
            os.mkfifo(root / f, 0o600)
    else:
        signal.signal(signal.SIGALRM, timeout)
        signal.alarm(125)
        assert root.stat().st_uid == os.getuid() and not root.stat().st_mode & 0o077
        assert all(
            stat.S_ISFIFO((root / f).lstat().st_mode) for f in ("prompt", "answer")
        )
        if op == "ask":
            with (root / "prompt").open() as src:
                print(src.readline())
        elif op == "reply":
            with (root / "answer").open("w") as dest:
                print(rest[0], file=dest)
        elif op == "run":
            try:
                with Lab.open(rest[0]) as lab:
                    report = live(lab, root)
                print(json.dumps(report))
            finally:
                for name in ("prompt", "answer"):
                    (root / name).unlink()
                root.rmdir()
        else:
            raise ValueError("unknown action")
