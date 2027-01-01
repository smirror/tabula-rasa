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
) -> Value {
    let base = initial["head"].as_str().unwrap();
    let seed = record_check(root, base);
    let head = seed["head"].as_str().unwrap();
    assert_main(root, &publish(base, head, "seed"), b"yes");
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
    tip
}

#[test]
fn managed_revert_replays_before_and_after_settle() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let initial = setup_peers(root);
    enable_cancellation(root);
    let mut policy = json!({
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
    let settle = |name: &str| {
        hub.rpc("b", &["hub", "settle", &format!("hub/author/{name}"), name])["adopted"].clone()
    };
    let tip = publish_edit(root, &initial, |base, head, name| {
        assert_eq!(
            hub.rpc("a", &["push", base, head, &format!("push-{name}")])["complete"],
            true
        );
        hub.rpc("a", &["hub", "submit", head, name]);
        settle(name)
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
    queued["adopted"] = settle("undo");
    assert_main(root, &queued["adopted"], b"yes");
    assert_eq!(hub.rpc("a", &revert), queued);
    assert_eq!(hub.rpc("a", &receipt), queued);
}

#[test]
fn pinned_revert_replays_before_and_after_adoption() {
    use Access::{Read, ReadDenied, Write, WriteDenied};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let initial = setup_peers(root);
    enable_cancellation(root);
    let rpc = |access, args: &[&str]| pinned_rpc(root, "a", access, args);
    let adopt = |name: &str| {
        let batch = run(root, "hub", &["ready-batch", "main"]);
        let candidate = batch["candidate"].as_str().unwrap();
        let proof = run(
            root,
            "hub",
            &["verify", candidate, "check", "--", "/usr/bin/true"],
        );
        run(root, "hub", &["adopt", proof.as_str().unwrap(), name])
    };
    let tip = publish_edit(root, &initial, |base, head, name| {
        assert_eq!(
            rpc(Write, &["push", base, head, &format!("push-{name}")])["complete"],
            true
        );
        rpc(Write, &["submit", "main", head, name]);
        adopt(name)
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
    queued["adopted"] = adopt("undo");
    assert_main(root, &queued["adopted"], b"yes");
    assert_eq!(rpc(Write, &revert), queued);
    assert_eq!(rpc(Read, &receipt), queued);
}
