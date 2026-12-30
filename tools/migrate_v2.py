"""Convert the b9f5377 export, cross-checked against an independent private snapshot."""

import argparse
import hashlib
import json
import os
import re
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import unicodedata
from contextlib import closing
from pathlib import Path

# sqlite_schema.sql drops IF NOT EXISTS. Match complete token sequences, including
# checks, unique constraints, trigger bodies and WITHOUT ROWID, not just names.
SCHEMA = {
    "by_kind": "CREATE INDEX by_kind ON objects(id) WHERE kind='rewrite'",
    "certified": "CREATE TABLE certified (id TEXT PRIMARY KEY, kind TEXT NOT NULL, epoch INTEGER NOT NULL, prefix TEXT) WITHOUT ROWID",
    "check_attempts": "CREATE TABLE check_attempts(candidate TEXT PRIMARY KEY, attempt INTEGER NOT NULL) WITHOUT ROWID",
    "count_object_insert": "CREATE TRIGGER count_object_insert AFTER INSERT ON objects BEGIN UPDATE object_bound SET n=n+1; END",
    "decision_file_v2": "CREATE TABLE decision_file_v2( version TEXT NOT NULL, path TEXT NOT NULL, epoch INTEGER NOT NULL, file_id TEXT NOT NULL, birth TEXT NOT NULL, bytes INTEGER NOT NULL, binding TEXT NOT NULL, PRIMARY KEY(version,path)) WITHOUT ROWID",
    "deliveries": "CREATE TABLE deliveries(sender TEXT NOT NULL, request TEXT NOT NULL, manifest TEXT NOT NULL, complete INTEGER NOT NULL, PRIMARY KEY(sender,request))",
    "failed_checks": "CREATE TABLE failed_checks( candidate TEXT NOT NULL, inputs TEXT NOT NULL, PRIMARY KEY(candidate, inputs) ) WITHOUT ROWID",
    "guard_replacement": "CREATE TRIGGER guard_replacement BEFORE INSERT ON objects WHEN EXISTS(SELECT 1 FROM objects WHERE id=NEW.id) OR EXISTS(SELECT 1 FROM objects WHERE rowid=NEW.rowid) BEGIN UPDATE integrity_epoch SET value=value+1; END",
    "hub_attempts": "CREATE TABLE hub_attempts( candidate TEXT PRIMARY KEY, proof TEXT UNIQUE, attempt INTEGER, generation INTEGER, incomplete INTEGER NOT NULL) WITHOUT ROWID",
    "hub_candidates": "CREATE TABLE hub_candidates( id TEXT NOT NULL, revision INTEGER NOT NULL, answers TEXT NOT NULL, PRIMARY KEY(id,revision)) WITHOUT ROWID",
    "hub_decisions": "CREATE TABLE hub_decisions( comparison TEXT PRIMARY KEY, decision TEXT NOT NULL) WITHOUT ROWID",
    "hub_deliveries": "CREATE TABLE hub_deliveries(version TEXT PRIMARY KEY, sender TEXT) WITHOUT ROWID",
    "hub_failures": "CREATE TABLE hub_failures( candidate TEXT NOT NULL, revision INTEGER NOT NULL, attempt INTEGER NOT NULL, request TEXT NOT NULL, scope TEXT NOT NULL, PRIMARY KEY(candidate,revision,request)) WITHOUT ROWID",
    "hub_leaves": "CREATE TABLE hub_leaves( leaf TEXT PRIMARY KEY, principal TEXT NOT NULL)",
    "hub_owners": "CREATE TABLE hub_owners( request TEXT PRIMARY KEY, owner TEXT NOT NULL, payload TEXT NOT NULL) WITHOUT ROWID",
    "hub_policy": "CREATE TABLE hub_policy( target TEXT PRIMARY KEY CHECK(target='main'), revision INTEGER NOT NULL, data TEXT NOT NULL)",
    "hub_proofs": "CREATE TABLE hub_proofs( id TEXT PRIMARY KEY, revision INTEGER NOT NULL, verifier TEXT NOT NULL) WITHOUT ROWID",
    "identity": "CREATE TABLE identity(actor TEXT PRIMARY KEY)",
    "identity_intents": "CREATE TABLE identity_intents(id TEXT PRIMARY KEY,data TEXT NOT NULL) WITHOUT ROWID",
    "incoming_edits": "CREATE TABLE incoming_edits(id TEXT PRIMARY KEY, data BLOB NOT NULL)",
    "integrity_epoch": "CREATE TABLE integrity_epoch (singleton INTEGER PRIMARY KEY CHECK(singleton=1), value INTEGER NOT NULL)",
    "invalidate_delete": "CREATE TRIGGER invalidate_delete AFTER DELETE ON objects BEGIN UPDATE integrity_epoch SET value=value+1; END",
    "invalidate_update": "CREATE TRIGGER invalidate_update AFTER UPDATE ON objects BEGIN UPDATE integrity_epoch SET value=value+1; END",
    "lab_derived": "CREATE TABLE lab_derived(seq INTEGER PRIMARY KEY,root TEXT NOT NULL)",
    "lab_mode": "CREATE TABLE lab_mode(mode TEXT PRIMARY KEY)",
    "lab_revisions": "CREATE TABLE lab_revisions(seq INTEGER PRIMARY KEY,hash TEXT NOT NULL,body BLOB NOT NULL,depth INTEGER NOT NULL)",
    "mark_unattributed": "CREATE TRIGGER mark_unattributed AFTER INSERT ON objects WHEN NEW.kind='commit' BEGIN INSERT INTO hub_deliveries VALUES(NEW.id,NULL) ON CONFLICT DO NOTHING; END",
    "object_bound": "CREATE TABLE object_bound(singleton INTEGER PRIMARY KEY CHECK(singleton=1), n INTEGER NOT NULL CHECK(n>=0))",
    "objects": "CREATE TABLE objects(id TEXT NOT NULL PRIMARY KEY, kind TEXT NOT NULL, data BLOB NOT NULL)",
    "operations": "CREATE TABLE operations(actor TEXT, request TEXT, payload TEXT NOT NULL, result TEXT NOT NULL, PRIMARY KEY(actor,request)) WITHOUT ROWID",
    "pending_submissions": "CREATE INDEX pending_submissions ON submissions(target) WHERE adopted IS NULL",
    "proof_attempts": "CREATE TABLE proof_attempts( proof TEXT PRIMARY KEY, candidate TEXT, attempt INTEGER) WITHOUT ROWID",
    "queue_blocked": "CREATE TABLE queue_blocked( target TEXT NOT NULL, request TEXT NOT NULL, payload TEXT NOT NULL, context TEXT NOT NULL, PRIMARY KEY(target,request)) WITHOUT ROWID",
    "refs": "CREATE TABLE refs(name TEXT PRIMARY KEY, head TEXT NOT NULL, generation INTEGER NOT NULL)",
    "remote_pins": "CREATE TABLE remote_pins( task TEXT PRIMARY KEY, label TEXT NOT NULL, peer TEXT NOT NULL, head TEXT NOT NULL, generation INTEGER NOT NULL) WITHOUT ROWID",
    "resolutions": "CREATE TABLE resolutions(comparison TEXT PRIMARY KEY, decision TEXT NOT NULL) WITHOUT ROWID",
    "series_requests": "CREATE TABLE series_requests(sender TEXT,request TEXT,base TEXT NOT NULL,head TEXT NOT NULL,done INTEGER NOT NULL,PRIMARY KEY(sender,request)) WITHOUT ROWID",
    "submissions": "CREATE TABLE submissions( target TEXT NOT NULL, request TEXT NOT NULL, payload TEXT NOT NULL, adopted TEXT, PRIMARY KEY(target,request))",
}

