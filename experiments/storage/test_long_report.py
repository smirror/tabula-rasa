import json
import unittest

from long_report import details, report


def cell():
    return {
        "event": "cell",
        "verified": True,
        "round": 2,
        "sha256": "fixture",
        "spec": {
            "n": 40000,
            "k": 2,
            "mode": "rocksdb",
            "independent": False,
            "w": 4,
            "steps": 4096,
        },
        "records": 16384,
        "samples_ns": [list(range(1, 257)) + [i + 1] * 3840 for i in range(4)],
        "writer_elapsed_ns": [(i + 1) * 4096000 for i in range(4)],
        "elapsed_ns": 16384000,
        "logical_bytes": 1024,
        "device_bytes": 20480,
        "bytes": 99000,
        "allocated_bytes": 100000,
        "before": [{"flush_write_bytes": 10, "compactions": 2}],
        "after": [{"flush_write_bytes": 30, "compactions": 3}],
        "windows": [
            {
                "writer": i,
                "step": step,
                "ns": (i + 1) * step * 1000,
                "device_bytes": (i + 1) * step,
                "stats": {
                    "flush_write_bytes": 30 if (i + 1) * step >= 1024 else 10,
                    "compactions": 2,
                },
            }
            for i in range(4)
            for step in range(256, 4097, 256)
        ],
    }


class LongReportTests(unittest.TestCase):
    def test_nearest_rank_and_step_alignment(self):
        row = cell()
        row["windows"].reverse()
        windows = details(row)["windows"]
        self.assertEqual([w["step"] for w in windows], list(range(256, 4097, 256)))
        self.assertEqual(
            windows[0]["latency"],
            {"p50_ns": 128, "p95_ns": 244, "p99_ns": 254, "max_ns": 256},
        )
        self.assertEqual(windows[1]["latency"]["p50_ns"], 2)
        self.assertEqual(
            [w["p95_ns"] for w in windows[1]["writer_latency"]], [1, 2, 3, 4]
        )

    def test_overlapping_process_snapshots_and_tail(self):
        result = details(cell())
        first, second = result["windows"][:2]
        self.assertEqual(first["response_ns_range"], [256000, 1024000])
        self.assertEqual(first["process_device_bytes_range"], [256, 1024])
        self.assertEqual(second["process_device_bytes_range"], [512, 2048])
        self.assertEqual(result["process_write_amplification"], 20)
        self.assertEqual(first["new_highs"], {"flush_write_bytes": [10, 30]})
        self.assertTrue(all(not w["new_highs"] for w in result["windows"][1:]))
        self.assertEqual(result["after_new_highs"], {"compactions": [2, 3]})

    def test_unknown_is_not_zero_or_file_size(self):
        row = cell()
        del row["device_bytes"]
        del row["windows"][0]["device_bytes"]
        for mode, stats in [
            ("sqlite", {"journal_mode": "wal"}),
            ("log-group", {"compactions_completed": None}),
        ]:
            row["spec"]["mode"] = mode
            row["before"] = row["after"] = [stats]
            for obs in row["windows"]:
                obs["stats"] = stats
            result = details(row)
            self.assertIsNone(result["process_write_amplification"])
            self.assertIsNone(result["windows"][0]["process_device_bytes_range"])
            self.assertEqual(result["windows"][0]["maintenance_ranges"], {})

    def test_fjall_observed_completion_and_jsonl_events(self):
        row = cell()
        row["spec"]["mode"] = "fjall-group"
        row["before"] = [{"compactions_completed": 0}]
        row["after"] = [{"compactions_completed": 1}]
        for obs in row["windows"]:
            obs["stats"] = {"compactions_completed": int(obs["ns"] >= 2048000)}
        events = [{"event": "run"}, {"event": "busy"}, row, {"event": "failure"}]
        busy, result, failure = report(map(json.dumps, events))
        self.assertEqual((busy, failure), (events[1], events[3]))
        self.assertEqual(
            result["windows"][1]["new_highs"], {"compactions_completed": [0, 1]}
        )

    def test_reject_inconsistent_evidence(self):
        for change in (
            lambda r: r.update(verified=False),
            lambda r: r["spec"].update(independent=True),
            lambda r: r["samples_ns"][1].pop(),
            lambda r: r["windows"].pop(),
            lambda r: r["windows"].append(r["windows"][0]),
            lambda r: r["windows"][1].update(ns=1),
            lambda r: r["windows"][1].update(device_bytes=0),
            lambda r: r.update(device_bytes=10),
        ):
            row = cell()
            change(row)
            with self.assertRaises(ValueError):
                details(row)
