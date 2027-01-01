use super::*;
use pinned::{Access, pinned_rpc};

fn assert_main(root: &Path, tip: &Value, contents: &[u8]) {
    assert_eq!(run(root, "hub", &["tip", "main"]), *tip);
    let repo = tabula_rasa::Repo::open(root.join("hub")).unwrap();
    assert_eq!(
        repo.read(tip["head"].as_str().unwrap(), "check")
            .unwrap()
            .data,
        contents
    );
}

// Publish the required input first so undoing the owner's edit still passes the rule.
fn publish_edit(
    root: &Path,
    initial: &Value,
    publish: impl Fn(&str, &str, &str) -> Value,
) -> [Value; 2] {
    let base = initial["head"].as_str().unwrap();
    let seed = record_check(root, base);
    let head = seed["head"].as_str().unwrap();
    let before = publish(base, head, "seed");
    assert_main(root, &before, b"yes");
    fs::write(root.join("check"), "changed").unwrap();
    let edit = run(
        root,
        "a",
        &[
            "record-fast",
            "work",
            head,
            "1",
            ".",
            "change",
            "change",
            "check",
        ],
    );
    let tip = publish(head, edit["head"].as_str().unwrap(), "change");
    assert_main(root, &tip, b"changed");
    [before, tip]
}

fn managed(root: &Path) -> (Hub<'_>, Value, Value) {
    let initial = setup_peers(root);
    enable_cancellation(root);
    let policy = json!({
        "rule": {"required": ["check"], "version": "1", "environment": "default"},
        "members": {
            "author": {"leaves": [run(root, "hub", &["fingerprint", "a.pem"])], "grants": ["read", "submit"]},
            "operator": {"leaves": [run(root, "hub", &["fingerprint", "b.pem"])], "grants": ["read", "verify", "adopt"]}
        }
    });
    configure(root, &policy);
    let hub = Hub::listen(
        root,
        Hub::command(root, "serve-hub").stderr(Stdio::inherit()),
    );
    (hub, initial, policy)
}

fn settle(hub: &Hub<'_>, name: &str) -> Value {
    hub.rpc("b", &["hub", "settle", &format!("hub/author/{name}"), name])["adopted"].clone()
}

fn managed_publish(hub: &Hub<'_>, base: &str, head: &str, name: &str) -> Value {
    assert_eq!(
        hub.rpc("a", &["push", base, head, &format!("push-{name}")])["complete"],
        true
    );
    hub.rpc("a", &["hub", "submit", head, name]);
    settle(hub, name)
}

#[test]
fn managed_revert_replays_before_and_after_settle() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (hub, initial, mut policy) = managed(root);
    let [_, tip] = publish_edit(root, &initial, |base, head, name| {
        managed_publish(&hub, base, head, name)
    });
    let revert = ["hub", "revert", "change", "undo"];
    let receipt = ["hub", "receipt", "undo"];
    for grants in [json!(["read"]), json!(["submit"])] {
        policy["members"]["author"]["grants"] = grants;
        configure(root, &policy);
        hub.remote("a", &revert).finish(true);
    }
    policy["members"]["author"]["grants"] = json!(["read", "submit"]);
    configure(root, &policy);
    assert_eq!(hub.rpc("a", &receipt), Value::Null);
    let mut queued = hub.rpc("a", &revert);
    assert_eq!(queued["submission"]["request"], "hub/author/undo");
    assert_eq!(queued.get("adopted"), Some(&Value::Null));
    assert_eq!(hub.rpc("a", &receipt), queued);
    assert_eq!(hub.rpc("a", &revert), queued);
    assert_eq!(hub.rpc("b", &["hub", "tip"]), tip);
    queued["adopted"] = settle(&hub, "undo");
    assert_main(root, &queued["adopted"], b"yes");
    assert_eq!(hub.rpc("a", &revert), queued);
    assert_eq!(hub.rpc("a", &receipt), queued);
}

fn adopt(root: &Path, name: &str) -> Value {
    let batch = run(root, "hub", &["ready-batch", "main"]);
    let candidate = batch["candidate"].as_str().unwrap();
    let proof = run(
        root,
        "hub",
        &["verify", candidate, "check", "--", "/usr/bin/true"],
    );
    run(root, "hub", &["adopt", proof.as_str().unwrap(), name])
}

fn pinned_publish(root: &Path, base: &str, head: &str, name: &str) -> Value {
    let rpc = |args: &[&str]| pinned_rpc(root, "a", Access::Write, args);
    assert_eq!(
        rpc(&["push", base, head, &format!("push-{name}")])["complete"],
        true
    );
    rpc(&["submit", "main", head, name]);
    adopt(root, name)
}

