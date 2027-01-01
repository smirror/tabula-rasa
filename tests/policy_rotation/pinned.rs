use super::*;
use std::io::Read as _;

#[derive(Clone, Copy)]
pub(super) enum Access {
    Read,
    Write,
    ReadDenied,
    WriteDenied,
}
use Access::{Read, ReadDenied, Write, WriteDenied};

// Each request restarts the listener and reopens the same store.
pub(super) fn pinned_rpc(root: &Path, who: &str, access: Access, args: &[&str]) -> Value {
    let mut cmd = Hub::command(root, "serve-once");
    cmd.args(["--peer", &format!("{who}.pem")]);
    if matches!(access, Write | WriteDenied) {
        cmd.arg("--allow-write");
    }
    let hub = Hub::listen(root, &mut cmd);
    let mut client = hub.remote(who, args);
    let mut server = hub.server;
    if matches!(access, ReadDenied | WriteDenied) {
        // Pinned refusals close the stream rather than sending a hub reply.
        assert_eq!(client.wait(TIMEOUT).code(), Some(1));
        assert_eq!(server.wait(TIMEOUT).code(), Some(1));
        let mut error = String::new();
        server
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut error)
            .unwrap();
        if matches!(access, ReadDenied) {
            assert!(error.contains("read-only peer"), "{error}");
        } else {
            assert!(
                !error.is_empty() && !error.contains("read-only peer"),
                "{error}"
            );
        }
        return Value::Null;
    }
    let reply = client.finish(false);
    assert!(server.wait(TIMEOUT).success());
    let sent: Value = serde_json::from_str(&hub.events.recv_timeout(TIMEOUT).unwrap()).unwrap();
    assert_eq!(sent["result"], reply["result"]);
    reply["result"].clone()
}

#[test]
fn pinned_submit_requires_write_and_replays_exact_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let initial = setup_peers(root);
    enable_cancellation(root);
    let rpc = |access, args: &[&str]| pinned_rpc(root, "a", access, args);
    let base = initial["head"].as_str().unwrap();
    let edit = record_check(root, base);
    let head = edit["head"].as_str().unwrap();
    assert_ne!(head, base);
    assert_eq!(rpc(Write, &["push", base, head, "push"])["complete"], true);
    let fingerprint = run(root, "hub", &["fingerprint", "a.pem"]);
    let request = format!("tls/{}/first", fingerprint.as_str().unwrap());
    let submit = ["submit", "main", head, "first"];
    let status = ["status", "main", &request];

    rpc(ReadDenied, &submit);
    assert_eq!(run(root, "hub", &status), Value::Null);
    assert_eq!(run(root, "hub", &["tip", "main"]), initial);

    let receipt = rpc(Write, &submit);
    assert_eq!(
        receipt,
        json!({
            "target": "main", "submission": {"request": request, "source": head, "after": []},
            "adopted": null
        })
    );
    assert_eq!(run(root, "hub", &status), receipt);
    assert_eq!(rpc(Write, &submit), receipt);

    let replace = ["replace", "main", "first", "next", base];
    let withdraw = ["withdraw", "main", "next"];
    let old = ["receipt", "main", "first"];
    let next = ["receipt", "main", "next"];
    rpc(ReadDenied, &replace);
    assert_eq!(rpc(Read, &old), receipt);
    assert_eq!(rpc(Read, &next), Value::Null);
    assert_eq!(pinned_rpc(root, "b", Read, &old), Value::Null);
    pinned_rpc(root, "b", WriteDenied, &replace);

    let next_key = format!("tls/{}/next", fingerprint.as_str().unwrap());
    let mut replaced = receipt;
    replaced["retired"] = json!({"replaced": {"request": next_key}});
    assert_eq!(rpc(Write, &replace), replaced);
    rpc(ReadDenied, &replace);
    rpc(WriteDenied, &["replace", "main", "first", "next", head]);
    rpc(WriteDenied, &submit);
    assert_eq!(rpc(Read, &old), replaced);
    assert_eq!(run(root, "hub", &status), replaced);

    let mut withdrawn = json!({
        "target": "main", "submission": {"request": next_key, "source": base, "after": []},
        "adopted": null
    });
    rpc(ReadDenied, &withdraw);
    pinned_rpc(root, "b", WriteDenied, &withdraw);
    let revert = ["revert", "main", "next", "undo"];
    rpc(ReadDenied, &revert);
    rpc(WriteDenied, &revert);
    assert_eq!(rpc(Read, &["receipt", "main", "undo"]), Value::Null);
    assert_eq!(rpc(Read, &next), withdrawn);
    withdrawn["retired"] = json!("withdrawn");
    assert_eq!(rpc(Write, &withdraw), withdrawn);
    rpc(ReadDenied, &withdraw);
    rpc(WriteDenied, &["submit", "main", base, "next"]);
    assert_eq!(rpc(Write, &withdraw), withdrawn);
    assert_eq!(rpc(Write, &replace), replaced);
    assert_eq!(rpc(Read, &old), replaced);
    assert_eq!(rpc(Read, &next), withdrawn);
    assert_eq!(pinned_rpc(root, "b", Read, &next), Value::Null);
    assert_eq!(run(root, "hub", &["tip", "main"]), initial);
}