REQUIRED = {
    "identity",
    "objects",
    "by_kind",
    "refs",
    "operations",
    "submissions",
    "pending_submissions",
    "integrity_epoch",
    "certified",
    "invalidate_update",
    "invalidate_delete",
    "guard_replacement",
    "object_bound",
    "count_object_insert",
}
META = {"identity", "integrity_epoch", "object_bound"}
TABLES = ["hub_deliveries"] + [
    name
    for name, sql in SCHEMA.items()
    if sql.startswith("CREATE TABLE") and name not in META and name != "hub_deliveries"
]


def require(ok, message):
    if not ok:
        raise ValueError(message)


def tokens(sql):
    return re.findall(r"'[^']*'|\w+|\S", sql)


def validate(db, wal_bytes):
    def scalar(sql):
        [(value,)] = db.execute(sql)
        return value

    db.execute("PRAGMA trusted_schema=OFF")
    db.execute("PRAGMA temp_store=MEMORY")
    if wal_bytes:
        # Recovery must reach the last complete frame, not silently ignore a
        # corrupt/truncated tail or an unrelated WAL. Only checkpoint the copy.
        page = scalar("PRAGMA page_size")
        [(busy, frames, copied)] = db.execute("PRAGMA wal_checkpoint(PASSIVE)")
        require(
            not busy
            and frames == copied
            and frames > 0
            and wal_bytes == 32 + frames * (24 + page),
            "unverified WAL tail (possibly recycled or corrupt); preserve the originals, "
            "recover and verify only on a separate offline copy of the database and WAL",
        )
    db.execute("PRAGMA query_only=ON")
    db.execute("BEGIN")
    require(
        scalar("PRAGMA user_version") == 2 and scalar("PRAGMA application_id") == 0,
        "expected b9f5377 v2",
    )
    seen = set()
    for kind, name, table, sql in db.execute(
        "SELECT type,name,tbl_name,sql FROM sqlite_schema"
    ):
        if (
            sql is None
            and kind == "index"
            and name.startswith(f"sqlite_autoindex_{table}_")
        ):
            continue
        require(
            name in SCHEMA
            and name not in seen
            and sql is not None
            and tokens(sql) == tokens(SCHEMA[name]),
            f"unsupported schema: {name}",
        )
        seen.add(name)
    require(REQUIRED <= seen, f"missing schema: {REQUIRED - seen}")
    for group in (
        {"hub_deliveries", "mark_unattributed"},
        {"hub_policy", "hub_leaves"},
        {"lab_mode", "lab_derived", "lab_revisions"},
    ):
        require(not seen & group or group <= seen, f"partial schema: {group}")
    require(scalar("PRAGMA integrity_check") == "ok", "damaged database")
    if "lab_mode" in seen:
        require(
            scalar("SELECT mode FROM lab_mode")
            in ("tree", "cp8", "cp32", "lazy", "patch"),
            "unsupported lab mode",
        )
    return {
        "schema": "tabula-v2/b9f5377/1",
        "actor": scalar("SELECT actor FROM identity"),
        "delivery": "hub_deliveries" in seen,
        "epoch": scalar("SELECT value FROM integrity_epoch WHERE singleton=1"),
        "bound": scalar("SELECT n FROM object_bound WHERE singleton=1"),
        "submission_seq": scalar("SELECT coalesce(max(rowid),0) FROM submissions"),
        "tables": [
            (name, scalar(f"SELECT count(*) FROM {name}") if name in seen else 0)
            for name in TABLES
        ],
    }


