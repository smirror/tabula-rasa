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
    #[cfg(feature = "hub-trials")]
    events: mpsc::Receiver<String>,
}

impl<'a> Hub<'a> {
    fn start(root: &'a Path) -> Self {
        let mut cmd = cli(
            root,
            "hub",
            &[
                "serve-hub",
                "--bind",
                "127.0.0.1:0",
                "--ca",
                "ca.pem",
                "--cert",
                "hub.pem",
                "--key",
                "hub.key",
            ],
        );
        cmd.stdin(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(feature = "hub-trials")]
        cmd.env("TABULA_HUB_GATE", "before-publish");
        let mut server = Running::spawn(&mut cmd);
        let out = server.0.stdout.take().unwrap();
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let line = events.recv_timeout(TIMEOUT).expect("serve-hub startup");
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
            #[cfg(feature = "hub-trials")]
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

#[test]
fn rotate_policy_without_restarting_serve_hub() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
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

    #[cfg(feature = "hub-trials")]
    {
        use std::io::Write;
        let base = initial["head"].as_str().unwrap();
        fs::write(root.join("check"), "yes").unwrap();
        let edit = run(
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
        );
        let head = edit["head"].as_str().unwrap();
        assert_eq!(
            hub.rpc("a", &["push", base, head, "push"])["complete"],
            true
        );
        let receipt = hub.rpc("a", &["hub", "submit", head, "req"]);
        assert_eq!(receipt.get("adopted"), Some(&Value::Null));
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
}
