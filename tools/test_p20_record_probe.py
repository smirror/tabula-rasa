"""Synthetic traces only; no binary or database required."""

import unittest

from p20_record_probe import Invalid, compare


def trace(store):
    cell = {"api": "p9", "n": 40000, "k": 2, "w": 4, "trials": 2, "rounds": 3}
    common = {"worker_store": store, "cell": cell, "hub_history": 32}
    data = [
        dict(
            op="seed",
            base="tip",
            revision_label=None,
            sqlite="3",
            os="linux",
            arch="x86_64",
            **common,
        )
    ]
    for trial in (1, 2):
        for who in range(4):
            for i in range(3):
                data.append(
                    {
                        "op": "record",
                        "worker_store": store,
                        "trial": trial,
                        "who": who,
                        "i": i,
                        "request": f"op-{i:06}",
                        "first": i == 0,
                        "error": None,
                        "api": "p9",
                        "n": 40000,
                        "k": 2,
                        "w": 4,
                        "elapsed_us": 100,
                        "cpu_scope": "thread",
                        "cpu_us": 80,
                        "stages": {
                            "read_us": 4,
                            "reread_us": 5,
                            "record_us": 90,
                            "edit_us": 7,
                            "file_reads": 4,
                            "file_read_bytes": 120,
                            "edit_writes": 2,
                            "edit_bytes": 60,
                        },
                        "stats": {
                            "record_prepare_us": 20,
                            "lock_wait_us": 2,
                            "record_lock_us": 50,
                            "object_bytes_read": 10,
                            "object_bytes_written": 20,
                            "rows_written": 7 if store == "ledger" else 6,
                        },
                        "sqlite_vfs": {
                            "read_ns": 500,
                            "write_ns": 800,
                            "sync_ns": 4000,
                            "reads": 1,
                            "writes": 2,
                            "syncs": 1,
                            "read_bytes": 10,
                            "write_bytes": 20,
                        },
                    }
                )
        data.append(
            dict(
                op="trial",
                trial=trial,
                completed=12,
                failed=0,
                skipped=0,
                verification_errors=[],
                fetched_versions=1,
                wall_us=600,
                setup_us=10,
                **common,
            )
        )
    return data


class ProbeTests(unittest.TestCase):
    def test_union_pairs_actual_requests_not_equal_ranks(self):
        terminal, ledger = trace("terminal"), trace("ledger")
        terminal[5]["elapsed_us"] = 200  # worker 1, round 1
        ledger[9]["elapsed_us"] = 300  # worker 2, round 2
        pairs = list(compare(terminal, ledger, 1))
        # First and continuation are independent; tied winners appear once.
        self.assertEqual(len(pairs), 5)
        self.assertEqual(
            [p["terminal"] for p in pairs], [terminal[j] for j in (1, 5, 9, 14, 15)]
        )
        self.assertEqual(
            [p["ledger"] for p in pairs], [ledger[j] for j in (1, 5, 9, 14, 15)]
        )
        self.assertEqual(pairs[1]["terminal_rank"], 1)
        self.assertEqual(pairs[2]["ledger_rank"], 1)

    def test_reject_mismatched_or_unverified_traces(self):
        for j, field, value in (
            (0, "base", "other"),
            (1, "worker_store", "terminal"),
            (2, "request", "op-000002"),
            (3, "who", 1),
            (-1, "verification_errors", ["lost tip"]),
        ):
            with self.subTest(field=field), self.assertRaises(Invalid):
                ledger = trace("ledger")
                ledger[j][field] = value
                list(compare(trace("terminal"), ledger, 1))

    def test_reject_invalid_meters(self):
        for group, field in (
            ("sqlite_vfs", "syncs"),
            ("stats", "rows_written"),
            ("stages", "file_reads"),
        ):
            with self.subTest(field=field), self.assertRaises(Invalid):
                ledger = trace("ledger")
                ledger[12][group][field] = 0
                list(compare(trace("terminal"), ledger, 1))


if __name__ == "__main__":
    unittest.main()
