"""Offline migration must not publish over SQLite's reserved names."""

import shutil
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

import migrate_v2 as v2


class MigrationPaths(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "Café"
        self.source.write_bytes(b"original")

    def test_reserved_names_even_without_sidecars(self):
        alias = self.root / "alias"
        alias.symlink_to(self.root, target_is_directory=True)
        for parent in (self.root, alias):
            for suffix in ("", "-wal", "-shm", "-journal"):
                for name in ("CAFÉ" + suffix.upper(), "Cafe\u0301" + suffix):
                    with (
                        self.subTest(parent=parent, name=name),
                        self.assertRaisesRegex(ValueError, "independent directory"),
                    ):
                        v2.migrate(self.source, parent / name, "unused", "unused")
        self.assertEqual(self.source.read_bytes(), b"original")
        self.assertEqual(set(self.root.iterdir()), {alias, self.source})

    def test_ambiguous_sidecar_is_not_ignored(self):
        for suffix in ("-WAL", "-SHM", "-JOURNAL"):
            with self.subTest(suffix=suffix):
                sidecar = self.root / ("cafe\u0301" + suffix)
                sidecar.write_bytes(b"sidecar")
                with self.assertRaisesRegex(ValueError, "ambiguous source"):
                    v2.migrate(self.source, self.root / "store", "unused", "unused")
                self.assertEqual(sidecar.read_bytes(), b"sidecar")
                sidecar.unlink()

    def test_alias_of_source_with_wal(self):
        wal = self.root / "Café-wal"
        wal.write_bytes(b"wal")
        with self.assertRaisesRegex(ValueError, "ambiguous source"):
            v2.migrate(self.root / "CAFÉ", self.root / "store", "unused", "unused")
        self.assertEqual(wal.read_bytes(), b"wal")

    def test_unverified_whole_frame_preserves_originals(self):
        writer = self.root / "writer"
        wal = self.root / "Café-wal"
        with closing(sqlite3.connect(writer)) as db:
            db.execute("PRAGMA journal_mode=WAL")
            db.execute("CREATE TABLE t(x)")
            page = db.execute("PRAGMA page_size").fetchone()[0]
            shutil.copyfile(writer, self.source)
            data = (self.root / "writer-wal").read_bytes()
            wal.write_bytes(data + data[-(24 + page) :])
        before = (self.source.read_bytes(), wal.read_bytes())
        dest = self.root / "store"
        with self.assertRaisesRegex(ValueError, "unverified WAL tail.*offline copy"):
            v2.migrate(self.source, dest, "unused", "unused")
        self.assertEqual((self.source.read_bytes(), wal.read_bytes()), before)
        self.assertEqual(set(self.root.iterdir()), {writer, self.source, wal})


if __name__ == "__main__":
    unittest.main()
