"""Set TABULA_IMPORT and TABULA_V2_READER to exercise both migration binaries."""

import hashlib
import io
import json
import os
import shutil
import sqlite3
import subprocess
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

import migrate_v2 as v2


def fixture(db):
    for kind in ("TABLE", "INDEX", "TRIGGER"):
        for sql in v2.SCHEMA.values():
            if sql.startswith("CREATE " + kind):
                db.execute(sql)
    db.executescript("""
        PRAGMA user_version=2;
        INSERT INTO identity VALUES('0123456789abcdef0123456789abcdef');
        INSERT INTO integrity_epoch VALUES(1,5);
        INSERT INTO object_bound VALUES(1,10);
        INSERT INTO lab_mode VALUES('tree');
        INSERT INTO hub_attempts VALUES('a',NULL,0,NULL,1);
        INSERT INTO hub_failures VALUES('a',7,3,'req','[]');
        INSERT INTO failed_checks VALUES('a','["x"]'),('a','["y"]');
    """)

    def put(kind, value):
        raw = json.dumps(value).encode()
        address = hashlib.sha256(kind.encode() + b"\0" + raw).hexdigest()
        db.execute("INSERT INTO objects VALUES(?,?,?)", (address, kind, raw))
        return address

    node = put("node", {"file": None, "children": {}})
    head = put(
        "commit",
        {
            "parents": [],
            "snapshot": node,
            "author": "a",
            "operation": "init",
            "message": "",
        },
    )
    db.execute("INSERT INTO refs VALUES('main',?,0),('work',?,2)", (head, head))
    payload = json.dumps({"request": "r", "source": head, "after": []})
    db.execute(
        "INSERT INTO submissions(rowid,target,request,payload) VALUES(19,'main','r',?)",
        (payload,),
    )
    db.commit()


