"""Synthetic B pairs; no lab or archived inputs."""

import hashlib
import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from p20_hold_pairs import BASE, aggregate, compare, reduce_run
from test_p20_hold_report import trace

WORKING = "b" * 64


def measurement():
    data = trace()
    data.update(
        strategy="fast", deadline_ms=1100, growth={"hub-conflict-v1": [3143, 1]}
    )
    for m in data["marks"]:
        m.update(load=[1], free=2**35, hub_bytes=1024, elapsed_us=1)
    for wave in data["waves"]:
        wave.update(
            launch="thread",
            submit_cli_overlap_us=None,
            submit_overlap_us=1,
            submit_start_skew_us=0,
            created={"hub-conflict-v1": [7, 1]},
        )
    for r in data["rows"]:
        who, n = r["who"], r["phase"]
        path = "shared" if r["kind"] == "contended" else f"file-{who}"
        r.update(path=path, body=f"{who}-{n}", edits=1)
        if "adopted" in r:
            r["candidate_group"] = n + 1
        shift(r, 20000 * n)
    for c in data["calls"]:
        c.update(sent=1, received=2)
        c.setdefault("elapsed_us", 10)
    for event in data["server"]:
        op = event["op"]
        if op not in ("tip", "prepare"):
            if op not in ("fetch", "push"):
                op = "hub " + op
            data["calls"].append(
                {"op": op, "sent": 1, "received": 2, "elapsed_us": 10, "exit": 0}
            )
    pending = [r for r in data["rows"] if "adopted" not in r]
    data["pending_controls"] = [r["key"] for r in pending]
    for c, r in zip(data["calls"][-7:], pending):
        c["who"] = r["who"]
    return data


def shift(row, delta):
    for key in (
        "start_submit",
        "accepted",
        "first_formed",
        "first_checked",
        "first_result",
        "first_confirmed",
        "adopted",
        "confirmed",
    ):
        if key in row:
            row[key] += delta


def endpoints(early, late):
    blocks = {
        k: {"prepare_wall_ns": v, "first_commit_us": v}
        for k, v in [("1-32", early), ("417-448", late)]
    }
    return {
        "medians_excluding_initial": {"blocks": blocks},
        "independent": {"p95_all_us": 1},
    }


class HoldPairsTests(unittest.TestCase):
    def test_caps(self):
        for late, prepare, commit in [
            (80, 80, 80),
            (100, 100, 100),
            (300, 100, 150),
            (1000, 200, 500),
        ]:
            result = compare(endpoints(100, late), endpoints(110, 220))
            self.assertEqual(result["prepare_cap_ns"], prepare)
            self.assertEqual(result["first_commit_cap_us"], commit)
            ratios = result["ratios"]
            self.assertEqual(ratios["working_prepare_late_over_early"], 2)
            self.assertEqual(ratios["prepare_early_over_base"], 1.1)
            self.assertEqual(ratios["prepare_late_over_cap"], 220 / prepare)
            self.assertEqual(ratios["first_commit_late_over_cap"], 220 / commit)

    def test_complete_alternation(self):
        with TemporaryDirectory() as root:
            paths = [Path(root) / str(i) for i in range(6)]
            data = measurement()
            for i, sha in enumerate([BASE, WORKING, WORKING, BASE, BASE, WORKING]):
                data["sha256"] = sha
                for r in data["rows"]:
                    shift(r, 10000000)
                # Ratios of early prepare medians: 1, 1/2, 3.
                for event in data["server"]:
                    if event["op"] == "prepare":
                        event["wall_ns"] = [100, 100, 100, 200, 100, 300][i]
                paths[i].write_text(json.dumps(data))
            result = aggregate(paths)
            self.assertFalse(result["performance_pass"])
            self.assertEqual(result["gates"]["prepare_early_over_base"]["median"], 1)
            self.assertTrue(result["gates"]["prepare_early_over_base"]["pass"])
            pair = result["pairs"][1]
            self.assertEqual(pair["order"], ["working", "base"])
            self.assertEqual(pair["ratios"]["prepare_early_over_base"], 0.5)
            run = pair["working"]
            self.assertEqual(
                run["input_sha256"], hashlib.sha256(paths[2].read_bytes()).hexdigest()
            )
            self.assertEqual(run["independent_peer_max_us"]["p08"], 10000)
            self.assertEqual(len(run["final_pending_keys"]), 7)
            self.assertEqual(
                run["medians_excluding_initial"]["after_restart"]["waves"], 28
            )
            for order in [
                paths[:4],
                paths[:5],
                paths[::-1],
                [paths[0]] * 6,
                [paths[0], paths[2], paths[1], *paths[3:]],
            ]:
                with self.assertRaises(ValueError):
                    aggregate(order)

    def test_reject_non_main_or_bad_evidence(self):
        data = measurement()
        for obj, key, value in [
            (data, "diagnostic", {}),
            (data, "continuation", {}),
            (data["server"][48], "prepare_detail", {}),
            (data["waves"][0], "launch", "spawn"),
            (data["waves"][1], "submit_overlap_us", 2),
            (data["rows"][16], "body", "wrong"),
            (data["calls"][-1], "who", "a"),
            (data["marks"][1], "load", [14]),
            (data, "full_restore", False),
            (data, "pending_controls", data["pending_controls"][:-1]),
            (data["summary"]["all"], "pending", 0),
        ]:
            original = obj.copy()
            obj[key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                reduce_run(data)
            obj.clear()
            obj.update(original)


if __name__ == "__main__":
    unittest.main()
