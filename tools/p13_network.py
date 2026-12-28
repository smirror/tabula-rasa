"""Real one-shot TLS peers. Synthetic stores, loopback and ephemeral keys only."""

import argparse
import hashlib
import json
import selectors
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path


def issue(root):
    def openssl(*args):
        subprocess.run(
            ["openssl", *args],
            cwd=root,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
            timeout=15,
        )

    openssl(
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-days",
        "1",
        "-subj",
        "/CN=Test CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
    )
    for i, name in enumerate(("hub", "a", "b", "copy", "other"), start=1):
        openssl(
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            f"{name}.key",
            "-out",
            "leaf.csr",
            "-subj",
            f"/CN={name}",
        )
        ext = "serverAuth" if name == "hub" else "clientAuth"
        (root / "ext").write_text(
            f"basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={ext}\nsubjectAltName=DNS:localhost\n"
        )
        openssl(
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-set_serial",
            str(i),
            "-out",
            f"{name}.pem",
            "-days",
            "1",
            "-extfile",
            "ext",
        )
        (root / f"{name}.key").chmod(0o600)


class Lab:
    def __init__(self, root, binary):
        self.root = root
        self.binary = binary
        issue(root)
        for name in ("hub", "a", "b", "copy", "other"):
            (root / name).mkdir()
            self.cli(name, "init")

    def cli(self, who, *args, fail=False):
        p = subprocess.run(
            [self.binary, "--db", "repo", *args],
            cwd=self.root / who,
            capture_output=True,
            timeout=60,
            check=False,
        )
        if fail:
            assert p.returncode != 0, args
            return None
        assert p.returncode == 0, (args[:3], p.stderr.decode()[:400])
        return json.loads(p.stdout) if p.stdout else None

    def scalar(self, who, sql):
        with closing(
            sqlite3.connect(f"file:{self.root / who / 'repo'}?mode=ro", uri=True)
        ) as db:
            return db.execute(sql).fetchone()[0]

    def rpc(
        self,
        who,
        *args,
        write=False,
        fail=False,
        pin=None,
        server_pin="hub",
        name="localhost",
    ):
        def keys(own, peer):
            return [
                "--ca",
                "../ca.pem",
                "--cert",
                f"../{own}.pem",
                "--key",
                f"../{own}.key",
                "--peer",
                f"../{peer}.pem",
            ]

        cmd = [self.binary, "--db", "repo", "serve-once", *keys("hub", pin or who)]
        if write:
            cmd.append("--allow-write")
        with subprocess.Popen(
            cmd, cwd=self.root / "hub", stdout=subprocess.PIPE, stderr=subprocess.PIPE
        ) as srv:
            try:
                with selectors.DefaultSelector() as sel:
                    sel.register(srv.stdout, selectors.EVENT_READ)
                    assert sel.select(timeout=10), "server failed to bind"
                    address = json.loads(srv.stdout.readline())["address"]
                assert address.startswith("127.0.0.1:")
                result = self.cli(
                    who,
                    "remote",
                    "--addr",
                    address,
                    "--name",
                    name,
                    *keys(who, server_pin),
                    *args,
                    fail=fail,
                )
                out, err = srv.communicate(timeout=10)
                if fail:
                    assert srv.returncode != 0, "unexpected server success"
                    print("denied", who, args[0], flush=True)
                    return None
                assert srv.returncode == 0, err.decode()[:400]
                remote = json.loads(out)
                assert (
                    remote["sent"] == result["received"]
                    and remote["received"] == result["sent"]
                )
                print(
                    "tls", who, args[0], result["sent"], result["received"], flush=True
                )
                return result["result"]
            finally:
                if srv.poll() is None:
                    srv.kill()
                    srv.wait(timeout=10)

    def save(self, who, task, request, entries):
        tip = self.cli(who, "tip", task)
        for path, body in entries.items():
            (self.root / who / path).write_bytes(body)
        return self.cli(
            who,
            "record-fast",
            task,
            tip["head"],
            str(tip["generation"]),
            ".",
            request,
            request,
            *entries,
        )["head"]


