//! Exercise local administration against the same store as a live mTLS listener.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    net::SocketAddr,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    fn spawn(cmd: &mut Command) -> Self {
        Self(cmd.stdout(Stdio::piped()).spawn().unwrap())
    }

    fn wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < timeout, "child timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    // Only short, single-reply CLI calls here; the listener is drained separately.
    fn finish(mut self, refused: bool) -> Value {
        let status = self.wait(TIMEOUT);
        let mut error = String::new();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut error)
            .unwrap();
        assert_eq!(status.code(), Some(i32::from(refused)), "{error}");
        if refused {
            assert!(error.contains("hub request refused"), "{error}");
            Value::Null
        } else {
            serde_json::from_reader(self.0.stdout.take().unwrap()).unwrap()
        }
    }
}

fn cli(root: &Path, db: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tabula-rasa"));
    cmd.current_dir(root)
        .env_remove("TABULA_HUB_GATE")
        .env_remove("TABULA_TRIAL_STATS")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .args(["--db", db])
        .args(args);
    cmd
}

fn run(root: &Path, db: &str, args: &[&str]) -> Value {
    Running::spawn(&mut cli(root, db, args)).finish(false)
}

fn enable_cancellation(root: &Path) {
    // This offline command has no JSON reply.
    let mut cmd = cli(root, "hub", &["enable-cancellation", "--fleet-upgraded"]);
    assert!(
        Running::spawn(cmd.stderr(Stdio::inherit()))
            .wait(TIMEOUT)
            .success()
    );
}

fn configure(root: &Path, policy: &Value) -> u64 {
    fs::write(root.join("policy.json"), policy.to_string()).unwrap();
    run(root, "hub", &["hub-policy", "policy.json"])
        .as_u64()
        .unwrap()
}

struct Hub<'a> {
    root: &'a Path,
    server: Running,
    address: String,
    events: mpsc::Receiver<String>,
}

impl<'a> Hub<'a> {
    fn command(root: &Path, service: &str) -> Command {
        cli(
            root,
            "hub",
            &[
                service,
                "--bind",
                "127.0.0.1:0",
                "--ca",
                "ca.pem",
                "--cert",
                "hub.pem",
                "--key",
                "hub.key",
            ],
        )
    }

    fn start(root: &'a Path) -> Self {
        let mut cmd = Self::command(root, "serve-hub");
        cmd.stdin(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(feature = "hub-trials")]
        cmd.env("TABULA_HUB_GATE", "before-publish");
        Self::listen(root, &mut cmd)
    }

