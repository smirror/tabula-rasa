//! MAGIC, row count, then (key length, value length, key, value) per row.
//! All integers are big-endian u32. The digest is external to the frame.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

type Row = (Vec<u8>, Vec<u8>);
const MAGIC: &[u8; 8] = b"TABDUMP1";
const DOMAIN: &[u8] = b"tabula.retention.dump\0";
const MAX_ROWS: usize = 1_000_000;
const MAX_KEY: usize = 64 * 1024;
const MAX_VALUE: usize = 64 * 1024 * 1024;
const ROW_BUDGET: usize = 256 * 1024 * 1024 - MAGIC.len() - 4;

fn charge(remaining: &mut usize, key: usize, value: usize) -> Result<()> {
    ensure!((1..=MAX_KEY).contains(&key), "invalid dump key length");
    ensure!(value <= MAX_VALUE, "dump value too large");
    let size = 8 + key + value;
    ensure!(size <= *remaining, "dump too large");
    *remaining -= size;
    Ok(())
}

fn check_order(previous: Option<&Row>, key: &[u8]) -> Result<()> {
    if let Some((prev, _)) = previous {
        ensure!(prev.as_slice() < key, "dump keys not strictly increasing");
    }
    Ok(())
}

pub(super) fn write(mut out: impl Write, rows: &[Row]) -> Result<crate::Id> {
    ensure!(rows.len() <= MAX_ROWS, "too many dump rows");
    let mut remaining = ROW_BUDGET;
    let mut previous = None;
    for row in rows {
        charge(&mut remaining, row.0.len(), row.1.len())?;
        check_order(previous, &row.0)?;
        previous = Some(row);
    }

    let mut hash = Sha256::new().chain_update(DOMAIN);
    let mut emit = |bytes: &[u8]| -> Result<()> {
        out.write_all(bytes)?;
        hash.update(bytes);
        Ok(())
    };
    emit(MAGIC)?;
    emit(&(rows.len() as u32).to_be_bytes())?;
    for (key, value) in rows {
        emit(&(key.len() as u32).to_be_bytes())?;
        emit(&(value.len() as u32).to_be_bytes())?;
        emit(key)?;
        emit(value)?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn field(input: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    // Grow only as bytes arrive, not according to the declared length.
    let mut bytes = Vec::new();
    input.take(len as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() == len, "truncated dump field");
    Ok(bytes)
}

pub(super) fn read(mut input: impl Read, expected: &str) -> Result<Vec<Row>> {
    ensure!(
        expected.len() == 64
            && expected
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid dump digest"
    );
    let mut magic = [0; MAGIC.len()];
    input.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "invalid dump magic");
    let mut count = [0; 4];
    input.read_exact(&mut count)?;
    let mut hash = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(magic)
        .chain_update(count);
    let count = u32::from_be_bytes(count) as usize;
    ensure!(count <= MAX_ROWS, "too many dump rows");
    let mut remaining = ROW_BUDGET;
    let mut rows = Vec::new();
    for _ in 0..count {
        let mut k = [0; 4];
        let mut v = [0; 4];
        input.read_exact(&mut k)?;
        input.read_exact(&mut v)?;
        hash.update(k);
        hash.update(v);
        let (k, v) = (
            u32::from_be_bytes(k) as usize,
            u32::from_be_bytes(v) as usize,
        );
        charge(&mut remaining, k, v)?;
        let key = field(&mut input, k)?;
        check_order(rows.last(), &key)?;
        let value = field(&mut input, v)?;
        hash.update(&key);
        hash.update(&value);
        rows.push((key, value));
    }
    let mut extra = [0];
    ensure!(input.take(1).read(&mut extra)? == 0, "trailing dump bytes");
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "dump digest mismatch"
    );
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reject(bytes: &[u8]) {
        // Even an exact digest must not make a malformed frame acceptable.
        let hash = Sha256::new().chain_update(DOMAIN).chain_update(bytes);
        assert!(read(bytes, &format!("{:x}", hash.finalize())).is_err());
    }

    #[test]
    fn binary_and_empty_round_trip() -> Result<()> {
        let rows = vec![(vec![0], vec![]), (vec![0, 255], vec![255, 0])];
        let mut bytes = Vec::new();
        let id = write(&mut bytes, &rows)?;
        assert_eq!(
            id,
            "910b0a6de9c2454e131084591d10c47f4cc13c9140d67258fec67df710bba79d"
        );
        assert_eq!(read(bytes.as_slice(), &id)?, rows);
        bytes.clear();
        let id = write(&mut bytes, &[])?;
        assert!(read(bytes.as_slice(), &id)?.is_empty());
        Ok(())
    }

    #[test]
    fn exact_frame_and_digest_required() -> Result<()> {
        let mut bytes = Vec::new();
        let id = write(&mut bytes, &[(vec![1], vec![2])])?;
        for end in 0..bytes.len() {
            reject(&bytes[..end]);
        }
        for bad in [
            id.to_uppercase(),
            "0".repeat(64),
            "g".repeat(64),
            id[..63].to_owned(),
        ] {
            assert!(read(bytes.as_slice(), &bad).is_err());
        }
        bytes.push(0);
        assert!(read(bytes.as_slice(), &id).is_err());
        bytes.pop();
        bytes[0] ^= 1;
        reject(&bytes);
        Ok(())
    }

    #[test]
    fn keys_must_be_nonempty_and_strictly_ordered() {
        assert!(write(Vec::new(), &[(vec![], vec![])]).is_err());
        for second in [1, 2] {
            let rows = [(vec![2], vec![]), (vec![second], vec![])];
            assert!(write(Vec::new(), &rows).is_err());
            let mut bytes = b"TABDUMP1\0\0\0\x02".to_vec();
            for key in [2, second] {
                bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, key]);
            }
            reject(&bytes);
        }
    }

    #[test]
    fn length_limits_and_short_streams() -> Result<()> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        reject(&bytes);
        for (key, value) in [(0, 0), (u32::MAX, 0), (1, u32::MAX), (1, MAX_VALUE as u32)] {
            let mut bytes = b"TABDUMP1\0\0\0\x01".to_vec();
            bytes.extend_from_slice(&key.to_be_bytes());
            bytes.extend_from_slice(&value.to_be_bytes());
            bytes.push(1);
            reject(&bytes);
        }
        let mut budget = ROW_BUDGET;
        assert!(charge(&mut budget, MAX_KEY + 1, 0).is_err());
        assert!(charge(&mut budget, 1, MAX_VALUE + 1).is_err());
        for _ in 0..3 {
            charge(&mut budget, MAX_KEY, MAX_VALUE)?;
        }
        let last = budget - 9;
        assert!(charge(&mut budget, 1, last + 1).is_err());
        charge(&mut budget, 1, last)?;
        assert_eq!(budget, 0);
        Ok(())
    }
}