def records(db, name):
    # Column order is the v2 order, except hub_failures.request is its third
    # key. Keep the actual submission rowid even when there are gaps.
    cols = list(db.execute(f"PRAGMA table_info({name})"))
    keys = [c[0] for c in sorted(cols, key=lambda c: c[5]) if c[5]]
    if name == "lab_mode":
        keys = []
    extra = ",rowid" if name == "submissions" else ""
    order = ",".join(str(i + 1) for i in keys) or "1"
    for row in db.execute(f"SELECT *{extra} FROM {name} ORDER BY {order}"):
        values, body = [], b""
        for index, column, kind, required, _, primary in cols:
            value = row[index]
            require(
                (value is None and not (primary or required))
                or type(value) is {"INTEGER": int, "TEXT": str, "BLOB": bytes}[kind],
                f"wrong storage class: {name}.{column}",
            )
            if index in keys:
                continue
            if kind == "BLOB":
                body, value = value, len(value)
            if column in ("complete", "done", "incomplete"):
                require(value in (0, 1), f"invalid flag: {name}.{column}")
                value = bool(value)
            values.append(value)
        if extra:
            values.append(row[-1])
        yield [[row[i] for i in keys], values], body


def name_key(name):
    return unicodedata.normalize("NFD", unicodedata.normalize("NFD", name).casefold())


