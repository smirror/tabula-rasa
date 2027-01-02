//! A synced WAL can still lose an entire record during recovery. Keep the
//! acknowledgement outside RocksDB and a bounded window of receipts *inside*
//! the corresponding atomic batches. Only the exclusive owner may change either.
use super::lease::persist_number;
use anyhow::{Context, Result, ensure};
use rocksdb::{DB, Direction, FlushOptions, IteratorMode, WriteBatch, WriteOptions};
use std::{fs, io::ErrorKind, path::Path};

pub(super) const ACK: &str = "TABULA-ACK";
// Not a logical table. All ordinary keys start with a nonempty namespace.
const PREFIX: &[u8] = b"\0receipt-v1/";
const SLOTS: u64 = 64;

pub(super) fn private(key: &[u8]) -> bool {
    key.starts_with(PREFIX)
}

fn flush(db: &DB) -> Result<()> {
    let mut options = FlushOptions::default();
    options.set_wait(true);
    db.flush_opt(&options)?;
    Ok(())
}

/// The slot itself is the witness: a surviving later WriteBatch cannot
/// recreate an omitted one. Before a slot can be recycled its previous batch
/// must already be in an SST. There is only one column family.
pub(super) fn append(db: &DB, last: u64, batch: &mut WriteBatch) -> Result<u64> {
    let id = last.checked_add(1).context("batch counter exhausted")?;
    if last != 0 && last.is_multiple_of(SLOTS - 1) {
        flush(db)?;
    }
    let sequence = db
        .latest_sequence_number()
        .checked_add(batch.len() as u64 + 1)
        .context("database sequence exhausted")?;
    let key = [PREFIX, &[(id % SLOTS) as u8]].concat();
    let mut value = [0; 16];
    value[..8].copy_from_slice(&id.to_be_bytes());
    value[8..].copy_from_slice(&sequence.to_be_bytes());
    batch.put(key, value);
    Ok(id)
}

fn window(db: &DB) -> Result<u64> {
    let mut slots = [0u64; SLOTS as usize];
    let mut last = 0;
    let mut sequence = 0;
    for entry in db.iterator(IteratorMode::From(PREFIX, Direction::Forward)) {
        let (key, value) = entry?;
        if !private(&key) {
            break;
        }
        ensure!(value.len() == 16, "invalid recovery receipt");
        let id = u64::from_be_bytes(value[..8].try_into()?);
        let index = (id % SLOTS) as u8;
        ensure!(
            id != 0 && key[PREFIX.len()..] == [index],
            "invalid receipt slot"
        );
        slots[index as usize] = id;
        if id > last {
            last = id;
            sequence = u64::from_be_bytes(value[8..].try_into()?);
        }
    }
    for id in last.saturating_sub(SLOTS - 1).max(1)..=last {
        ensure!(
            slots[(id % SLOTS) as usize] == id,
            "missing recovery receipt for batch {id}"
        );
    }
    // Also reject unmarked writes (e.g. use of an older binary after enrollment).
    ensure!(
        last == 0 || sequence == db.latest_sequence_number(),
        "unaccounted database writes"
    );
    Ok(last)
}

fn acknowledged(path: &Path) -> Result<Option<u64>> {
    let bytes = match fs::read(path.join(ACK)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(bytes.len() == 16, "invalid recovery watermark");
    let n = u64::from_be_bytes(bytes[..8].try_into()?);
    ensure!(
        !n == u64::from_be_bytes(bytes[8..].try_into()?),
        "invalid recovery watermark"
    );
    Ok(Some(n))
}

/// Also run on the read-only view before letting a writable open retire logs.
pub(super) fn check(path: &Path, db: &DB) -> Result<(Option<u64>, u64)> {
    let ack = acknowledged(path)?;
    let last = window(db)?;
    match ack {
        None => ensure!(last == 0, "missing recovery watermark"),
        Some(n) => {
            ensure!(last >= n, "WAL recovery lost acknowledged batches");
            ensure!(last - n <= 1, "stale recovery watermark");
        }
    }
    Ok((ack, last))
}

pub(super) fn recover(path: &Path, db: &DB) -> Result<u64> {
    let (ack, mut last) = check(path, db)?;
    if last == 0 {
        // Both absent: new DB or a pre-enrollment v3 store. Zero means
        // initialization was interrupted before the first receipt was durable.
        // No witness can retroactively validate a pre-enrollment WAL.
        if ack.is_none() {
            persist_number(path, ACK, 0)?;
        }
        flush(db)?;
        let mut batch = WriteBatch::default();
        last = append(db, 0, &mut batch)?;
        let mut sync = WriteOptions::default();
        sync.set_sync(true);
        db.write_opt(batch, &sync)?;
    }
    if ack != Some(last) {
        // At most one complete, unacknowledged batch can survive. Do not issue
        // another write here: a second crash must still be recoverable.
        flush(db)?;
        persist_number(path, ACK, last)?;
    } else {
        // A prior owner may have died between rename and directory fsync.
        super::lease::sync_ack(&fs::File::open(path)?)?;
    }
    Ok(last)
}
