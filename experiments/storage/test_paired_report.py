import json
import unittest

from paired_report import FINALISTS, GROUPS, WIDTHS, metrics, report

CHOICE = {
    "fjall-group": {
        "diagnostic_only": False,
        "candidates": [
            {"eligible": False, "score": 3, "limit": 4, "wait_us": 0},
            {"eligible": True, "score": 2, "limit": 16, "wait_us": 300},
            {"eligible": True, "score": 2, "limit": 32, "wait_us": 100},
        ],
    },
    "log-group": {"diagnostic_only": True, "candidates": []},
}
RUN = {
    "event": "run",
    "phase": "common",
    "os": "macOS",
    "commit": "rev",
    "bin_sha256": "bin",
    "meter_path": "/Volumes/SSD/meter",
    "meter_sha256": "meter",
    "lock_sha256": "lock",
}


def cell(mode, w, rnd, independent=False):
    limit, wait = {"fjall-group": (32, 100), "log-group": (16, 0)}.get(mode, (1, 0))
    spec = {
        "mode": mode,
        "w": w,
        "n": 40000,
        "k": 2,
        "steps": 448,
        "independent": independent,
        "limit": limit,
        "wait_us": wait,
    }
    strong = mode in (*GROUPS, "sqlite-full")
    stores = w if independent else 1
    count = w * 448 // stores
    stats = (
        {
            "batch_sizes": {"1": count},
            "batches": count,
            "committed": count,
            "errors": 0,
            "replays": 0,
        }
        if mode in GROUPS
        else {"fullfsync": int(strong), "journal_mode": "wal", "synchronous": 2}
    )
    elapsed = 6000 if mode.startswith("sqlite") else 5000
    return {
        "event": "cell",
        "spec": spec,
        "round": rnd,
        "sha256": str(w),
        "verified": True,
        "records": w * 448,
        "samples_ns": [[10] * 448 for _ in range(w)],
        "writer_elapsed_ns": [elapsed] * w,
        "elapsed_ns": elapsed,
        "meter": {
            "fsync": {"calls": 448 * w, "errors": 0},
            "fullfsync": {"calls": 448 * w if strong else 0, "errors": 0},
        },
        "before": [stats] * stores,
        "after": [stats] * stores,
        "device_bytes": 100,
        "logical_bytes": 10,
        "reopen_sum_us": 1,
        "load_sum_us": 2,
        "peak_rss_bytes": 3,
        "bytes": 4,
        "allocated_bytes": 5,
    }


def matrix(modes=("sqlite", "rocksdb"), independent=False):
    rows = [RUN]
    for w in WIDTHS:
        for rnd in (1, 2, 3):
            for mode in modes:
                row = cell(mode, w, rnd, independent)
                if rnd == 1 and mode == modes[0]:
                    rows.append(
                        {"event": "fixture", "spec": row["spec"], "sha256": str(w)}
                    )
                rows.extend(
                    [{"event": "start", "spec": row["spec"], "round": rnd}, row]
                )
    return rows + [{"event": "end"}]


def run_report(rows):
    return report([("common-test.jsonl", rows)], CHOICE)


