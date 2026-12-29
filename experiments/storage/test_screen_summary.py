import unittest

from screen_summary import ROUNDS, projection, summary


class ScreenTests(unittest.TestCase):
    def setUp(self):
        self.rows = {
            (m, w, False, r): (rate, delay, 0)
            for m, rate, delay in (("redb", 80, 125), ("fjall", 100, 100))
            for w in (1, 16)
            for r in ROUNDS
        }

    def test_every_pair_required(self):
        self.assertIn("fjall", summary(self.rows, "redb", False)["screen_flags"])
        self.rows["redb", 16, False, 3] = (81, 125, 0)
        self.assertFalse(summary(self.rows, "redb", False)["screen_flags"])
        self.rows["redb", 16, False, 3] = (80, 124, 0)
        self.assertFalse(summary(self.rows, "redb", False)["screen_flags"])
        del self.rows["redb", 1, False, 2]
        self.assertIsNone(projection(summary(self.rows, "redb", False), 448))

    def test_separate_layouts_and_sync_and_keep_controls(self):
        self.assertTrue(summary(self.rows, "redb", True)["incomplete"])
        for w in (1, 16):
            for rnd in ROUNDS:
                self.rows["sqlite-full", w, False, rnd] = (2, 900, 0)
                self.rows["rocksdb", w, False, rnd] = (1, 1000, 0)
        for mode in ("sqlite-full", "rocksdb"):
            self.assertFalse(summary(self.rows, mode, False)["screen_flags"])
