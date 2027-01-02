//! Local profiles contain paths, never key material. The immutable pin receipt
//! lives with the task, not in the replaceable connection settings.
use super::{Action, Endpoint};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf, absolute},
};
use tabula_rasa::{
    Repo, Tip, check_path,
    hub::{Call, short},
    net::{Credentials, Exchange, Remote},
};
use tempfile::NamedTempFile;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    endpoint: Endpoint,
    peer: String,
}

fn sibling(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".connections");
    PathBuf::from(name)
}

fn connection_dir(db: &Path) -> Result<PathBuf> {
    let store = db.canonicalize()?;
    let canonical = sibling(&store);
    // Appending to the original spelling used to put settings inside the
    // store for `db/` and `db/.`. Keep a single existing directory in place.
    let mut found: Option<(PathBuf, u64, u64)> = None;
    for path in [
        canonical.clone(),
        store.join(".connections"),
        store.join("..connections"),
        sibling(db),
    ] {
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if let Some((other, dev, ino)) = &found {
            ensure!(
                (*dev, *ino) == (meta.dev(), meta.ino()),
                "conflicting connection directories: {} and {}; reconcile profiles into {} and move the other directory aside",
                other.display(),
                path.display(),
                canonical.display()
            );
        } else {
            found = Some((path, meta.dev(), meta.ino()));
        }
    }
    Ok(found.map_or(canonical, |(path, _, _)| path))
}

fn profile_path(db: &Path, label: &str, create: bool) -> Result<PathBuf> {
    short(label)?;
    let dir = connection_dir(db)?;
    if create && let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir) {
        ensure!(e.kind() == ErrorKind::AlreadyExists, "{e}");
    }
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == db.metadata()?.uid(),
        "unsafe connection directory"
    );
    Ok(dir.join(format!("{label}.json")))
}

impl Profile {
    fn load(path: &Path) -> Result<Self> {
        let meta = path
            .symlink_metadata()
            .context("missing connection profile")?;
        ensure!(
            meta.is_file()
                && meta.mode() & 0o077 == 0
                && meta.uid() == path.parent().unwrap().metadata()?.uid(),
            "unsafe connection profile"
        );
        let profile: Self = serde_json::from_slice(&fs::read(path)?)?;
        let k = &profile.endpoint.keys;
        ensure!(
            [&k.ca, &k.cert, &k.key, &k.peer]
                .iter()
                .all(|p| p.is_absolute()),
            "relative credential path"
        );
        Ok(profile)
    }

    fn call(&self, repo: &Repo, path: &Path, action: Action) -> Result<Exchange> {
        // The transport takes a filename. Check and use the same private snapshot
        // so swapping the original PEM between those reads cannot change the pin.
        // Include only the public certificate, even for a combined PEM file.
        let mut endpoint = self.endpoint.clone();
        let pem = fs::read_to_string(&endpoint.keys.peer)?;
        let begin = "-----BEGIN CERTIFICATE-----";
        let end = "-----END CERTIFICATE-----";
        let (_, rest) = pem.split_once(begin).context("missing peer certificate")?;
        let (body, _) = rest.split_once(end).context("missing certificate end")?;
        ensure!(!body.contains('-'), "invalid peer certificate");
        let mut leaf = NamedTempFile::new_in(path.parent().unwrap())?;
        writeln!(leaf, "{begin}{body}{end}")?;
        ensure!(
            Credentials::fingerprint(leaf.path())? == self.peer,
            "server leaf changed"
        );
        endpoint.keys.peer = leaf.path().to_owned();
        endpoint.call(repo, action)
    }

    fn tip(&self, repo: &Repo, path: &Path) -> Result<(Tip, u64, u64)> {
        let reply = self.call(repo, path, Action::Hub { call: Call::Tip })?;
        let tip: Tip = serde_json::from_value(reply.result)?;
        ensure!(
            tip.generation >= 0
                && tip.head.len() == 64
                && tip.head.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid main tip"
        );
        Ok((tip, reply.sent, reply.received))
    }
}

pub(super) fn connect(
    repo: &Repo,
    db: &Path,
    label: &str,
    mut endpoint: Endpoint,
    update: bool,
) -> Result<Value> {
    let path = profile_path(db, label, !update)?;
    if !update {
        ensure!(
            !path.try_exists()?,
            "connection exists; use --update with the same server leaf"
        );
    }
    // Don't canonicalize through a final key symlink: TLS must still reject it.
    let k = &mut endpoint.keys;
    for p in [&mut k.ca, &mut k.cert, &mut k.key, &mut k.peer] {
        *p = absolute(&*p)?;
    }
    let peer = Credentials::fingerprint(&k.peer)?;
    if update {
        ensure!(
            Profile::load(&path)?.peer == peer,
            "cannot replace server leaf"
        );
    }
    repo.check_remote_peer(label, &peer)?;
    let profile = Profile { endpoint, peer };
    let (_, sent, received) = profile.tip(repo, &path)?;
    let dir = path.parent().unwrap();
    let mut tmp = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, &profile)?;
    tmp.as_file().sync_all()?;
    if update {
        tmp.persist(&path)?;
    } else {
        tmp.persist_noclobber(&path)?;
    }
    fs::File::open(dir)?.sync_all()?;
    Ok(json!({"sent":sent,"received":received,"result":{
        "label": label, "addr": profile.endpoint.addr,
        "name": profile.endpoint.name, "peer": profile.peer,
    }}))
}

pub(super) fn via(repo: &Repo, db: &Path, label: &str, action: Action) -> Result<Exchange> {
    let path = profile_path(db, label, false)?;
    Profile::load(&path)?.call(repo, &path, action)
}

fn receipt(label: &str, task: &str, peer: &str, tip: &Tip) -> Value {
    json!({
        "label": label, "task": task, "target": "main", "peer": peer,
        "head": tip.head, "generation": tip.generation,
    })
}

pub(super) fn pin(
    repo: &Repo,
    db: &Path,
    label: &str,
    task: &str,
    paths: Vec<String>,
) -> Result<Exchange> {
    check_path(task)?;
    ensure!((1..=256).contains(&paths.len()), "expected 1..256 paths");
    for p in &paths {
        check_path(p)?;
    }
    let path = profile_path(db, label, false)?;
    let profile = Profile::load(&path)?;
    repo.ensure_new_task(task)?;
    let (tip, sent, received) = profile.tip(repo, &path)?;
    let fetch = profile.call(
        repo,
        &path,
        Action::Other(Remote::Fetch {
            head: tip.head.clone(),
            paths,
        }),
    )?;
    // Never hold a write lock over TLS. A racing branch can leave cached objects, not a pin.
    repo.pin_remote(label, task, &profile.peer, &tip)?;
    Ok(Exchange {
        sent: sent + fetch.sent,
        received: received + fetch.received,
        result: receipt(label, task, &profile.peer, &tip),
    })
}

pub(super) fn pinned(db: &Path, label: &str, task: &str) -> Result<Value> {
    let (peer, tip) = Repo::open(db)?.remote_pin(label, task)?;
    Ok(receipt(label, task, &peer, &tip))
}
