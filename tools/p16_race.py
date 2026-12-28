"""Three real submissions and competing publications while one verification is paused."""

from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

from p16_service import run


def exercise(lab):
    seed = lab.seed({"check": b"ok", "a": b"0", "b": b"0", "c": b"0"})
    base = seed["head"]
    hub = lab.hub
    lab.start(gate="during-check")
    authors = "abc"
    heads = {}
    for who in authors:
        heads[who] = lab.work(who, base, {who: who.encode()})
        assert lab.rpc(who, "push", base, heads[who], "send")["complete"]
    ready = Barrier(3, timeout=6)

    def submit(who):
        ready.wait()
        return hub(who, "submit", heads[who], "job")

    with ThreadPoolExecutor(3) as pool:
        receipts = list(pool.map(submit, authors))
        assert all(r["adopted"] is None for r in receipts)
        calls = lab.calls[-3:]
        overlap = min(c["start_us"] + c["elapsed_us"] for c in calls) - max(
            c["start_us"] for c in calls
        )
        assert overlap > 0
        first = hub("op", "prepare", "--limit", "1")
        paused = pool.submit(hub, "op", "check", first["candidate"])
        try:
            lab.gated("during-check")
            # Real remote calls while the other server thread is inside check.
            wide = hub("op2", "prepare")
            assert set(wide["included"]) == {
                r["submission"]["request"] for r in receipts
            }
            proof = hub("op2", "check", wide["candidate"])["proof"]
            assert not paused.done()
            barrier = Barrier(2, timeout=5)

            def publish(who):
                barrier.wait()
                return hub(who, "publish", proof, "race", fail=None)

            winners = list(pool.map(publish, ["op", "op2"]))
            assert winners.count(None) == 1
            winner = next(t for t in winners if t)
            assert winner["generation"] == seed["generation"] + 1
            assert not paused.done()
        finally:
            lab.release()
        old = paused.result(timeout=8)["proof"]
        hub("op", "publish", old, "stale", fail=True)
    lab.restart()
    assert hub("op", "tip") == winner
    for who, receipt in zip(authors, receipts, strict=True):
        assert hub(who, "status", "job") == {**receipt, "adopted": winner}
        assert hub(who, "submit", heads[who], "job")["adopted"] == winner
        assert hub(who, "tip") == winner
    assert hub("op", "prepare")["included"] == []
    lab.stop()
    lab.cli("hub", "audit", winner["head"])
    return {
        "simultaneous_submissions": 3,
        "submission_overlap_us": overlap,
        "publish_contenders": 2,
        "publications": 1,
        "adopted": 3,
        "progress_during_check": True,
        "reopened": True,
    }


if __name__ == "__main__":
    run(exercise)