class Reader(unittest.TestCase):
    @unittest.skipUnless(os.getenv("TABULA_V2_READER"), "set TABULA_V2_READER")
    def test_legacy_rows_are_authoritative_and_independently_checked(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "private"
            with closing(sqlite3.connect(path)) as db:
                fixture(db)
                db.commit()
            data = subprocess.check_output(
                [os.environ["TABULA_V2_READER"], path], timeout=60
            )
            with closing(sqlite3.connect(":memory:")) as db:
                fixture(db)
                db.commit()
                header = v2.validate(db, 0)
                out = io.BytesIO()
                digest = v2.checked_stream(db, header, io.BytesIO(data), out)
                self.assertEqual(out.getvalue(), data)
                self.assertEqual(
                    digest, hashlib.sha256(data).hexdigest().encode() + b"\n"
                )
                with self.assertRaisesRegex(ValueError, "legacy header mismatch"):
                    v2.checked_stream(db, header, io.BytesIO(b" " + data), io.BytesIO())
                for broken in [
                    data[:-1],
                    data + b"extra",
                    data.replace(b'"work"', b'"lost"', 1),
                ]:
                    with self.assertRaisesRegex(
                        ValueError, "legacy export mismatch|trailing legacy data"
                    ):
                        v2.checked_stream(db, header, io.BytesIO(broken), io.BytesIO())

    def test_columns(self):
        with closing(sqlite3.connect(":memory:")) as db:
            fixture(db)
            header = v2.validate(db, 0)
            self.assertEqual(header["submission_seq"], 19)
            self.assertTrue(header["delivery"])
            self.assertEqual(
                list(v2.records(db, "hub_failures")),
                [([["a", 7, "req"], [3, "[]"]], b"")],
            )
            self.assertEqual(
                list(v2.records(db, "hub_attempts")),
                [([["a"], [None, 0, None, True]], b"")],
            )
            self.assertEqual(next(v2.records(db, "submissions"))[0][1][1:], [None, 19])
            self.assertEqual(dict(header["tables"])["failed_checks"], 2)

    def test_reject_incompatible(self):
        for sql in (
            "PRAGMA user_version=1",
            "CREATE TABLE unknown(id TEXT)",
            "ALTER TABLE refs ADD COLUMN extra TEXT",
            "DROP TRIGGER mark_unattributed",
            "INSERT INTO identity VALUES('other')",
        ):
            with self.subTest(sql=sql), closing(sqlite3.connect(":memory:")) as db:
                fixture(db)
                db.execute(sql)
                db.commit()
                with self.assertRaises(ValueError):
                    v2.validate(db, 0)

    @unittest.skipUnless(
        os.getenv("TABULA_IMPORT") and os.getenv("TABULA_V2_READER"),
        "set TABULA_IMPORT and TABULA_V2_READER",
    )
    def test_offline_wal(self):
        importer = os.environ["TABULA_IMPORT"]
        reader = os.environ["TABULA_V2_READER"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src, wal, dest = root / "source", root / "source-wal", root / "store"
            with closing(sqlite3.connect(root / "writer")) as db:
                db.execute("PRAGMA journal_mode=WAL")
                fixture(db)
                shutil.copyfile(root / "writer", src)
                shutil.copyfile(root / "writer-wal", wal)
            before = (src.read_bytes(), wal.read_bytes())
            with self.assertRaisesRegex(ValueError, "missing legacy export header"):
                v2.migrate(src, dest, importer, "/usr/bin/true")
            self.assertFalse(dest.exists())
            self.assertEqual((src.read_bytes(), wal.read_bytes()), before)
            # Simulate a legacy open changing a same-length blob. Neither the
            # original nor the independent comparison snapshot may see the edit.
            mutator = root / "mutating-reader"
            mutator.write_text("""#!/usr/bin/env python3
import os, sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("DROP TRIGGER invalidate_update")
    db.execute("UPDATE objects SET data = zeroblob(length(data))")
reader = os.environ["TABULA_V2_READER"]
os.execl(reader, reader, sys.argv[1])
""")
            mutator.chmod(0o700)
            with self.assertRaisesRegex(ValueError, "legacy export mismatch: objects"):
                v2.migrate(src, dest, importer, mutator)
            self.assertFalse(dest.exists())
            self.assertEqual((src.read_bytes(), wal.read_bytes()), before)
            v2.migrate(src, dest, importer, reader)
            self.assertTrue(dest.is_dir())
            with self.assertRaises(ValueError):
                v2.migrate(src, dest, importer, reader)
            self.assertEqual((src.read_bytes(), wal.read_bytes()), before)
            self.assertFalse((root / "source-shm").exists())
            wal.write_bytes(before[1][:-1])
            with self.assertRaises((ValueError, sqlite3.Error)):
                v2.migrate(src, root / "invalid", importer, reader)
            self.assertFalse((root / "invalid").exists())


@unittest.skipUnless(
    os.getenv("TABULA_IMPORT"), "set TABULA_IMPORT to the built importer"
)
class Importer(unittest.TestCase):
    def setUp(self):
        with closing(sqlite3.connect(":memory:")) as db:
            fixture(db)
            (self.root,) = db.execute(
                "SELECT id FROM objects WHERE kind='node'"
            ).fetchone()
            self.header = v2.validate(db, 0)
            self.rows = {
                name: list(v2.records(db, name)) for name, _ in self.header["tables"]
            }

    def check_import(self, error=None, **overrides):
        # Recount and re-sign mutations so they exercise the Rust row checks.
        rows = {**self.rows, **overrides}
        header = dict(
            self.header, tables=[(name, len(items)) for name, items in rows.items()]
        )
        stream = bytearray(json.dumps(header).encode() + b"\n")
        for items in rows.values():
            for record, body in items:
                stream.extend(json.dumps(record).encode() + b"\n" + body)
        stream.extend(hashlib.sha256(stream).hexdigest().encode() + b"\n")
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "store"
            result = subprocess.run(
                [os.environ["TABULA_IMPORT"], dest],
                input=bytes(stream),
                capture_output=True,
                check=False,
                timeout=60,
            )
            if error is None:
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(dest.is_dir())
            else:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error.encode(), result.stderr)
                self.assertFalse(dest.exists())

    def test_policy(self):
        leaf = "a" * 64
        self.rows["hub_leaves"] = [([[leaf], ["alice"]], b"")]
        for grants, error in (
            (["read", "submit"], None),
            (["bogus"], "unknown hub grant"),
            (["answer", "verify"], "author cannot be an operator"),
        ):
            with self.subTest(grants=grants):
                policy = {
                    "rule": {"required": [], "version": "1", "environment": "test"},
                    "members": {"alice": {"leaves": [leaf], "grants": grants}},
                }
                self.check_import(
                    error, hub_policy=[([["main"], [1, json.dumps(policy)]], b"")]
                )

    def test_pending_submissions(self):
        [_, [payload, _, _]], _ = self.rows["submissions"][0]
        tip = json.dumps({"head": json.loads(payload)["source"], "generation": 1})
        self.check_import(
            submissions=[
                *self.rows["submissions"],
                ([["work", "r"], [payload, None, 7]], b""),
                ([["done", "r"], [payload, tip, 12]], b""),
            ]
        )

    def frame(self, key, stored_depth=0, **fields):
        data = {
            "seq": key,
            "parents": [] if key == 1 else [1],
            "depth": stored_depth,
            "root": self.root,
        }
        body = json.dumps({**data, **fields}).encode()
        address = hashlib.sha256(b"revision\0" + body).hexdigest()
        return [[key], [address, len(body), stored_depth]], body

    def test_patch_recovery(self):
        self.rows["lab_mode"] = [([[], ["patch"]], b"")]
        first = self.frame(
            1, root=None, changes={"x": None}, needs={"x": 0}, frontier=[1]
        )
        second = self.frame(
            2, root=None, changes={"y": None}, needs={"y": 0}, frontier=[1, 2]
        )

        def merge(writer, frontier):
            return self.frame(
                3,
                root=None,
                parents=[2, 1],
                changes={"x": None},
                needs={"x": writer},
                frontier=frontier,
            )

        self.check_import(lab_revisions=[merge(1, [2, 3]), first, second])
        for revisions in (
            [self.frame(1, root=None, frontier=[])],
            [first, second, merge(0, [2, 3])],
            [first, second, merge(1, [3])],
        ):
            with self.subTest(revisions=revisions):
                self.check_import("damaged dependencies", lab_revisions=revisions)

    def test_lab(self):
        frame = self.frame
        first, second = frame(1), frame(2)
        self.check_import(lab_revisions=[second, first])
        self.check_import(
            lab_mode=[([[], ["cp8"]], b"")],
            lab_revisions=[frame(1, root=None), frame(2, stored_depth=1, root=None)],
            lab_derived=[([[1], [self.root]], b"")],
        )
        self.check_import(lab_mode=[])
        self.check_import("invalid lab mode count", lab_mode=[], lab_revisions=[first])
        self.check_import("unsupported lab mode", lab_mode=[([[], ["append"]], b"")])
        self.check_import(
            "invalid lab sequence",
            lab_derived=[([[2], [self.root]], b"")],
            lab_revisions=[first],
        )
        for row, error in (
            (frame(3), "invalid lab sequence"),
            (frame(2, depth=1), "wrong revision depth"),
            (frame(2, seq=3), "invalid lab parent/sequence"),
            (frame(2, parents=[2]), "invalid lab parent/sequence"),
            (frame(2, needs={"x": 2}), "invalid lab dependency"),
            (frame(2, root=None), "missing tree root"),
        ):
            with self.subTest(row=row):
                self.check_import(error, lab_revisions=[first, row])

    def test_field_counts(self):
        for values in (["a"], ["a", 0, "extra"]):
            with self.subTest(values=values):
                self.check_import("wrong field count", refs=[([["main"], values], b"")])


if __name__ == "__main__":
    unittest.main()