class PairedReportTests(unittest.TestCase):
    def test_full_matrix_split_by_layout(self):
        runs = [("shared", matrix(FINALISTS)), ("independent", matrix(FINALISTS, True))]
        result = report(runs, CHOICE)
        self.assertTrue(result["matrix_complete"])
        self.assertEqual(len(result["comparisons"]), 6)
        for entry in result["comparisons"]:
            self.assertTrue(entry["complete"])
            self.assertEqual(entry["qualifies"], entry["candidate"] != "log-group")

    def test_rank_and_writer_tail_from_raw_samples(self):
        row = cell("rocksdb", 16, 1)
        row["samples_ns"][0][-23:] = [20] * 23
        row["p95_ns"] = 999
        result = metrics(row)
        self.assertEqual(result["p95_ns"], 10)
        self.assertEqual(result["worst95_ns"], 20)
        self.assertEqual(result["write_amp"], 10)

    def test_median_of_paired_ratios_not_ratio_of_medians(self):
        rows = matrix()
        for r in rows:
            if r["event"] == "cell" and r["spec"]["w"] == 16:
                t = (
                    [6000, 15000, 9000]
                    if r["spec"]["mode"] == "sqlite"
                    else [5000, 10000, 15000]
                )[r["round"] - 1]
                r.update(elapsed_ns=t, writer_elapsed_ns=[t] * 16)
        result = run_report(rows)
        json.dumps(result, allow_nan=False)
        shared, independent = result["comparisons"][:2]
        self.assertTrue(shared["qualifies"])
        self.assertEqual(shared["control"], "sqlite")
        self.assertEqual(shared["widths"][16]["median_ratios"]["per_s"], 1.2)
        self.assertFalse(independent["complete"])
        self.assertFalse(independent["qualifies"])

    def test_diagnostic_and_sync_layout_isolation(self):
        rows = matrix(("sqlite-full", *GROUPS), True)
        result = run_report(rows)
        fjall, log = result["comparisons"][3::2]
        self.assertEqual(result["settings"]["fjall-group"], (32, 100))
        self.assertTrue(fjall["qualifies"])
        self.assertEqual(fjall["control"], "sqlite-full")
        self.assertTrue(log["performance_pass"])
        self.assertTrue(log["diagnostic_only"])
        self.assertFalse(log["qualifies"])
        rows[3]["after"][0]["fullfsync"] = 0
        self.assertFalse(run_report(rows)["comparisons"][3]["complete"])

    def test_busy_is_not_a_timing_or_a_partial_median(self):
        rows = matrix()
        rows[3].update(event="busy", stderr="database is locked")
        result = run_report(rows)
        self.assertEqual(len(result["busy"]), 1)
        shared = result["comparisons"][0]
        self.assertFalse(shared["qualifies"])
        width = shared["widths"][1]
        self.assertEqual(width["median_ratios"], {})
        self.assertIsNone(width["pairs"][0]["ratios"])
        self.assertEqual(width["pairs"][0]["control"], {"status": "busy"})
        rows[4:4] = [rows[2], cell("sqlite", 1, 1)]
        self.assertTrue(run_report(rows)["comparisons"][0]["qualifies"])

    def test_incomplete_and_invalid(self):
        rows = matrix()
        self.assertFalse(run_report(rows[:-1])["comparisons"][0]["qualifies"])
        rows[3]["samples_ns"][0].pop()
        self.assertFalse(run_report(rows)["comparisons"][0]["complete"])

    def test_cost_holds_skew_and_tail_guard(self):
        rows = matrix()
        for row in rows:
            if (
                row["event"] == "cell"
                and row["spec"]["mode"] == "rocksdb"
                and row["spec"]["w"] == 32
            ):
                row["device_bytes"] = 201
                if row["round"] == 1:
                    row["writer_elapsed_ns"][0] = row["elapsed_ns"] = 11000
        shared = run_report(rows)["comparisons"][0]
        self.assertTrue(shared["performance_pass"])
        self.assertEqual(len(shared["holds"]), 2)
        self.assertFalse(shared["qualifies"])
        for row in rows:
            if (
                row["event"] == "cell"
                and row["spec"]["mode"] == "rocksdb"
                and row["spec"]["w"] == 32
            ):
                row["samples_ns"][0][-23:] = [20] * 23
        self.assertFalse(run_report(rows)["comparisons"][0]["performance_pass"])

    def test_reject_duplicates_mixed_sources_hashes_and_settings(self):
        rows = matrix()
        for extra in (
            rows,
            [dict(RUN, meter_path="/Volumes/HDD/meter")],
            [dict(RUN, bin_sha256="other")],
        ):
            with self.assertRaises(ValueError):
                report([("a", rows), ("b", extra)], CHOICE)
        rows[3]["sha256"] = "other"
        with self.assertRaises(ValueError):
            run_report(rows)
        rows = matrix(("fjall-group",))
        rows[3]["spec"]["limit"] = 4
        with self.assertRaises(ValueError):
            run_report(rows)
