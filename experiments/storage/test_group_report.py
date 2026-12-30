import unittest

from group_report import details


class GroupReportTests(unittest.TestCase):
    def setUp(self):
        self.stats = {
            "batch_sizes": {"1": 2, "2": 1},
            "batches": 3,
            "committed": 4,
            "errors": 0,
            "replays": 0,
        }
        self.row = {
            "spec": {"mode": "log-group", "steps": 2, "w": 2, "limit": 2},
            "writer_elapsed_ns": [5_000_000, 15_000_000],
            "samples_ns": [[1_000_000, 3_000_000], [5_000_000, 9_000_000]],
            "meter": {"fullfsync": {"calls": 3}},
            "records": 4,
            "after": [self.stats],
        }

    def test_per_writer_and_batches(self):
        result = details(self.row)
        self.assertEqual(result["writer_p95_ms"], [3, 9])
        self.assertEqual(result["worst95_ms"], 9)
        self.assertEqual(result["skew"], 1.5)
        self.assertAlmostEqual(result["batch_mean"], 4 / 3)

    def test_missing_sync_or_unaccounted_record(self):
        self.row["meter"]["fullfsync"]["calls"] = 2
        with self.assertRaises(ValueError):
            details(self.row)
        self.row["meter"]["fullfsync"]["calls"] = 3
        self.stats["batch_sizes"] = {"1": 3}
        with self.assertRaises(ValueError):
            details(self.row)
