"""Synthetic P19 hold trace only; no archived data or live service."""

import unittest

from p20_hold_report import PEERS, p95, summarize


def trace():
    rows, calls, server, waves = [], [], [], []
    meter = {
        "cpu_ns": 1,
        "vfs": {"read_bytes": 2, "write_bytes": 3},
        "stats": {"object_bytes_read": 4, "object_bytes_written": 5},
    }
    for n in range(449):
        if n % 16 == 0:
            calls.append({"op": "serve-hub"})
            if n:
                calls.append({"op": "hub tip", "exit": 0})
                server.append(dict(meter, op="tip"))
        peers = PEERS if not n else (PEERS[12:] if n % 2 else PEERS[8:12])
        size = len(peers)
        latency = 10000 if not n else 1000 + n
        waves.append(
            {
                "accepted": size,
                "initially_published": 4 if n else 9,
                "first_commit_us": latency,
            }
        )
        for who in peers:
            independent = who in PEERS[8:]
            row = {
                "who": who,
                "phase": n,
                "key": f"hub/{who}/job-{n}",
                "answers": 0,
                "rechecks": 0,
                "kind": "independent" if independent else "contended",
                "start_submit": 0,
                "accepted": 1,
                "first_formed": 12,
                "first_checked": 13,
                "first_result": latency,
                "first_confirmed": latency,
            }
            if independent or who == "a":
                row.update(adopted=latency, confirmed=latency, checks=1)
            else:
                row.update(reason="awaiting answer")
            rows.append(row)
        calls.append({"op": "hub prepare", "elapsed_us": 10, "exit": 0})
        for op in ["fetch", "push", "submit"]:
            server.extend([dict(meter, op=op)] * size)
        server.append(dict(meter, op="prepare", wall_ns=n or 9999))
        server.extend(
            dict(meter, op=op) for op in ["check", "publish"] + ["status"] * size
        )
    server.extend([dict(meter, op="status")] * 7)
    return {
        "width": 16,
        "cycles": 448,
        "restarts": 28,
        "full_restore": True,
        "calls": calls,
        "rows": rows,
        "waves": waves,
        "server": server,
        "commit": "demo",
        "sha256": "demo",
        "marks": [
            {"server_rss": i, "peak_child_rss": i, "hub_bytes": i} for i in range(451)
        ],
        "peer_peak": {"a": 1},
        "growth": {},
        "summary": {
            "all": {
                "submitted": 1808,
                "adopted": 1801,
                "pending": 7,
                "p95_all_us": None,
            },
            "independent": {
                "submitted": 1800,
                "adopted": 1800,
                "pending": 0,
                "p95_all_us": 1428,
            },
        },
    }


class HoldReportTests(unittest.TestCase):
    def test_boundaries(self):
        report = summarize(trace())
        medians = report["medians_excluding_initial"]
        self.assertEqual(len(medians["blocks"]), 14)
        self.assertEqual(medians["blocks"]["1-32"]["prepare_wall_ns"], 16.5)
        self.assertEqual(medians["blocks"]["417-448"]["first_commit_us"], 1432.5)
        self.assertEqual(medians["after_restart"]["prepare_wall_ns"], 232)
        self.assertEqual(medians["ordinary"]["waves"], 420)
        self.assertEqual(report["sampled_bytes"]["hub_final"], 449)
        self.assertIsNone(report["all"]["p95_all_us"])
        self.assertEqual(report["max_independent_peer_p95_us"], 1428)
        self.assertEqual(p95(range(1, 21)), 19)

    def test_reject_corruption(self):
        data = trace()
        for item, field, bad in [
            (data["summary"]["all"], "p95_all_us", 1428),
            (data["rows"][1], "answers", 1),
            (data["rows"][16], "who", "p08"),
            (data["server"][48], "op", "check"),
            (data["calls"][-1], "exit", 1),
        ]:
            old = item[field]
            item[field] = bad
            with self.subTest(field=field), self.assertRaises(ValueError):
                summarize(data)
            item[field] = old


if __name__ == "__main__":
    unittest.main()
