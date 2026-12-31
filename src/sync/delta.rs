//! Pull between two trusted stores. The resume cursor is the set of verified
//! objects, not an offset supplied by the sender. Never transfer refs/proofs.
use crate::{Id, Repo, history::REWRITE, store::digest};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncReport {
    pub sender: Id,
    pub head: Id,
    pub request: String,
    pub complete: bool,
    pub replay: bool,
    pub manifest_bytes: usize,
    pub objects: usize,
    pub reused: usize,
    pub transferred: usize,
    pub payload_bytes: usize,
    pub remaining: usize,
}

impl Repo {
    /// An interrupted delivery may stage immutable bytes, never a visible
    /// rewrite relation. Completed relations take precedence over staged ones.
    fn staged_event(&self, id: &str) -> Result<Option<Vec<u8>>> {
        self.db.get("incoming_edits", &[id])
    }
    fn have_frame(&self, id: &str, kind: &str, size: usize) -> Result<bool> {
        let body = if self.db.contains("objects", &[id])? {
            self.get(kind, id)?
        } else if kind == REWRITE
            && let Some(bytes) = self.staged_event(id)?
        {
            bytes
        } else {
            return Ok(false);
        };
        ensure!(
            body.len() == size && digest(kind, &body) == id,
            "invalid stored frame: {id}"
        );
        Ok(true)
    }
    /// `max_objects` limits *new* payloads in this call. It is not part of
    /// the logical request and may be changed when resuming after restart.
    pub fn sync_from(
        &self,
        source: &Repo,
        head: &str,
        request: &str,
        max_objects: Option<usize>,
    ) -> Result<SyncReport> {
        self.receive_delta(source.manifest(head)?, request, max_objects, |kind, id| {
            source.get(kind, id)
        })
    }

    pub(super) fn receive_delta(
        &self,
        header: super::Header,
        request: &str,
        max_objects: Option<usize>,
        mut read: impl FnMut(&str, &str) -> Result<Vec<u8>>,
    ) -> Result<SyncReport> {
        crate::check_path(request)?;
        // A local sync bypasses Header::read. Apply the receiver's cap too.
        header.validate(self.transfer_limit)?;
        ensure!(self.actor != header.actor, "expected independent stores");
        let head = header.head.as_str();
        let limit = max_objects.unwrap_or(usize::MAX);
        ensure!(limit > 0, "expected positive object limit");
        let (payload, manifest_bytes) = header.fingerprint("delta")?;
        let sender = &header.actor;
        // Bind the logical request even on the first, incomplete invocation.
        let key = [sender.as_str(), request];
        let tx = self.write()?;
        let replay = match self.db.get::<(String, bool)>("deliveries", &key)? {
            Some((prior, complete)) => {
                ensure!(prior == payload, "sync ID reused with another manifest");
                complete
            }
            None => {
                self.db.insert("deliveries", &key, &(&payload, false))?;
                false
            }
        };
        tx.commit()?;
        let mut report = SyncReport {
            sender: sender.clone(),
            head: head.into(),
            request: request.into(),
            complete: false,
            replay,
            manifest_bytes,
            objects: header.objects.len(),
            reused: 0,
            transferred: 0,
            payload_bytes: 0,
            remaining: 0,
        };
        let mut edits = vec![];
        let mut batch = super::FrameBatch::default();
        for (id, (kind, size)) in &header.objects {
            if kind == REWRITE {
                edits.push(id);
            }
            if self.have_frame(id, kind, *size)? {
                report.reused += 1;
                continue;
            }
            if report.transferred == limit {
                report.remaining += 1;
                continue;
            }
            let body = read(kind, id)?;
            ensure!(
                body.len() == *size && digest(kind, &body) == *id,
                "invalid incoming frame"
            );
            if kind == REWRITE {
                let tx = self.write()?;
                if !self.db.contains("incoming_edits", &[id])? {
                    self.db.insert("incoming_edits", &[id], &body)?;
                }
                tx.commit()?;
            } else if report.transferred == 0 {
                // Keep a durable first checkpoint even on short transfers.
                self.put(kind, &body)?;
            } else {
                batch.push(self, kind, body)?;
            }
            report.payload_bytes += *size;
            report.transferred += 1;
            #[cfg(test)]
            if std::env::var_os("TABULA_DELTA_STOP").is_some() {
                std::process::exit(83);
            }
        }
        batch.flush(self)?;
        if report.remaining != 0 {
            return Ok(report);
        }
        // Never use completeness certificates for final admission. Hold no
        // writer lock while reading from the peer. The last check is local.
        let tx = self.write()?;
        let mut relations = self.relations()?;
        let visible: std::collections::BTreeSet<_> =
            relations.iter().map(|(id, _)| id.clone()).collect();
        let mut staged = vec![];
        for id in edits {
            if let Some(bytes) = self.staged_event(id)? {
                ensure!(digest(REWRITE, &bytes) == *id, "corrupt pending edit");
                if !visible.contains(id) {
                    relations.push((id.clone(), serde_json::from_slice(&bytes)?));
                }
                staged.push((id, bytes));
            }
        }
        ensure!(
            self.closure(head, &relations, super::Walk::Inventory)? == header.objects,
            "incomplete or inconsistent delivery"
        );
        for (id, bytes) in staged {
            self.put(REWRITE, &bytes)?;
            self.db.delete("incoming_edits", &[id])?;
        }
        ensure!(
            self.db
                .get::<(String, bool)>("deliveries", &key)?
                .is_some_and(|(prior, _)| prior == payload),
            "missing sync request"
        );
        self.db.put("deliveries", &key, &(payload, true))?;
        tx.commit()?;
        report.complete = true;
        Ok(report)
    }
}

#[test]
fn process_death_after_a_frame_is_resumable() -> Result<()> {
    use crate::{Change, File};
    if let Ok(path) = std::env::var("TABULA_DELTA_STOP") {
        let root = std::path::Path::new(&path);
        let source = Repo::open(root.join("source"))?;
        Repo::open(root.join("destination"))?.sync_from(
            &source,
            &source.tip("work")?.head,
            "sync",
            None,
        )?;
        panic!("did not stop");
    }
    let tmp = tempfile::tempdir()?;
    let t = {
        let source = Repo::init(tmp.path().join("source"))?;
        let file = File::plain(vec![11]);
        let p = source.confirm("work", vec![Change::Put("x".into(), file.clone())])?;
        source.record(&p, &[], "seed", "", |_| Ok(file.clone()))?
    };
    let dest = tmp.path().join("destination");
    drop(Repo::init(&dest)?);
    let rc = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "sync::delta::process_death_after_a_frame_is_resumable",
        ])
        .env("TABULA_DELTA_STOP", tmp.path())
        .status()?;
    assert_eq!(rc.code(), Some(83));
    let b = Repo::open(dest)?;
    let a = Repo::open(tmp.path().join("source"))?;
    assert_eq!(b.tip("main")?.generation, 0);
    let resumed = b.sync_from(&a, &t.head, "sync", None)?;
    assert!(resumed.complete && !resumed.replay);
    assert_eq!(resumed.reused, 3); // two genesis objects + one durable frame
    assert_eq!(b.read(&t.head, "x")?.data, [11]);
    Ok(())
}