def exercise(lab):
    c = lab.cli
    net = lab.rpc
    main = c("hub", "tip", "main")
    base = lab.save(
        "hub", "work", "seed", {"x": b"old", "y": b"old", "large": b"Z" * 1048576}
    )
    fetch = ("fetch", base, "x", "y", "absent")
    net("other", *fetch, pin="a", fail=True)
    net("a", *fetch, server_pin="b", fail=True)
    net("a", *fetch, name="not-local.invalid", fail=True)
    assert lab.scalar("a", "SELECT count(*) FROM objects") == 2
    net("a", *fetch)
    assert (
        lab.scalar("a", "SELECT sum(length(data)) FROM objects WHERE kind='blob'") == 3
    )
    c("a", "audit", base, fail=True)
    c("a", "branch", "job", base)
    head = lab.save("a", "job", "update", {"x": b"alpha", "y": b"beta"})
    push = ("push", base, head, "deliver")
    net("a", *push, fail=True)
    part = net("a", *push, "--limit", "1", write=True)
    assert not part["complete"] and part["remaining"] == 1 and part["blobs"] == 1
    c("hub", "show", head, fail=True)
    net("a", "submit", "main", head, "queue", write=True, fail=True)
    done = net("a", *push, write=True)
    assert done["complete"] and done["blobs"] == 1
    replay = net("a", *push, write=True)
    assert replay["replay"] and replay["blobs"] == 0
    assert lab.scalar("hub", "SELECT count(*) FROM submissions") == 0
    sub = ("submit", "main", head, "queue")
    net("a", *sub, fail=True)
    receipt = net("a", *sub, write=True)
    assert receipt == net("a", *sub, write=True)
    assert receipt["adopted"] is None
    net("a", "submit", "main", base, "queue", write=True, fail=True)
    assert lab.scalar("hub", "SELECT count(*) FROM submissions") == 1
    assert c("hub", "tip", "main") == main
    assert (
        lab.scalar("a", "SELECT max(length(data)) FROM objects WHERE kind='blob'") == 5
    )
    c("hub", "audit", head)
    expected = hashlib.sha256(f'file-id-v1\0["{base}","x"]'.encode()).hexdigest()
    trace = net("other", "identity", head, "x")
    assert trace["file_id"] == expected
    assert c("other", "file-id", head, "x") == trace == c("hub", "file-id", head, "x")
    assert lab.scalar("other", "SELECT count(*) FROM objects WHERE kind='blob'") == 0
    part = net("copy", "pull", head, "full", "--limit", "1")
    assert part["transferred"] == 1 and not part["complete"]
    net("copy", "pull", base, "full", fail=True)
    done = net("copy", "pull", head, "full")
    assert done["complete"] and done["reused"] > part["reused"]
    replay = net("copy", "pull", head, "full")
    assert replay["replay"] and replay["transferred"] == 0
    c("copy", "audit", head)
    assert c("copy", "file-id", head, "x") == trace
    c("copy", "restore-all", head, "out")
    assert {p.name: p.read_bytes() for p in (lab.root / "copy" / "out").iterdir()} == {
        "x": b"alpha",
        "y": b"beta",
        "large": b"Z" * 1048576,
    }
    assert c("copy", "tip", "main") == main
    print("verified sparse delivery, replay, full resume, restoration, unchanged main")

    # Lose a selected body on synthetic B. This forces a real mid-RPC EOF
    # after one checkpoint, not an agreed pause via --limit.
    net("b", *fetch)
    c("b", "branch", "job", base)
    second = lab.save("b", "job", "update", {"x": b"second-x", "y": b"second-y"})
    with closing(sqlite3.connect(lab.root / "b" / "repo")) as db:
        rows = db.execute(
            "SELECT id,kind,data FROM objects WHERE kind='blob' AND length(data)=8 ORDER BY id"
        ).fetchall()
        assert len(rows) == 2
        db.execute("DELETE FROM objects WHERE id=?", [rows[-1][0]])
        db.commit()
        transfer = ("push", base, second, "broken")
        net("b", *transfer, write=True, fail=True)
        c("hub", "show", second, fail=True)
        assert (
            lab.scalar(
                "hub",
                "SELECT count(*) FROM objects WHERE kind='blob' AND length(data)=8",
            )
            == 1
        )
        db.execute("INSERT INTO objects(id,kind,data) VALUES(?,?,?)", rows[-1])
        db.commit()
    completed = net("b", *transfer, write=True)
    assert completed["complete"] and completed["blobs"] == 1
    c("hub", "audit", second)
    assert c("hub", "tip", "main") == main
    print("mid-stream EOF after one body; fixed source and resumed missing body only")


def run(test):
    ap = argparse.ArgumentParser()
    ap.add_argument("binary", type=Path)
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(dir=Path("target/p12-15").resolve()) as tmp:
        test(Lab(Path(tmp), args.binary.resolve()))
    assert not Path(tmp).exists()


if __name__ == "__main__":
    run(exercise)
