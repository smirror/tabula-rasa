//! Private, single-writer lab control. Each record is a little-endian u32
//! length, its complement, SHA-256 of the payload, then the payload.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const HEADER: usize = 8 + 32;

pub(super) struct Log {
    file: File,
    // Record boundaries, including the next append offset.
    offsets: Vec<u64>,
    io: [u64; 5],
    needs_reopen: bool,
}

impl Log {
    pub(super) fn create(path: &Path) -> Result<Self> {
        let file = File::options()
            .read(true)
            .append(true)
            .create_new(true)
            .open(path)?;
        Ok(Self::new(file))
    }

    fn new(file: File) -> Self {
        Self {
            file,
            offsets: vec![0],
            io: [0; 5],
            needs_reopen: false,
        }
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        let file = File::options().read(true).append(true).open(path)?;
        let size = file.metadata()?.len();
        let mut log = Self::new(file);
        let mut offset = 0;
        while offset < size {
            let Some(bytes) = log.read_record(size - offset)? else {
                // Never trim an unrecognized file or an unproven first frame.
                ensure!(offset != 0, "unrecognized or incomplete first lab record");
                // Only a short final frame is recoverable, never a bad digest.
                log.io[2] += 1;
                log.file.set_len(offset)?;
                log.sync()?;
                break;
            };
            offset += (HEADER + bytes.len()) as u64;
            log.offsets.push(offset);
        }
        Ok(log)
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<u64> {
        ensure!(!self.needs_reopen, "reopen log after failed append");
        ensure!(bytes.len() <= MAX_BYTES, "log record exceeds 64 MiB");
        let len = bytes.len() as u32;
        let mut header = [0; HEADER];
        header[..4].copy_from_slice(&len.to_le_bytes());
        header[4..8].copy_from_slice(&(!len).to_le_bytes());
        header[8..].copy_from_slice(&Sha256::digest(bytes));

        // A failed write or sync leaves an uncertain tail. Don't append past it.
        self.needs_reopen = true;
        self.write(&header)?;
        if !bytes.is_empty() {
            self.write(bytes)?;
        }
        self.sync()?;
        self.needs_reopen = false;
        let end = self.offsets[self.offsets.len() - 1] + (HEADER + bytes.len()) as u64;
        self.offsets.push(end);
        Ok(self.len())
    }

    pub(super) fn get(&mut self, seq: u64) -> Result<Vec<u8>> {
        ensure!((1..=self.len()).contains(&seq), "invalid log sequence");
        let i = seq as usize;
        let start = self.offsets[i - 1];
        let size = self.offsets[i] - start;
        self.file.seek(SeekFrom::Start(start))?;
        let bytes = self.read_record(size)?.context("short log record")?;
        ensure!(
            (HEADER + bytes.len()) as u64 == size,
            "log record size changed"
        );
        Ok(bytes)
    }

    fn read_record(&mut self, available: u64) -> Result<Option<Vec<u8>>> {
        if available < HEADER as u64 {
            return Ok(None);
        }
        let mut header = [0; HEADER];
        self.read(&mut header)?;
        let len = u32::from_le_bytes(header[..4].try_into()?);
        // A damaged length must not turn a complete record into a torn tail.
        ensure!(
            header[4..8] == (!len).to_le_bytes() && len as usize <= MAX_BYTES,
            "invalid log record length"
        );
        if available < HEADER as u64 + u64::from(len) {
            return Ok(None);
        }
        let mut bytes = vec![0; len as usize];
        if len != 0 {
            self.read(&mut bytes)?;
        }
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        ensure!(header[8..] == digest, "log digest mismatch");
        Ok(Some(bytes))
    }

    pub(super) fn len(&self) -> u64 {
        (self.offsets.len() - 1) as u64
    }

    /// Logical reads, bytes read, writes (including truncation), bytes written, syncs.
    pub(super) fn take_io(&mut self) -> [u64; 5] {
        std::mem::take(&mut self.io)
    }

    fn read(&mut self, bytes: &mut [u8]) -> Result<()> {
        self.io[0] += 1;
        self.file.read_exact(bytes)?;
        self.io[1] += bytes.len() as u64;
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.io[2] += 1;
        self.file.write_all(bytes)?;
        self.io[3] += bytes.len() as u64;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.io[4] += 1;
        Ok(self.file.sync_all()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn reopen_rebuilds_index_and_counts_io() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("log");
        assert!(Log::open(&path).is_err());
        let mut log = Log::create(&path)?;
        assert_eq!(log.append(b"one")?, 1);
        assert!(Log::create(&path).is_err());
        assert_eq!(log.append(b"")?, 2);
        let size = (2 * HEADER + 3) as u64;
        assert_eq!(log.take_io(), [0, 0, 3, size, 2]);
        drop(log);

        let mut log = Log::open(&path)?;
        assert_eq!(log.len(), 2);
        assert_eq!(log.take_io(), [3, size, 0, 0, 0]);
        assert_eq!(log.take_io(), [0; 5]);
        assert!(log.get(0).is_err());
        assert!(log.get(3).is_err());
        assert!(log.get(2)?.is_empty());
        assert_eq!(log.get(1)?, b"one");
        assert_eq!(log.append(b"three")?, 3);
        assert_eq!(log.get(3)?, b"three");
        Ok(())
    }

    #[test]
    fn repairs_only_the_incomplete_tail() -> Result<()> {
        for partial in [HEADER - 1, HEADER + 1] {
            let dir = tempdir()?;
            let path = dir.path().join("log");
            let mut log = Log::create(&path)?;
            log.append(b"keep")?;
            let end = log.file.metadata()?.len();
            log.append(b"torn")?;
            log.file.set_len(end + partial as u64)?;
            drop(log);

            let mut log = Log::open(&path)?;
            assert_eq!(log.file.metadata()?.len(), end);
            assert_eq!(log.take_io()[4], 1);
            assert_eq!(log.get(1)?, b"keep");
            assert_eq!(log.append(b"replacement")?, 2);
            drop(log);
            assert_eq!(Log::open(&path)?.get(2)?, b"replacement");
        }
        Ok(())
    }

    #[test]
    fn corruption_fails_on_read_and_restart_without_truncating() -> Result<()> {
        for pos in [0, 8, HEADER] {
            let dir = tempdir()?;
            let path = dir.path().join("log");
            let mut log = Log::create(&path)?;
            log.append(b"payload")?;
            let mut data = std::fs::read(&path)?;
            data[pos] ^= 0x80;
            std::fs::write(&path, &data)?;
            assert!(log.get(1).is_err());
            drop(log);
            assert!(Log::open(&path).is_err());
            assert_eq!(std::fs::read(&path)?, data);
        }
        Ok(())
    }
}
