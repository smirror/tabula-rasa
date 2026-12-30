import hashlib
import json
import subprocess
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, call, mock_open, patch

if __package__:
    from . import selection as s
else:
    import selection as s


class StagedMatrixTest(unittest.TestCase):
    def test_confirmed_phases(self):
        for phase in ("common", "scale", "long", "pilot", "sync"):
            self.assertEqual(set(s.phase_modes(phase)), {"fjall-group", "rocksdb"})
            for mode in set(s.MODES) - set(s.FINALISTS):
                with self.assertRaises(ValueError):
                    s.phase_modes(phase, [mode])
        with self.assertRaises(ValueError):
            s.phase_modes("tune")

    def test_rocksdb_only_cli(self):
        for phase, count in (("common", 10), ("scale", 8), ("long", 1)):
            argv = [
                "selection.py",
                "bin",
                phase,
                "out",
                "--scratch",
                ".",
                "--modes",
                "rocksdb",
            ]
            with (
                patch("sys.argv", argv),
                patch.object(Path, "open", mock_open()),
                patch.object(s, "collect") as collect,
            ):
                s.main()
            args = collect.call_args.args[0]
            self.assertEqual(args.scratch, Path("."))
            cases = [spec for batch in s.trials(args) for spec in batch]
            self.assertEqual(len(cases), count)
            self.assertEqual({spec["mode"] for spec in cases}, {"rocksdb"})

    def test_prefix_is_scoped_to_verified_device_cells(self):
        spec = {"mode": "rocksdb", "w": 1, "steps": 2}
        rows = [
            {"event": "run", "phase": "scale", "bin_sha256": "one"},
            {
                "event": "cell",
                "spec": spec,
                "round": 1,
                "verified": True,
                "samples_ns": [[2, 3]],
                "records": 2,
                "meter": {},
                "sha256": "input",
            },
            {"event": "start", "spec": spec, "round": 2},
        ]
        data = "\n".join(map(json.dumps, rows))
        with patch.object(Path, "open", mock_open(read_data=data)):
            self.assertEqual(
                s.verified_prefix([Path("part")], "scale", "one"),
                {s.trial_key(spec, 1): "input"},
            )
            with self.assertRaises(ValueError):
                s.verified_prefix([Path("part")], "scale", "two")

    def test_cells_per_drive(self):
        settings = {"fjall-group": [32, 100], "log-group": [16, 0]}
        for phase, count in (("common", 60), ("scale", 48), ("long", 6)):
            long = phase == "long"
            args = SimpleNamespace(
                phase=phase,
                modes=s.phase_modes(phase),
                layout=[False] if long else [False, True],
                settings=Path("settings.json"),
                width=None,
            )
            with patch.object(Path, "read_text", return_value=json.dumps(settings)):
                cases = [spec for batch in s.trials(args) for spec in batch]
            self.assertEqual(len(cases) * 3, count)
            self.assertEqual(len({tuple(sorted(c.items())) for c in cases}), len(cases))
            for spec in cases:
                self.assertEqual(spec["steps"], 4096 if long else 448)
                self.assertEqual(
                    [spec["limit"], spec["wait_us"]], settings.get(spec["mode"], [1, 0])
                )


