use crate::{log::Log, record::Record};
use anyhow::{Result, anyhow, bail, ensure};
use fjall::{OptimisticTxDatabase, PersistMode, Readable};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Request = (Arc<Record>, mpsc::Sender<Result<bool>>);

#[derive(Clone)]
pub struct Group(Arc<Inner>);

struct Inner {
    queue: Option<mpsc::SyncSender<Request>>,
    worker: Option<JoinHandle<()>>,
    stats: Arc<Mutex<Stats>>,
    db: Option<OptimisticTxDatabase>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        drop(self.queue.take());
        let _ = self.worker.take().unwrap().join();
    }
}

#[derive(Default)]
struct Stats {
    sizes: BTreeMap<usize, usize>,
    committed: usize,
    replays: usize,
    errors: usize,
}

impl Group {
    pub fn open(path: &Path, engine: &str, limit: usize, wait: Duration) -> Result<Self> {
        ensure!(limit > 0, "empty group limit");
        match engine {
            "log-group" => {
                let mut log = Log::open(path, "log", None)?;
                Self::start(limit, wait, None, move |records| log.write_batch(records))
            }
            "fjall-group" => {
                let db = OptimisticTxDatabase::builder(path).open()?;
                let space = db.keyspace("kv", Default::default)?;
                // A recovered receipt may predate a failed sync.
                db.persist(PersistMode::SyncAll)?;
                Self::start(limit, wait, Some(db.clone()), move |records| {
                    let mut tx = db.write_tx()?.durability(Some(PersistMode::SyncAll));
                    let mut results = Vec::with_capacity(records.len());
                    for record in records {
                        // Transaction reads include earlier writes in this group.
                        let result =
                            record.is_new(|key| Ok(tx.get(&space, key)?.map(|v| v.to_vec())));
                        match result {
                            Err(e) if e.is::<fjall::Error>() => return Err(e),
                            Ok(true) => {
                                for (key, value) in record.rows() {
                                    tx.insert(&space, key.as_bytes(), value.as_slice());
                                }
                            }
                            _ => {}
                        }
                        results.push(result);
                    }
                    tx.commit()??;
                    Ok(results)
                })
            }
            _ => bail!("unknown group engine: {engine}"),
        }
    }

    fn start(
        limit: usize,
        wait: Duration,
        db: Option<OptimisticTxDatabase>,
        mut commit: impl FnMut(&[Arc<Record>]) -> Result<Vec<Result<bool>>> + Send + 'static,
    ) -> Result<Self> {
        let (queue, rx) = mpsc::sync_channel::<Request>(limit);
        let stats = Arc::new(Mutex::new(Stats::default()));
        let counts = stats.clone();
        let worker = thread::Builder::new().spawn(move || {
            while let Ok((record, reply)) = rx.recv() {
                // FIFO, bounded by both size and time since the first dequeue.
                let start = Instant::now();
                let mut records = vec![record];
                let mut replies = vec![reply];
                while records.len() < limit {
                    let Ok((record, reply)) = rx.recv_timeout(wait.saturating_sub(start.elapsed()))
                    else {
                        break;
                    };
                    records.push(record);
                    replies.push(reply);
                }
                let results = match commit(&records) {
                    Ok(results) => results,
                    Err(e) => {
                        // Never process another request after an uncertain commit.
                        // Dropping rx also fails queued and blocked writers.
                        counts.lock().unwrap().errors += replies.len();
                        for reply in replies {
                            let _ = reply.send(Err(anyhow!("group commit failed: {e:#}")));
                        }
                        break;
                    }
                };
                {
                    let mut stats = counts.lock().unwrap();
                    *stats.sizes.entry(records.len()).or_default() += 1;
                    for result in &results {
                        match result {
                            Ok(true) => stats.committed += 1,
                            Ok(false) => stats.replays += 1,
                            Err(_) => stats.errors += 1,
                        }
                    }
                }
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
        })?;
        Ok(Self(Arc::new(Inner {
            queue: Some(queue),
            worker: Some(worker),
            stats,
            db,
        })))
    }

    pub fn write(&self, record: Arc<Record>) -> Result<bool> {
        let (reply, result) = mpsc::channel();
        self.0
            .queue
            .as_ref()
            .unwrap()
            .send((record, reply))
            .map_err(|_| anyhow!("group writer stopped"))?;
        result.recv().map_err(|_| anyhow!("group writer stopped"))?
    }

    pub fn stats(&self) -> Value {
        let stats = self.0.stats.lock().unwrap();
        json!({
            "compactions_completed":self.0.db.as_ref().map(|db|db.inner().compactions_completed()),
            "compaction_micros":self.0.db.as_ref().map(|db|db.inner().time_compacting().as_micros()),
            "batches": stats.sizes.values().sum::<usize>(),
            "batch_sizes": stats.sizes,
            "committed": stats.committed,
            "replays": stats.replays,
            "errors": stats.errors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::prepare;
    use std::sync::Barrier;

    fn record(step: usize, byte: u8) -> Result<Arc<Record>> {
        Ok(Arc::new(prepare(0, step, 1, None, |_| Ok(vec![byte]))?.0))
    }

    #[test]
    fn concurrent_generation_and_retries() -> Result<()> {
        for engine in ["fjall-group", "log-group"] {
            let tmp = crate::scratch()?;
            let path = tmp.path().join("shared");
            let group = Group::open(&path, engine, 4, Duration::from_millis(10))?;
            let gate = Barrier::new(4);
            let a = record(0, 0)?;
            let b = record(1, 1)?;
            let results = thread::scope(|s| {
                let (gate, group) = (&gate, &group);
                let writers = [&a, &a, &b, &b].map(|r| {
                    s.spawn(move || {
                        gate.wait();
                        group.write(Arc::clone(r))
                    })
                });
                writers.map(|w| w.join().unwrap())
            });
            let winner = results.iter().position(|r| matches!(r, Ok(true))).unwrap() / 2;
            for (step, pair) in results.as_chunks::<2>().0.iter().enumerate() {
                if step == winner {
                    assert!(matches!(
                        pair,
                        [Ok(true), Ok(false)] | [Ok(false), Ok(true)]
                    ));
                } else {
                    assert!(
                        pair.iter()
                            .all(|r| r.as_ref().unwrap_err().to_string() == "stale tip")
                    );
                }
            }
            assert_eq!(group.stats()["committed"], 1);
            drop(group);
            let reopened = Group::open(&path, engine, 1, Duration::ZERO)?;
            assert_eq!(
                reopened.write(record(winner, 2)?).unwrap_err().to_string(),
                "request ID reused"
            );
            assert!(!reopened.write([a, b][winner].clone())?);
        }
        Ok(())
    }

    #[test]
    fn failed_sync_stops_writer() -> Result<()> {
        let group = Group::start(1, Duration::ZERO, None, |_| {
            Err(std::io::Error::other("sync failed").into())
        })?;
        let r = record(0, 0)?;
        assert!(
            group
                .write(r.clone())
                .unwrap_err()
                .to_string()
                .contains("sync failed")
        );
        assert_eq!(
            group.write(r).unwrap_err().to_string(),
            "group writer stopped"
        );
        assert_eq!(group.stats()["committed"], 0);
        Ok(())
    }
}
