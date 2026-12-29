"""Driver controls only. No real store, credential or network is needed."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from p19_mixed import check_overlap
from p19_remeasure import ARCHIVE, guard, run_wave


class LaunchTests(unittest.TestCase):
    def test_intersection(self):
        rows = [{"start_submit": i, "accepted": 40 + i} for i in range(16)]
        rows[0]["accepted"] = 16
        self.assertEqual(check_overlap(rows), (1, 15))
        for end in (15, 14):
            rows[0]["accepted"] = end
            with self.subTest(end=end), self.assertRaises(AssertionError):
                check_overlap(rows)

    def test_timeout(self):
        # A synthetic grandchild deliberately blocks with a disposable file.
        # Never signal or inspect processes outside the group created by run_wave.
        code = """
import json, os, signal, subprocess, sys
from pathlib import Path
scratch = Path(sys.argv[-1])
(scratch / 'fake.key').write_text('synthetic')
p = subprocess.Popen([sys.executable, '-B', '-c', 'import signal; signal.pause()'])
Path(sys.argv[1]).write_text(json.dumps([str(scratch),os.getpgrp(),p.pid]))
signal.pause()
"""
        guard()
        with tempfile.TemporaryDirectory(dir=ARCHIVE) as root:
            note = Path(root) / "created.json"
            with self.assertRaises(subprocess.TimeoutExpired):
                run_wave([sys.executable, "-B", "-c", code, note], 1)
            scratch, group, pid = json.loads(note.read_text())
            self.assertFalse(Path(scratch).exists())
            result = subprocess.run(
                ["ps", "-o", "pgid=,stat=", "-p", str(pid)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertIn(result.returncode, (0, 1))
            if result.stdout.strip():
                pgid, state = result.stdout.split()
                self.assertEqual(int(pgid), group)
                self.assertTrue(state.startswith("Z"))


if __name__ == "__main__":
    guard()
    unittest.main()
