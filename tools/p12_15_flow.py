"""End-to-end CLI oracle. Never opens the implementation's tree or history tables."""

import hashlib
import json

from p13_network import run


def identifier(version, path):
    raw = json.dumps([version, path], separators=(",", ":")).encode()
    return hashlib.sha256(b"file-id-v1\x00" + raw).hexdigest()


def exercise(lab):
    c = lab.cli
    rpc = lab.rpc
    genesis = c("hub", "tip", "main")
    root = genesis["head"]
    common = {
        "x": b"base\n",
        "old": b"tool\n",
        "moved": b"retired\n",
        "again": b"same bytes\n",
        "twin": b"tool\n",
        "binary": bytes(range(256)) * 4096,
    }
    common.update({f"f{i}": f"unrelated:{i}".encode() for i in range(32)})
    (lab.root / "hub" / "old").touch(mode=0o700)
    base = lab.save("hub", "work", "seed", common)
    candidate = c("hub", "propose", "main", base)
    proof = c(
        "hub",
        "verify",
        candidate,
        "x",
        "old",
        "--",
        "/bin/sh",
        "-ec",
        "test -x old; grep -qx base x",
    )
    assert c("hub", "adopt", proof, "publish-seed")["head"] == base
    for who, paths in [("a", ["x", "old", "moved", "again"]), ("b", ["x", "new"])]:
        rpc(who, "fetch", base, *paths)
        c(who, "branch", "job", base)
        c(who, "audit", base, fail=True)
    retired = c(
        "a",
        "record-fast",
        "job",
        base,
        "0",
        ".",
        "retire",
        "retire",
        "--delete",
        "moved",
        "--delete",
        "again",
    )["head"]
    (lab.root / "a" / "x").write_bytes(b"alpha\n")
    (lab.root / "a" / "again").write_bytes(common["again"])
    a0 = c(
        "a",
        "record-fast",
        "job",
        retired,
        "1",
        ".",
        "a-change",
        "A",
        "x",
        "again",
        "--rename",
        "old:moved",
    )["head"]
    a = c("a", "rewrite", "job", a0, "2", "reword", "amend", "edited message")["head"]
    b = lab.save("b", "job", "b-change", {"x": b"beta\n", "new": b"created\n"})
    # B arrives first. A has never received B or a complete baseline.
    part = rpc("b", "push", base, b, "delta", "--limit", "1", write=True)
    assert not part["complete"]
    c("hub", "show", b, fail=True)
    assert rpc("b", "push", base, b, "delta", write=True)["complete"]
    br = rpc("b", "submit", "main", b, "offer", write=True)["submission"]["request"]
    candidate = c("hub", "batch", "main")["candidate"]
    proof = c(
        "hub",
        "verify",
        candidate,
        "x",
        "new",
        "--",
        "/bin/sh",
        "-ec",
        "grep -qx beta x; grep -qx created new",
    )
    assert c("hub", "adopt", proof, "accept-b")["head"] == b
    result = rpc("a", "push", base, a, "delta", write=True)
    assert result["complete"] and result["edits"] == 1
    ar = rpc("a", "submit", "main", a, "offer", write=True)["submission"]["request"]
    assert ar != br
    assert c("hub", "status", "main", ar)["adopted"] is None
    for who in ("a", "b"):
        assert (
            lab.scalar(who, "SELECT max(length(data)) FROM objects WHERE kind='blob'")
            < 100
        )
    batch = c("hub", "batch", "main")
    assert batch["candidate"] is None and set(batch["conflicts"]) == {ar}
    answer = lab.root / "hub" / "answer"
    answer.mkdir()
    (answer / "x").write_bytes(b"intermediate\n")
    conflict = batch["details"][ar]
    assert (conflict["base"], conflict["left"], conflict["right"]) == (base, b, a)
    assert set(conflict["paths"]) == {"x"}
    merged_candidate = c("hub", "resolve", conflict["id"], "answer", "x")
    merged = c("hub", "candidate", merged_candidate)["head"]
    stale = c("hub", "verify", merged_candidate, "x", "--", "/usr/bin/true")
    check = [
        "x",
        "new",
        "moved",
        "--",
        "/bin/sh",
        "-ec",
        "test -x moved; grep -qx created new; grep -qx combined x",
    ]
    c("hub", "verify", merged_candidate, *check, fail=True)
    c("hub", "adopt", stale, "stale", fail=True)
    assert c("hub", "tip", "main")["head"] == b
    (answer / "x").write_bytes(b"combined\n")
    fixed = c("hub", "correct", merged_candidate, "answer", "x")
    verified = c("hub", "verify", fixed, *check)
    adopted = c("hub", "adopt", verified, "final")
    final = adopted["head"]
    assert final == c("hub", "candidate", fixed)["head"]
    assert c("hub", "status", "main", ar)["adopted"] == adopted
    assert c("hub", "status", "main", br)["adopted"]["head"] == b
    # The offline derivation after a sparse proof must agree before and after gc.
    expected_move = identifier(base, "old")
    for name, expected in [
        ("moved", expected_move),
        ("again", identifier(a0, "again")),
    ]:
        witness = rpc("other", "identity", final, name)
        assert witness["file_id"] == expected != identifier(base, name)
        step = next(x for x in witness["lineage"] if x["version"]["id"] == merged)
        assert step["relation"] == "replace" and step["compared_to"] == {
            "id": base,
            "path": name,
        }
        assert c("other", "file-id", final, name) == witness
    print(
        "one-sided move onto retired name and byte-identical recreation retain distinct origins through TLS merge"
    )
    assert lab.scalar("other", "SELECT count(*) FROM objects WHERE kind='blob'") == 0
    assert c("other", "successors", a0) == []
    plan = c("hub", "gc")
    assert plan["certificates"] > 0
    assert c("hub", "gc", "--apply", plan["token"]) == plan
    assert c("hub", "adopt", verified, "final") == adopted
    assert rpc("a", "submit", "main", a, "offer", write=True)["adopted"] == adopted
    assert c("hub", "status", "main", br)["adopted"]["head"] == b
    print(
        "conflict, invalidated proof, correction, recheck, publication, gc/replay OK",
        flush=True,
    )
    # Stop using both working stores. Restore from hub into a fresh store.
    assert lab.scalar("copy", "SELECT count(*) FROM objects") == 2
    assert not rpc("copy", "pull", final, "restore", "--limit", "2")["complete"]
    report = rpc("copy", "pull", final, "restore")
    assert report["complete"] and report["reused"] >= 2
    assert c("copy", "tip", "main") == genesis
    assert c("copy", "successors", a0)[0]["new"] == [a]
    assert c("other", "file-id", final, "moved")["file_id"] == expected_move

    # The independent model is built only from authored bytes, explicit
    # operations and their opaque version IDs, not diffs or snapshots from hub.
    renamed = {**common, "x": b"alpha\n", "moved": common["old"]}
    del renamed["old"]
    b_files = {**common, "x": b"beta\n", "new": b"created\n"}
    mid = {**renamed, "new": b_files["new"], "x": b"intermediate\n"}
    versions = {
        root: ([], {}, "init"),
        base: ([root], common, "seed"),
        retired: (
            [base],
            {p: v for p, v in common.items() if p not in ("moved", "again")},
            "retire",
        ),
        a0: ([retired], renamed, "a-change"),
        a: ([retired], renamed, "reword"),
        b: ([base], b_files, "b-change"),
        merged: ([b, a], mid, "merge"),
        final: ([merged], {**mid, "x": b"combined\n"}, "correct"),
    }
    assert len(versions) == 8
    assert lab.scalar(
        "copy", "SELECT count(*) FROM objects WHERE kind='commit'"
    ) == len(versions)
    checked = 0
    for i, (version, (parents, files, op)) in enumerate(versions.items()):
        c("copy", "audit", version)
        info = c("copy", "show", version)
        assert info["parents"] == parents and info["operation"] == op, (
            i,
            info["operation"],
        )
        directory = f"v{i}"
        c("copy", "restore-all", version, directory)
        restored = lab.root / "copy" / directory
        assert {p.name for p in restored.iterdir()} == set(files)
        for p, data in files.items():
            f = restored / p
            assert f.is_file() and not f.is_symlink() and f.read_bytes() == data
            replacement = version in (a0, a, merged, final)
            moved = p == "moved" and replacement
            assert bool(f.stat().st_mode & 0o111) == (p == "old" or moved), (i, p)
            created = a0 if replacement and p == "again" else b if p == "new" else base
            expected = identifier(created, "old" if moved else p)
            assert c("copy", "file-id", version, p)["file_id"] == expected, (i, p)
            checked += 1
    print(
        "independent oracle: versions",
        len(versions),
        "entries",
        checked,
        "all bytes, modes, parents, operations, file IDs match",
    )


if __name__ == "__main__":
    run(exercise)