    fn listen(root: &'a Path, cmd: &mut Command) -> Self {
        let mut server = Running::spawn(cmd);
        let out = server.0.stdout.take().unwrap();
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let line = events.recv_timeout(TIMEOUT).expect("listener startup");
        let addr: SocketAddr = serde_json::from_str::<Value>(&line).unwrap()["address"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(addr.ip().is_loopback() && addr.port() != 0);
        Self {
            root,
            server,
            address: addr.to_string(),
            events,
        }
    }

    fn remote(&self, who: &str, args: &[&str]) -> Running {
        let mut cmd = cli(
            self.root,
            who,
            &[
                "remote",
                "--addr",
                &self.address,
                "--ca",
                "ca.pem",
                "--cert",
                &format!("{who}.pem"),
                "--key",
                &format!("{who}.key"),
                "--peer",
                "hub.pem",
            ],
        );
        Running::spawn(cmd.args(args))
    }

    fn rpc(&self, who: &str, args: &[&str]) -> Value {
        self.remote(who, args)
            .finish(false)
            .get("result")
            .unwrap()
            .clone()
    }
}

#[path = "policy_rotation/inverse.rs"]
mod inverse;
#[path = "policy_rotation/pinned.rs"]
mod pinned;

fn setup_peers(root: &Path) -> Value {
    // Only ephemeral local credentials; don't import historical benchmark tools.
    let openssl = |args: &[&str]| {
        let status = Running::spawn(
            Command::new("openssl")
                .current_dir(root)
                .env("HOME", root)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .args(args),
        )
        .wait(TIMEOUT);
        assert!(status.success(), "openssl {args:?}");
    };
    openssl(&[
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
    ]);
    for (i, name) in ["hub", "a", "b"].iter().enumerate() {
        openssl(&[
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            &format!("{name}.key"),
            "-out",
            "leaf.csr",
            "-subj",
            &format!("/CN={name}"),
        ]);
        let usage = if i == 0 { "serverAuth" } else { "clientAuth" };
        fs::write(root.join("ext"),format!("basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={usage}\nsubjectAltName=DNS:localhost\n")).unwrap();
        openssl(&[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-set_serial",
            &(i + 1).to_string(),
            "-out",
            &format!("{name}.pem"),
            "-days",
            "1",
            "-extfile",
            "ext",
        ]);
    }
    let initial = run(root, "hub", &["init"]);
    for db in ["a", "b"] {
        assert_eq!(run(root, db, &["init"]), initial);
    }
    initial
}

fn record_check(root: &Path, base: &str) -> Value {
    fs::write(root.join("check"), "yes").unwrap();
    run(
        root,
        "a",
        &[
            "record-fast",
            "work",
            base,
            "0",
            ".",
            "edit",
            "edit",
            "check",
        ],
    )
}

#[test]
fn rotate_policy_without_restarting_serve_hub() {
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
    let revision = configure(root, &policy);
    let mut hub = Hub::start(root);
    let tip = ["hub", "tip"];
    assert_eq!(hub.rpc("a", &tip), initial);
    policy["members"]["author"]["grants"] = json!(["submit"]);
    assert_eq!(configure(root, &policy), revision + 1);
    hub.remote("a", &tip).finish(true);
    assert_eq!(hub.rpc("b", &tip), initial);
    policy["members"]["author"]["grants"] = json!(["read", "submit"]);
    assert_eq!(configure(root, &policy), revision + 2);
    assert_eq!(hub.rpc("a", &tip), initial);

    let base = initial["head"].as_str().unwrap();
    let edit = record_check(root, base);
    let head = edit["head"].as_str().unwrap();
    assert_eq!(
        hub.rpc("a", &["push", base, head, "push"])["complete"],
        true
    );
    let submit = ["hub", "submit", head, "req"];
    let status = ["hub", "status", "req"];
    let receipt = hub.rpc("a", &submit);
    assert_eq!(receipt.get("adopted"), Some(&Value::Null));
    assert_eq!(receipt["submission"]["request"], "hub/author/req");
    assert_eq!(hub.rpc("a", &submit), receipt);
    hub.remote("a", &["hub", "submit", base, "req"])
        .finish(true);
    hub.remote("b", &submit).finish(true);
    assert_eq!(hub.rpc("b", &status), Value::Null);
    assert_eq!(hub.rpc("a", &status), receipt);
    assert_eq!(hub.rpc("b", &tip), initial);

    #[cfg(feature = "hub-trials")]
    {
        use std::io::Write;
        let mut publish = hub.remote("b", &["hub", "settle", "hub/author/req", "first"]);
        let line = hub
            .events
            .recv_timeout(TIMEOUT)
            .expect("before-publish gate");
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"gate":"before-publish"})
        );
        policy["members"]["operator"]["grants"] = json!(["read", "verify"]);
        assert_eq!(configure(root, &policy), revision + 3);
        assert!(publish.0.try_wait().unwrap().is_none());
        hub.server
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"continue\n")
            .unwrap();
        publish.finish(true);
        assert_eq!(hub.rpc("b", &tip), initial);
        assert_eq!(hub.rpc("a", &["hub", "status", "req"]), receipt);
    }
    assert!(hub.server.0.try_wait().unwrap().is_none());

    // Exercise cancellation only after the original live policy and publish trials.
    let replace = [
        "hub",
        "replace",
        "req",
        "next",
        base,
        "--after",
        "hub/operator/dep",
    ];
    let withdraw = ["hub", "withdraw", "next"];
    let old = ["hub", "receipt", "req"];
    let next = ["hub", "receipt", "next"];
    policy["members"]["author"]["grants"] = json!(["read"]);
    policy["members"]["operator"]["grants"] = json!(["read", "submit"]);
    configure(root, &policy);
    hub.remote("a", &replace).finish(true);
    hub.remote("a", &["hub", "withdraw", "req"]).finish(true);
    assert_eq!(hub.rpc("a", &old), receipt);
    assert_eq!(hub.rpc("a", &next), Value::Null);
    // A different submitter cannot address the author's receipt by its short name.
    assert_eq!(hub.rpc("b", &old), Value::Null);
    hub.remote("b", &replace).finish(true);

    policy["members"]["author"]["grants"] = json!(["read", "submit"]);
    configure(root, &policy);
    let mut replaced = receipt;
    replaced["retired"] = json!({"replaced": {"request": "hub/author/next"}});
    assert_eq!(hub.rpc("a", &replace), replaced);
    hub.remote("a", &["hub", "replace", "req", "next", base])
        .finish(true);
    hub.remote("a", &submit).finish(true);
    hub.remote("a", &status).finish(true);
    let mut withdrawn = json!({
        "target": "main", "submission": {"request": "hub/author/next", "source": base,
        "after": ["hub/operator/dep"]}, "adopted": null
    });
    assert_eq!(hub.rpc("a", &next), withdrawn);
    assert_eq!(hub.rpc("a", &["hub", "status", "next"]), withdrawn);
    hub.remote("a", &["hub", "revert", "next", "undo"])
        .finish(true);
    assert_eq!(hub.rpc("a", &["hub", "receipt", "undo"]), Value::Null);
    hub.remote("b", &withdraw).finish(true);
    withdrawn["retired"] = json!("withdrawn");
    assert_eq!(hub.rpc("a", &withdraw), withdrawn);
    hub.remote("a", &["hub", "status", "next"]).finish(true);
    hub.remote(
        "a",
        &["hub", "submit", base, "next", "--after", "hub/operator/dep"],
    )
    .finish(true);
    assert_eq!(hub.rpc("a", &tip), initial);
    drop(hub);

    let hub = Hub::start(root);
    for grants in [json!(["read"]), json!(["submit"])] {
        policy["members"]["author"]["grants"] = grants;
        configure(root, &policy);
        hub.remote("a", &replace).finish(true);
        hub.remote("a", &withdraw).finish(true);
    }
    hub.remote("a", &old).finish(true);
    policy["members"]["author"]["grants"] = json!(["read", "submit"]);
    configure(root, &policy);
    assert_eq!(hub.rpc("a", &replace), replaced);
    assert_eq!(hub.rpc("a", &withdraw), withdrawn);
    assert_eq!(hub.rpc("a", &old), replaced);
    assert_eq!(hub.rpc("a", &next), withdrawn);
    assert_eq!(hub.rpc("b", &next), Value::Null);
    assert_eq!(hub.rpc("a", &tip), initial);
}
