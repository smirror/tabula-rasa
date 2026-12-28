//! Pull between two trusted stores. The resume cursor is the set of verified
//! objects, not an offset supplied by the sender. Never transfer refs/proofs.
use crate::{Id, Repo, history::REWRITE, store::digest};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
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
        Ok(self
            .db
            .query_row("SELECT data FROM incoming_edits WHERE id=?", [id], |r| {
                r.get(0)
            })
            .optional()?)
    }
    fn have_frame(&self, id: &str, kind: &str, size: usize) -> Result<bool> {
        let present: bool = self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM objects WHERE id=?)")?
            .query_row([id], |r| r.get(0))?;
        let body = if present {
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
        ensure!(self.actor != header.actor, "expected independent stores");
        let head = header.head.as_str();
        let limit = max_objects.unwrap_or(usize::MAX);
        ensure!(limit > 0, "expected positive object limit");
        let (payload, manifest_bytes) = header.fingerprint("delta")?;
        let sender = &header.actor;
        self.db.execute_batch("CREATE TABLE IF NOT EXISTS incoming_edits(id TEXT PRIMARY KEY, data BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS deliveries(sender TEXT NOT NULL, request TEXT NOT NULL, manifest TEXT NOT NULL, complete INTEGER NOT NULL, PRIMARY KEY(sender,request));")?;
        // Bind the logical request even on the first, incomplete invocation.
        let tx = self.write()?;
        self.db.execute(
            "INSERT OR IGNORE INTO deliveries VALUES(?,?,?,0)",
            params![sender, request, payload],
        )?;
        let (prior, replay): (String, bool) = self.db.query_row(
            "SELECT manifest,complete FROM deliveries WHERE sender=? AND request=?",
            params![sender, request],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(prior == payload, "sync ID reused with another manifest");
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
                self.db.execute(
                    "INSERT OR IGNORE INTO incoming_edits VALUES(?,?)",
                    params![id, body],
                )?;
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
        // A deferred transaction pins the receiver's read snapshot. A writer
        // racing its promotion causes SQLITE_BUSY_SNAPSHOT; retry the pull.
        let tx = self.db.unchecked_transaction()?;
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
            self.closure(head, &relations, None)? == header.objects,
            "incomplete or inconsistent delivery"
        );
        for (id, bytes) in staged {
            self.put(REWRITE, &bytes)?;
            self.db
                .execute("DELETE FROM incoming_edits WHERE id=?", [id])?;
        }
        ensure!(
            self.db.execute(
                "UPDATE deliveries SET complete=1 WHERE sender=? AND request=? AND manifest=?",
                params![sender, request, payload]
            )? == 1,
            "missing sync request"
        );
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