class SelectionTest(unittest.TestCase):
    def setUp(self):
        self.args = SimpleNamespace(
            bin=Path(__file__).resolve(),
            phase="pilot",
            modes=["fjall"],
            layout=[False],
            width=None,
            settings=None,
        )
        self.rows = []
        self.info = {"p20_archive": False}
        self.measure = {"sha256": "input", "records": 8, "samples_ns": [[1] * 4] * 2}
        self.responses = {
            "prepare": {"sha256": "input"},
            "measure": self.measure,
            "audit": {"sha256": "input", "verified": True},
        }
        self.otool = self.enterContext(
            patch.object(
                s.subprocess,
                "check_output",
                return_value="binary:\n\t/lib/other.dylib (compatibility version 0)\n\t/path with spaces/libselection_meter.dylib (compatibility version 1)",
            )
        )
        self.process = self.enterContext(
            patch.object(s.subprocess, "run", side_effect=self.respond)
        )
        self.enterContext(patch.object(s.platform, "platform", return_value="test"))
        self.mkdir = self.enterContext(patch.object(Path, "mkdir"))
        self.enterContext(patch.object(s, "digest", side_effect=lambda p: p.name))
        self.space = self.enterContext(patch.object(s.shutil, "disk_usage"))
        self.space.return_value.free = 50 * 1024**3
        self.scratch = self.enterContext(patch.object(s.tempfile, "TemporaryDirectory"))
        self.scratch.return_value.__enter__.return_value = "unused"
        self.link = self.enterContext(patch.object(s.os, "link"))

    def respond(self, command, **kwargs):
        self.assertGreater(kwargs["timeout"], 0)
        if command[1] == "--selection-info":
            text = json.dumps(self.info)
        elif command[0] == "git":
            text = "commit"
        else:
            self.assertEqual(command[:2], [self.args.bin, "--selection"])
            self.assertEqual(kwargs["timeout"], s.ACTION_TIMEOUT)
            spec = json.loads(command[2])
            value = self.responses[spec["action"]]
            if isinstance(value, Exception):
                raise value
            text = value if isinstance(value, str) else json.dumps(value)
        return SimpleNamespace(stdout=text)

    def failure(self, action):
        self.rows.clear()
        with self.assertRaises(SystemExit):
            s.collect(self.args, self.rows.append)
        row = self.rows[-1]
        self.assertEqual(row["event"], "failure")
        self.assertEqual(row["action"], action)
        self.assertFalse(any(r["event"] in ("cell", "end") for r in self.rows))
        json.dumps(row)
        return row

    def test_measured_busy_is_missing_not_a_rate(self):
        self.args.phase = "common"
        self.args.width = 4
        self.args.modes = ["sqlite-full"]
        error = subprocess.CalledProcessError(
            1,
            ["measure"],
            stderr="Error: database is locked\n\nCaused by:\n    Error code 5: database is locked\n",
        )
        self.responses["measure"] = error
        s.collect(self.args, self.rows.append)
        busy = [r for r in self.rows if r["event"] == "busy"]
        self.assertEqual([r["round"] for r in busy], [1, 2, 3])
        self.assertFalse(any(r["event"] == "cell" for r in self.rows))
        self.assertTrue(
            all("per_s" not in r and r["stderr"] == error.stderr for r in busy)
        )
        self.args.layout = [True]
        self.failure("measure")
        self.args.layout = [False]
        error.stderr += "I/O failure"
        self.failure("measure")

    def test_normal(self):
        s.collect(self.args, self.rows.append)
        self.assertEqual(
            [row["event"] for row in self.rows],
            ["run", "fixture", "start", "cell", "end"],
        )
        run = self.rows[0]
        self.assertEqual(run["bin_sha256"], self.args.bin.name)
        self.assertEqual(
            run["meter_path"], "/path with spaces/libselection_meter.dylib"
        )
        self.assertEqual(run["meter_sha256"], "libselection_meter.dylib")
        self.assertEqual(run["timeout_s"], s.ACTION_TIMEOUT)
        self.assertEqual(
            self.process.call_args_list[0].args[0], [self.args.bin, "--selection-info"]
        )

        self.mkdir.assert_called_once_with(parents=True, exist_ok=True)
        self.space.assert_called_with(s.TMP)
        self.scratch.assert_called_with(prefix="storage-tmp-", dir=s.TMP)

    def test_external_scratch(self):
        root = self.args.bin.parent
        self.args.scratch = root / ".." / root.name
        fixture, cell = MagicMock(), MagicMock()
        fixture.__enter__.return_value = str(root / "storage-tmp-fixture")
        cell.__enter__.return_value = str(root / "storage-tmp-cell")
        self.scratch.side_effect = [fixture, cell]
        self.responses["measure"] = subprocess.TimeoutExpired(
            "measure", s.ACTION_TIMEOUT
        )
        self.failure("measure")
        self.mkdir.assert_not_called()
        self.assertEqual(self.rows[0]["scratch"], str(root))
        self.assertEqual(self.space.call_args_list, [call(root)] * 2)
        self.assertEqual(
            self.scratch.call_args_list, [call(prefix="storage-tmp-", dir=root)] * 2
        )
        child = self.process.call_args.kwargs
        self.assertEqual(child["env"]["TMPDIR"], str(root / "storage-tmp-cell"))
        self.assertEqual(child["cwd"], child["env"]["TMPDIR"])
        cell.__exit__.assert_called_once()
        fixture.__exit__.assert_called_once()

    def test_missing_or_non_directory_scratch(self):
        for root in (self.args.bin, self.args.bin.with_name("missing-scratch")):
            self.args.scratch = root
            self.failure("provenance")
        self.mkdir.assert_not_called()
        self.scratch.assert_not_called()

    def test_capability_before_fixture(self):
        self.args.modes = ["p20"]
        for self.info in ({"p20_archive": False}, {}, {"p20_archive": 1}, []):
            self.failure("provenance")
        self.scratch.assert_not_called()

    def test_archive(self):
        self.info["p20_archive"] = True
        self.args.modes = ["p20"]
        self.otool.return_value = (
            "binary:\n\t@executable_path/test.meter.dylib (compatibility version 1)"
        )
        build = {
            "root": s.P20_ROOT,
            "meter_path": str(self.args.bin.parent / "test.meter.dylib"),
            "meter_sha256": "test.meter.dylib",
            "lock": "contents",
            "lock_sha256": hashlib.sha256(b"contents").hexdigest(),
            "sha256": self.args.bin.name,
        }
        with patch.object(Path, "read_text", autospec=True) as read:
            read.side_effect = FileNotFoundError()
            self.failure("provenance")
            read.assert_called_once_with(Path(str(self.args.bin) + ".build.json"))
            read.side_effect = None
            for key in build:
                with self.subTest(key=key):
                    read.return_value = json.dumps(build | {key: "wrong"})
                    self.failure("provenance")
            self.scratch.assert_not_called()
            read.return_value = json.dumps(build)
            self.rows.clear()
            s.collect(self.args, self.rows.append)
            self.assertEqual(self.rows[0]["build"], build)
            for key, value in build.items():
                if key == "lock":
                    continue
                self.assertEqual(
                    self.rows[0]["bin_sha256" if key == "sha256" else key], value
                )

            root = self.args.bin.parent
            read.return_value = json.dumps(
                build | {"scratch": str(root / ".." / root.name)}
            )
            self.failure("provenance")
            self.args.scratch = root.parent
            self.failure("provenance")
            self.args.scratch = root
            s.collect(self.args, self.rows.append)
            self.assertEqual(self.rows[-1]["event"], "end")

    def test_space_before_fixture(self):
        self.space.return_value.free = 0
        self.failure("preflight")
        self.scratch.assert_not_called()

    def test_io(self):
        self.link.side_effect = OSError("link failed")
        self.assertEqual(self.failure("measure")["message"], "link failed")

    def test_malformed(self):
        for value in ("broken", "[]", "{}"):
            self.responses["prepare"] = value
            self.failure("prepare")
        self.link.assert_not_called()

    def test_w32_timeout_halts_slice(self):
        self.args.phase = "common"
        self.args.width = 32
        self.args.modes = ["log", "fjall"]
        self.responses["measure"] = subprocess.TimeoutExpired(
            "measure", s.ACTION_TIMEOUT
        )
        row = self.failure("measure")
        self.assertEqual(row["timeout_s"], s.ACTION_TIMEOUT)
        self.assertEqual(row["spec"]["w"], 32)
        self.assertEqual(row["round"], 1)
        self.link.assert_called_once()

    def test_invalid_samples(self):
        self.measure["samples_ns"] = ["1234", "5678"]
        self.failure("verify")

    def test_audit_failures_retain_measure(self):
        for error in (
            subprocess.TimeoutExpired("audit", s.ACTION_TIMEOUT, stderr=b"hung"),
            subprocess.CalledProcessError(1, "audit", stderr="failed"),
            "broken",
        ):
            self.responses["audit"] = error
            row = self.failure("audit")
            self.assertEqual(row["measure"], self.measure)
            if isinstance(error, subprocess.TimeoutExpired):
                self.assertEqual(row["timeout_s"], s.ACTION_TIMEOUT)
                self.assertEqual(row["stderr"], "hung")
        self.responses["audit"] = {"verified": True, "sha256": "wrong"}
        row = self.failure("verify")
        self.assertEqual(row["measure"], self.measure)
        self.assertEqual(row["audit"], self.responses["audit"])

    def test_tune(self):
        self.args.phase = "tune"
        for modes in (s.GROUPS, ["fjall-group"], ["log-group"]):
            self.args.modes = modes
            batches = list(s.trials(self.args))
            self.assertEqual([cases[0]["w"] for cases in batches], [1, 16, 32])
            for cases in batches:
                self.assertEqual(len(cases), 11 * len(modes))
                for mode in modes:

                    def settings(name, cases=cases):
                        return {
                            (c["limit"], c["wait_us"])
                            for c in cases
                            if c["mode"] == name
                        }

                    self.assertEqual(
                        settings(mode),
                        {(1, 0)} | {(n, w) for n in (4, 16, 32) for w in (0, 100, 300)},
                    )
                    self.assertEqual(settings(mode.removesuffix("-group")), {(1, 0)})
        self.args.width = 1
        self.measure.update(records=64, samples_ns=[[1] * 64])
        s.collect(self.args, self.rows.append)
        self.assertEqual(sum(r["event"] == "fixture" for r in self.rows), 1)
        cells = [r for r in self.rows if r["event"] == "cell"]
        self.assertEqual(len(cells), 33)
        self.assertEqual(
            sorted(r["round"] for r in cells if r["spec"]["mode"] == "log"), [1, 2, 3]
        )
