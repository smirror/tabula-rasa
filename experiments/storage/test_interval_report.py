import csv
import io
import json
import unittest
from unittest.mock import patch

from interval_report import intervals, main, report


def stats(i):
    compact = int(i >= 3)
    return {
        "wal_syncs": 17 + 1024 * i,
        "wal_bytes": 100 * i,
        "compactions": 2 + compact,
        "compaction_read_bytes": 9 + 70 * compact,
        "compaction_write_bytes": 10 + 40 * compact,
        "flush_write_bytes": 8 + 50 * int(i >= 2),
    }


def cell(rnd=1):
    return {
        "event": "cell",
        "round": rnd,
        "verified": True,
        "sha256": "a" * 64,
        "records": 16384,
        "spec": {
            "mode": "rocksdb",
            "independent": False,
            "n": 40000,
            "k": 2,
            "w": 4,
            "steps": 4096,
            "limit": 1,
            "wait_us": 0,
        },
        "meter": {
            "fsync": {"calls": 16384, "errors": 0},
            "msync": {"calls": 0, "errors": 0},
        },
        "before": [stats(0)],
        "after": [stats(16)],
        "samples_ns": [
            list(range(1 + w * 256, 257 + w * 256)) + [rnd] * 3840 for w in range(4)
        ],
        "logical_bytes": 1600,
        "device_bytes": 3400,
        "elapsed_ns": 16000000,
        "intervals": [
            {
                "step": i * 256,
                "logical_bytes": 100,
                "device_bytes": 25 * i,
                "elapsed_ns": 1000000,
                "stats": stats(i),
            }
            for i in range(1, 17)
        ],
    }


def events():
    return [
        {
            "event": "run",
            "phase": "long",
            "build": {"rocks_maintenance": True, "intervals": True},
        },
        {"event": "fixture"},
        {"event": "start"},
        cell(3),
        cell(1),
        cell(2),
        {"event": "end"},
    ]


class IntervalReportTests(unittest.TestCase):
    def test_cli(self):
        stream = io.StringIO("\n".join(map(json.dumps, events())))
        with (
            patch("sys.argv", ["interval_report.py", "run.jsonl"]),
            patch("pathlib.Path.open", return_value=stream),
            patch("sys.stdout", new_callable=io.StringIO) as out,
        ):
            main()
        header, *rows = csv.reader(io.StringIO(out.getvalue()))
        self.assertEqual(
            ",".join(header),
            "round,step,logical_bytes,device_bytes,amp,elapsed_ns,rate,p95_ns,compactions,compaction_read_bytes,compaction_write_bytes,flush_write_bytes",
        )
        self.assertEqual(
            [(int(r[0]), int(r[1])) for r in rows],
            [(rnd, i * 256) for rnd in (1, 2, 3) for i in range(1, 17)],
        )
        self.assertEqual(
            list(map(float, rows[0][2:])),
            [100, 25, 0.25, 1000000, 1024000, 973, 0, 0, 0, 0],
        )
        self.assertEqual(rows[1][-5:], ["1", "0", "0", "0", "50"])
        self.assertEqual(rows[2][-4:], ["1", "70", "40", "0"])
        self.assertEqual(rows[-1][-5:], ["3", "0", "0", "0", "0"])

    def test_reject_run_without_partial_output(self):
        for change in (
            lambda e: e[0].update(phase="common"),
            lambda e: e[0]["build"].update(rocks_maintenance=1),
            lambda e: e[0]["build"].pop("intervals"),
            lambda e: e.pop(),
            lambda e: e.pop(-2),
            lambda e: e.extend(events()),
            lambda e: e.insert(-1, {"event": "failure"}),
            lambda e: e.insert(-1, {"event": "busy"}),
            lambda e: e[-2].update(round=1),
            lambda e: e[-2].update(sha256="b" * 64),
        ):
            rows = events()
            change(rows)
            out = io.StringIO()
            with self.subTest(change=change), self.assertRaises(ValueError):
                report(map(json.dumps, rows), out)
            self.assertEqual(out.getvalue(), "")

    def test_invalid_cell(self):
        for change in (
            lambda r: r.update(verified=False),
            lambda r: r["spec"].update(independent=True),
            lambda r: r["spec"].update(mode="fjall-group"),
            lambda r: r.update(records=1),
            lambda r: r.update(logical_bytes=1),
            lambda r: r.update(device_bytes=1),
            lambda r: r.update(elapsed_ns=1),
            lambda r: r["meter"]["msync"].update(errors=1),
            lambda r: r["meter"]["fsync"].update(calls=16383),
            lambda r: r["samples_ns"][2].pop(),
            lambda r: r["samples_ns"][1].__setitem__(0, False),
            lambda r: r["samples_ns"][1].__setitem__(0, 1000001),
            lambda r: r["intervals"].pop(),
            lambda r: r["intervals"][1].update(step=256),
            lambda r: r["intervals"][2]["stats"].update(wal_syncs=3090),
            lambda r: r["intervals"][3]["stats"].update(wal_bytes=1),
            lambda r: r["after"][0].update(compactions=5),
        ):
            row = cell()
            change(row)
            with self.subTest(change=change), self.assertRaises(ValueError):
                intervals(row)

    def test_require_observed_maintenance_with_neighbors(self):
        for key in ("compactions", "flush_write_bytes"):
            for start in (1, 16, 17):
                row = cell()
                for i, window in enumerate(row["intervals"], 1):
                    window["stats"][key] = row["before"][0][key] + int(i >= start)
                row["after"] = [row["intervals"][-1]["stats"]]
                with self.assertRaisesRegex(ValueError, "pre/at/post"):
                    intervals(row)