#[test]
fn pinned_revert_replays_before_and_after_adoption() {
    use Access::{Read, ReadDenied, Write, WriteDenied};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let initial = setup_peers(root);
    enable_cancellation(root);
    let rpc = |access, args: &[&str]| pinned_rpc(root, "a", access, args);
    let [_, tip] = publish_edit(root, &initial, |base, head, name| {
        pinned_publish(root, base, head, name)
    });
    let revert = ["revert", "main", "change", "undo"];
    let receipt = ["receipt", "main", "undo"];
    rpc(ReadDenied, &revert);
    pinned_rpc(root, "b", WriteDenied, &revert);
    assert_eq!(rpc(Read, &receipt), Value::Null);
    let mut queued = rpc(Write, &revert);
    let fingerprint = run(root, "hub", &["fingerprint", "a.pem"]);
    assert_eq!(
        queued["submission"]["request"],
        format!("tls/{}/undo", fingerprint.as_str().unwrap())
    );
    assert_eq!(queued.get("adopted"), Some(&Value::Null));
    assert_eq!(rpc(Read, &receipt), queued);
    assert_eq!(rpc(Write, &revert), queued);
    assert_eq!(run(root, "hub", &["tip", "main"]), tip);
    queued["adopted"] = adopt(root, "undo");
    assert_main(root, &queued["adopted"], b"yes");
    assert_eq!(rpc(Write, &revert), queued);
    assert_eq!(rpc(Read, &receipt), queued);
}

fn publish_overlap(
    root: &Path,
    initial: &Value,
    publish: impl Fn(&str, &str, &str) -> Value,
) -> [Value; 3] {
    let [before, after] = publish_edit(root, initial, &publish);
    let work = run(root, "a", &["tip", "work"]);
    let base = work["head"].as_str().unwrap();
    fs::write(root.join("check"), "later").unwrap();
    let edit = run(
        root,
        "a",
        &[
            "record-fast",
            "work",
            base,
            "2",
            ".",
            "later",
            "later",
            "check",
        ],
    );
    let current = publish(base, edit["head"].as_str().unwrap(), "later");
    assert_main(root, &current, b"later");
    [before, after, current]
}

fn assert_revert_error(mut client: Running, tips: &[Value; 3], authorized: bool) {
    let status = client.wait(TIMEOUT);
    let mut error = String::new();
    client
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut error)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{error}");
    let mut output = String::new();
    client
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(output.is_empty(), "{output}");
    let [before, after, current] = tips.each_ref().map(|tip| tip["head"].as_str().unwrap());
    if authorized {
        let evidence =
            format!("revert conflict: check (before {before}, after {after}, current {current})");
        assert!(error.contains(&evidence), "{error}");
    } else {
        for detail in ["revert conflict", "check", before, after, current] {
            assert!(!error.contains(detail), "{error}");
        }
    }
}

#[test]
fn managed_revert_conflict_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (hub, initial, mut policy) = managed(root);
    let tips = publish_overlap(root, &initial, |base, head, name| {
        managed_publish(&hub, base, head, name)
    });
    let revert = ["hub", "revert", "change", "undo"];
    policy["members"]["operator"]["grants"] = json!(["read", "submit"]);
    policy["members"]["author"]["grants"] = json!(["submit"]);
    configure(root, &policy);
    for who in ["a", "b"] {
        assert_revert_error(hub.remote(who, &revert), &tips, false);
    }
    policy["members"]["author"]["grants"] = json!(["read", "submit"]);
    configure(root, &policy);
    assert_revert_error(hub.remote("a", &revert), &tips, true);
    for who in ["a", "b"] {
        assert_eq!(hub.rpc(who, &["hub", "receipt", "undo"]), Value::Null);
    }
    assert_main(root, &tips[2], b"later");
}

#[test]
fn pinned_revert_conflict_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let initial = setup_peers(root);
    enable_cancellation(root);
    let tips = publish_overlap(root, &initial, |base, head, name| {
        pinned_publish(root, base, head, name)
    });
    for (who, write) in [("a", false), ("b", true), ("a", true)] {
        let mut cmd = Hub::command(root, "serve-once");
        cmd.args(["--peer", &format!("{who}.pem")]);
        if write {
            cmd.arg("--allow-write");
        }
        let mut hub = Hub::listen(root, &mut cmd);
        let client = hub.remote(who, &["revert", "main", "change", "undo"]);
        assert_revert_error(client, &tips, who == "a" && write);
        hub.server.wait(TIMEOUT);
    }
    for who in ["a", "b"] {
        assert_eq!(
            pinned_rpc(root, who, Access::Read, &["receipt", "main", "undo"]),
            Value::Null
        );
    }
    assert_main(root, &tips[2], b"later");
}