def stamp(paths):
    # Require the on-disk spelling. An alias could otherwise hide a sidecar
    # when a database is copied between filesystems with different name rules.
    names = {name_key(p.name): p.name for p in paths}
    for entry in paths[0].parent.iterdir():
        require(
            names.get(name_key(entry.name), entry.name) == entry.name,
            f"ambiguous source or sidecar spelling: {entry}",
        )
    result = {}
    for path in paths:
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        require(
            stat.S_ISREG(info.st_mode) and info.st_nlink == 1, f"unsafe source: {path}"
        )
        result[path] = (
            info.st_dev,
            info.st_ino,
            info.st_size,
            info.st_mtime_ns,
            info.st_ctime_ns,
        )
    return result


def checked_stream(db, header, stream, output):
    # Only bytes emitted by the old Repo are forwarded. Check every field and
    # raw blob against the validated pre-open snapshot, even if the old Repo
    # invokes a schema upgrade on its own disposable copy.
    checksum = hashlib.sha256()
    line = stream.readline(65536)
    require(line.endswith(b"\n"), "missing legacy export header")
    require(
        line
        == json.dumps(
            header, sort_keys=True, ensure_ascii=False, separators=(",", ":")
        ).encode()
        + b"\n",
        "legacy header mismatch",
    )
    checksum.update(line)
    output.write(line)
    for name, count in header["tables"]:
        if not count:
            continue
        written = 0
        for record, body in records(db, name):
            row = (
                json.dumps(record, ensure_ascii=False, separators=(",", ":")).encode()
                + b"\n"
            )
            for expected in (row, body):
                part = stream.read(len(expected))
                require(
                    part == expected,
                    f"legacy export mismatch: {name} row {written + 1}",
                )
                checksum.update(part)
                output.write(part)
            written += 1
        require(written == count, f"row count changed: {name}")
    require(not stream.read(1), "trailing legacy data")
    return checksum.hexdigest().encode() + b"\n"


def migrate(source, dest, importer, reader):
    wal, shm, journal = (
        Path(str(source) + suffix) for suffix in ("-wal", "-shm", "-journal")
    )
    paths = [source, wal, shm, journal]
    # Even absent sidecars reserve their names; compare the actual directories.
    collision = dest.parent.samefile(source.parent) and name_key(dest.name) in {
        name_key(p.name) for p in paths
    }
    require(
        not collision and not os.path.lexists(dest),
        "destination must be a new, independent directory",
    )
    before = stamp(paths)
    require(
        source in before and journal not in before,
        "expected offline database without journal",
    )
    with tempfile.TemporaryDirectory() as tmp:
        if reader is None:
            reader = Path(tmp) / "tabula-v2-export"
            subprocess.run(
                [
                    sys.executable,
                    "-I",
                    Path(__file__).resolve().with_name("build_v2_reader.py"),
                    "--scratch",
                    tmp,
                    "--output",
                    reader,
                ],
                check=True,
            )
        copy = Path(tmp) / "snapshot"
        shutil.copyfile(source, copy)
        wal_bytes = 0
        if wal in before:
            snapshot_wal = Path(str(copy) + "-wal")
            shutil.copyfile(wal, snapshot_wal)
            wal_bytes = snapshot_wal.stat().st_size
        require(before == stamp(paths), "source changed during snapshot")
        with closing(sqlite3.connect(copy)) as db:
            header = validate(db, wal_bytes)
            legacy = Path(tmp) / "legacy"
            with closing(sqlite3.connect(legacy)) as snapshot:
                db.backup(snapshot)
            with (
                subprocess.Popen([reader, legacy], stdout=subprocess.PIPE) as old,
                subprocess.Popen([importer, dest], stdin=subprocess.PIPE) as child,
            ):
                checksum = checked_stream(db, header, old.stdout, child.stdin)
                require(old.wait() == 0, "legacy export failed")
                require(before == stamp(paths), "source changed during migration")
                child.stdin.write(checksum)
                child.stdin.close()
                require(child.wait() == 0, "import failed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("dest", type=Path)
    parser.add_argument(
        "--reader",
        help="reuse a trusted b9f5377 tabula-v2-export (default: build the pinned archive privately)",
    )
    parser.add_argument("--importer", default="tabula-import")
    args = parser.parse_args()
    try:
        migrate(args.source, args.dest, args.importer, args.reader)
    except (ValueError, OSError, sqlite3.Error, subprocess.CalledProcessError) as error:
        parser.exit(1, f"migration failed: {error}\n")
