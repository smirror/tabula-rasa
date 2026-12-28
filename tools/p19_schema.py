"""Closed application schemas for the P19 synthetic frame audit, not production parsing."""

import re


def fields(value, names):
    assert type(value) is dict and set(value) == set(names.split()), names


def number(n):
    assert type(n) is int and n >= 0


def identifier(key):
    assert type(key) is str and re.fullmatch("[a-f0-9]{64}", key)


def receipt(key):
    assert type(key) is str and re.fullmatch(
        r"hub/(?:[abc]|p(?:0[3-9]|1[0-5]))/(?:job|job-0|follow|next)", key
    )


def tip(t):
    fields(t, "head generation")
    identifier(t["head"])
    number(t["generation"])


def status(result):
    fields(result, "submission target adopted")
    assert result["target"] == "main"
    sub = result["submission"]
    fields(sub, "source request after")
    identifier(sub["source"])
    receipt(sub["request"])
    assert sub["after"] == (["hub/a/job"] if sub["request"] == "hub/a/follow" else [])
    if result["adopted"] is not None:
        tip(result["adopted"])


def push(report, base, head):
    counters = "blob_bytes blobs changed_paths commits edits history_bytes manifest_bytes need_bytes path_bytes remaining"
    fields(report, "base head complete replay " + counters)
    assert (report["base"], report["head"]) == (base, head)
    assert report["complete"] is True and type(report["replay"]) is bool
    for k in counters.split():
        number(report[k])


def inspect(result, allowed):
    base = "conflict main state status "
    status(result["status"])
    tip(result["main"])
    c = result["conflict"]
    if result["state"] == "ready":
        fields(result, base + "reused")
        assert c is None and result["reused"] is True
    elif result["state"] == "failed":
        fields(result, base + "scope candidate failures")
        assert c is None and result["scope"] in (["x"], ["y"])
        identifier(result["candidate"])
        assert result["failures"] == [
            {"candidate": result["candidate"], "scope": result["scope"]}
        ]
    else:
        assert result["state"] == "conflict"
        fields(result, base + "evidence")
        fields(c, "base left right left_moves right_moves paths id")
        for k in ["base", "left", "right", "id"]:
            identifier(c[k])
        assert c["left_moves"] == c["right_moves"] == []
        assert (
            c["left"] == result["main"]["head"]
            and c["right"] == result["status"]["submission"]["source"]
        )
        assert (
            type(c["paths"]) is dict
            and set(c["paths"]) == allowed
            or (allowed == {"x", "y"} and set(c["paths"]) == {"x"})
        )
        for sides in c["paths"].values():
            fields(sides, "base left right kind")
            assert sides["kind"] == "content"
            for side in ("base", "left", "right"):
                fields(sides[side], "data executable")
                assert sides[side]["executable"] is False
                data = sides[side]["data"]
                assert type(data) is list and all(
                    type(b) is int and 0 <= b <= 255 for b in data
                )
        fields(result["evidence"], "paths")
        evidence = result["evidence"]["paths"]
        assert type(evidence) is dict and set(evidence) == allowed
        for path, item in evidence.items():
            fields(item, "answered identities key kind")
            assert item["kind"] == "content" and item["answered"] is (
                path not in c["paths"]
            )
            identifier(item["key"])
            fields(item["identities"], "base left right")
            for key in item["identities"].values():
                identifier(key)


def control(op, v, allowed):
    if op == "hub inspect":
        inspect(v, allowed)
    elif op in ("hub tip", "hub publish"):
        tip(v)
    elif op in ("hub submit", "hub status"):
        status(v)
    elif op == "hub check":
        fields(v, "proof reused")
        identifier(v["proof"])
        assert type(v["reused"]) is bool
    elif op == "hub answer":
        fields(v, "accepted")
        assert v["accepted"] is True
    elif op == "hub correct":
        fields(v, "candidate")
        identifier(v["candidate"])
    elif op == "hub settle":
        fields(v, "adopted proof replay")
        identifier(v["proof"])
        tip(v["adopted"])
        assert v["replay"] is False
    else:
        assert op in ("hub select", "hub prepare")
        fields(v, "candidate conflicts deferred details included reused waiting")
        assert v["details"] == v["waiting"] == {} and v["deferred"] == []
        if v["candidate"] is not None:
            identifier(v["candidate"])
        for k in ("included", "reused"):
            assert type(v[k]) is list and len(v[k]) <= 16
            for name in v[k]:
                receipt(name)
        assert type(v["conflicts"]) is dict and len(v["conflicts"]) <= 7
        for name, reason in v["conflicts"].items():
            receipt(name)
            assert allowed == {"shared"} and re.fullmatch(
                r"conflict: shared; base=[a-f0-9]{64}, left=[a-f0-9]{64}, right=[a-f0-9]{64}",
                reason,
            )


def must_reject(check, *args):
    try:
        check(*args)
    except AssertionError:
        return 1
    raise AssertionError("out-of-schema negative control passed")
