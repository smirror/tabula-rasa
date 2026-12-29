use crate::{
    codec,
    record::{Record, Rows},
};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
};

pub struct Log {
    file: File,
    mode: String,
    pub encode_time: std::time::Duration,
    pub sync_time: std::time::Duration,
    index: Rows,
    failed: bool,
}

impl Log {
    // Capture objects only for the offline audit. Writers need just tips and receipts.
    pub fn open(path: &Path, mode: &str, mut audit: Option<&mut Rows>) -> Result<Self> {
        let mut file = File::options()
            .read(true)
            .append(true)
            .create(true)
            .open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut index = Rows::new();
        let mut tail = bytes.as_slice();
        while tail.len() >= 8 {
            let len = u32::from_le_bytes(tail[..4].try_into()?);
            ensure!(tail[4..8] == (!len).to_le_bytes(), "invalid log length");
            let end = 40 + len as usize;
            if tail.len() < end {
                break;
            }
            let body = &tail[40..end];
            ensure!(
                Sha256::digest(body)[..] == tail[8..40],
                "invalid log checksum"
            );
            let record = codec::decode(mode, body, audit.is_some())?;
            ensure!(
                record.is_new(|key| Ok(index.get(key).cloned()))?,
                "duplicate log record"
            );
            if let Some(rows) = &mut audit {
                rows.extend(record.objects);
            }
            index.extend([record.tip, record.receipt]);
            tail = &tail[end..];
        }
        if !tail.is_empty() {
            file.set_len((bytes.len() - tail.len()) as u64)?;
        }
        // A prior writer may have stopped between a complete write and sync.
        if !bytes.is_empty() {
            file.sync_all()?;
        }
        if let Some(rows) = audit {
            rows.extend(index.clone());
        }
        Ok(Self {
            file,
            mode: mode.into(),
            encode_time: Default::default(),
            sync_time: Default::default(),
            index,
            failed: false,
        })
    }

    pub fn write(&mut self, record: &Record) -> Result<bool> {
        ensure!(!self.failed, "reopen after log I/O failure");
        if !record.is_new(|key| Ok(self.index.get(key).cloned()))? {
            return Ok(false);
        }
        self.append_frame(record)?;
        self.sync()?;
        self.index
            .extend([record.tip.clone(), record.receipt.clone()]);
        Ok(true)
    }

    #[cfg(feature = "selection")]
    pub fn write_batch(&mut self, records: &[std::sync::Arc<Record>]) -> Result<Vec<Result<bool>>> {
        ensure!(!self.failed, "reopen after log I/O failure");
        // Only this worker can see pending state. A failed write or sync
        // fences the handle; never publish a receipt before the final sync.
        let mut pending = Rows::new();
        let mut results = Vec::with_capacity(records.len());
        for record in records {
            let status =
                record.is_new(|k| Ok(pending.get(k).or_else(|| self.index.get(k)).cloned()));
            if matches!(status, Ok(true)) {
                self.append_frame(record)?;
                pending.extend([record.tip.clone(), record.receipt.clone()]);
            }
            results.push(status);
        }
        if !pending.is_empty() {
            self.sync()?;
            self.index.extend(pending);
        }
        Ok(results)
    }

    fn append_frame(&mut self, record: &Record) -> Result<()> {
        let start = std::time::Instant::now();
        let body = codec::encode(&self.mode, record)?;
        self.encode_time += start.elapsed();
        let len = u32::try_from(body.len())?;
        let mut frame = Vec::with_capacity(body.len() + 40);
        frame.extend(len.to_le_bytes());
        frame.extend((!len).to_le_bytes());
        frame.extend(Sha256::digest(&body));
        frame.extend(body);
        self.failed = true;
        self.file.write_all(&frame)?;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        let start = std::time::Instant::now();
        self.file.sync_all()?;
        self.sync_time += start.elapsed();
        self.failed = false;
        Ok(())
    }
}
