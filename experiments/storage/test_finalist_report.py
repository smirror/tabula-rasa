import io
import unittest

from finalist_report import expected, observe, write_csv
from test_paired_report import cell


class FinalistReportTests(unittest.TestCase):
    def test_unique_conditions(self):
        self.assertEqual(len(set(expected())), 39)
        self.assertEqual(len(set(expected(("rocksdb",)))), 20)

    def test_wal_checked_per_store_not_only_total(self):
        row = cell("rocksdb", 4, 1, True)
        row.update(p50_ns=10, p95_ns=10, p99_ns=10, max_ns=10, cpu_us=1, setup_us=1)
        row["meter"]["fsync"]["ns"] = 1
        row["before"] = [{"wal_syncs": 1} for _ in range(4)]
        row["after"] = [{"wal_syncs": 449} for _ in range(4)]
        self.assertEqual(observe(row, "common")["wal_syncs"], 1792)
        row["after"][0]["wal_syncs"] -= 1
        row["after"][1]["wal_syncs"] += 1
        with self.assertRaisesRegex(ValueError, "WAL coverage"):
            observe(row, "common")

    def test_public_report_omits_source_paths(self):
        output = io.StringIO()
        write_csv({"manifest": {"private-path": "abc"}, "cells": []}, output)
        self.assertNotIn("private-path", output.getvalue())
