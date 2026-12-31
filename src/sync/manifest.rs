//! Keep the original wire bytes and request fingerprints for small transfers.
//! A large inventory has a fixed-size prologue and one bounded record per ID:
//! no unbounded JSON allocation or length supplied by the peer.
use super::{BLOB, COMMIT, Header, MAGIC, MAX_BYTES, MAX_TRANSFER, NODE, REWRITE, digest};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

const LARGE: &[u8; 8] = b"TABULA03";
const KINDS: [&str; 4] = [BLOB, NODE, COMMIT, REWRITE];
const ENTRY: usize = 64 + 1 + 4;

// BTreeMap's default deserializer silently keeps the last occurrence. A
// repeated object ID is ambiguous even when both frame descriptions match.
pub(super) fn inventory<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<std::collections::BTreeMap<String, (String, usize)>, D::Error> {
    use serde::de::{Error, MapAccess, Visitor};
    use std::collections::BTreeMap;
    struct Inventory;
    impl<'de> Visitor<'de> for Inventory {
        type Value = BTreeMap<String, (String, usize)>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique object IDs")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
            let mut objects = BTreeMap::new();
            while let Some((id, frame)) = entries.next_entry()? {
                if objects.insert(id, frame).is_some() {
                    return Err(A::Error::custom("duplicate inventory ID"));
                }
            }
            Ok(objects)
        }
    }
    input.deserialize_map(Inventory)
}

fn hex(bytes: &[u8]) -> Result<&str> {
    ensure!(
        bytes.iter().all(u8::is_ascii_hexdigit),
        "invalid inventory ID"
    );
    Ok(std::str::from_utf8(bytes)?)
}

fn account(total: &mut u64, len: usize) -> Result<()> {
    ensure!(len <= MAX_BYTES, "oversize frame");
    *total += len as u64;
    ensure!(*total <= MAX_TRANSFER, "oversize bundle");
    Ok(())
}

impl Header {
    pub(super) fn validate(&self, limit: usize) -> Result<()> {
        ensure!(
            self.actor.len() == 32 && self.head.len() == 64,
            "invalid inventory"
        );
        hex(self.actor.as_bytes())?;
        hex(self.head.as_bytes())?;
        ensure!(self.objects.len() <= limit, "too many objects");
        ensure!(
            self.objects
                .get(&self.head)
                .is_some_and(|(k, _)| k == COMMIT),
            "missing head commit"
        );
        let mut total = 0;
        for (id, (kind, len)) in &self.objects {
            ensure!(
                id.len() == 64 && KINDS.contains(&kind.as_str()),
                "invalid inventory entry"
            );
            hex(id.as_bytes())?;
            account(&mut total, *len)?;
        }
        Ok(())
    }

    // Every entry needs at least its 64-byte ID. Only serialize JSON when
    // it could actually fit; larger inventories never need a second full copy.
    fn legacy(&self) -> Result<Option<Vec<u8>>> {
        if self.objects.len() > MAX_BYTES / 64 {
            return Ok(None);
        }
        let raw = serde_json::to_vec(self)?;
        Ok((raw.len() <= MAX_BYTES).then_some(raw))
    }

    fn write_large(&self, out: &mut impl Write) -> Result<usize> {
        out.write_all(LARGE)?;
        out.write_all(self.actor.as_bytes())?;
        out.write_all(self.head.as_bytes())?;
        out.write_all(&u32::try_from(self.objects.len())?.to_be_bytes())?;
        for (id, (kind, len)) in &self.objects {
            let tag = KINDS
                .iter()
                .position(|k| k == kind)
                .context("not replicable")?;
            out.write_all(id.as_bytes())?;
            out.write_all(&[tag as u8])?;
            out.write_all(&u32::try_from(*len)?.to_be_bytes())?;
        }
        Ok(LARGE.len() + 32 + 64 + 4 + self.objects.len() * ENTRY)
    }

    pub(super) fn write(&self, out: &mut impl Write) -> Result<()> {
        if let Some(raw) = self.legacy()? {
            out.write_all(MAGIC)?;
            out.write_all(&(raw.len() as u32).to_be_bytes())?;
            out.write_all(&raw)?;
        } else {
            self.write_large(out)?;
        }
        Ok(())
    }

    pub(super) fn fingerprint(&self, domain: &str) -> Result<(String, usize)> {
        if let Some(raw) = self.legacy()? {
            return Ok((digest(domain, &raw), raw.len()));
        }
        let mut hash = Sha256::new().chain_update(domain).chain_update([0]);
        let bytes = self.write_large(&mut hash)?;
        Ok((format!("{:x}", hash.finalize()), bytes))
    }

    pub(super) fn read(input: &mut impl Read, limit: usize) -> Result<Self> {
        let mut magic = [0; 8];
        input.read_exact(&mut magic)?;
        let mut word = [0; 4];
        let header = match &magic {
            MAGIC => {
                input.read_exact(&mut word)?;
                let len = u32::from_be_bytes(word) as usize;
                ensure!(len <= MAX_BYTES, "header too large");
                let mut raw = vec![0; len];
                input.read_exact(&mut raw)?;
                crate::store::decode_record(&raw)?
            }
            LARGE => {
                let mut actor = [0; 32];
                let mut head = [0; 64];
                input.read_exact(&mut actor)?;
                input.read_exact(&mut head)?;
                input.read_exact(&mut word)?;
                let count = u32::from_be_bytes(word) as usize;
                ensure!(count <= limit, "too many objects");
                let mut header = Header {
                    actor: hex(&actor)?.into(),
                    head: hex(&head)?.into(),
                    objects: Default::default(),
                };
                let mut total = 0;
                for _ in 0..count {
                    let mut entry = [0; ENTRY];
                    input.read_exact(&mut entry)?;
                    let id = hex(&entry[..64])?;
                    ensure!(
                        header
                            .objects
                            .last_key_value()
                            .is_none_or(|(prev, _)| prev.as_str() < id),
                        "duplicate or unordered inventory"
                    );
                    let kind = KINDS.get(entry[64] as usize).context("not replicable")?;
                    let len = u32::from_be_bytes(entry[65..].try_into()?) as usize;
                    account(&mut total, len)?;
                    header.objects.insert(id.into(), ((*kind).into(), len));
                }
                header
            }
            _ => {
                return Err(crate::error::failure(
                    crate::ErrorCode::UnsupportedFormat,
                    "unsupported bundle",
                ));
            }
        };
        header.validate(limit)?;
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Change, Edit, File, Repo};

    #[test]
    fn compatibility_rejects_ambiguous_json_inventory() {
        let actor = "a".repeat(32);
        let head = "b".repeat(64);
        let entry = format!(r#""{head}":["commit",1]"#);
        let read = |fields: &str| {
            let raw = format!(r#"{{"actor":"{actor}","head":"{head}",{fields}}}"#);
            let mut bytes = MAGIC.to_vec();
            bytes.extend((raw.len() as u32).to_be_bytes());
            bytes.extend(raw.as_bytes());
            Header::read(&mut &bytes[..], 1)
        };
        let inventory = format!(r#""objects":{{{entry}}}"#);
        assert!(read(&inventory).is_ok());
        assert!(read(&format!(r#"{inventory},"future":true"#)).is_err());
        assert!(read(&format!(r#""objects":{{{entry},{entry}}}"#)).is_err());
    }

    #[test]
    fn compatibility_bad_commit_does_not_consume_receive_request() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = Repo::init(dir.path().join("source"))?;
        let dest = Repo::init(dir.path().join("dest"))?;
        let before = dest.tip("main")?;
        let head = source.tip("work")?.head;
        let mut header = source.manifest(&head)?;
        let mut frames = Vec::new();
        for (id, (kind, _)) in &header.objects {
            if id != &head {
                frames.extend_from_slice(id.as_bytes());
                frames.extend(source.get(kind, id)?);
            }
        }
        let raw = source.get(COMMIT, &head)?;
        let mut future = br#"{"future":true,"#.to_vec();
        future.extend_from_slice(&raw[1..]);
        header.objects.remove(&head);
        header.head = digest(COMMIT, &future);
        header
            .objects
            .insert(header.head.clone(), (COMMIT.into(), future.len()));
        let mut bytes = Vec::new();
        header.write(&mut bytes)?;
        bytes.extend(frames);
        bytes.extend_from_slice(header.head.as_bytes());
        bytes.extend(future);
        let err = dest.receive(&bytes[..], "same").unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorCode::InvalidData);
        assert_eq!(dest.tip("main")?, before);
        let err = dest.receive(&b"TABULA04"[..], "same").unwrap_err();
        assert_eq!(
            crate::classify_error(&err),
            crate::ErrorCode::UnsupportedFormat
        );
        let mut good = Vec::new();
        source.send(&head, &mut good)?;
        assert_eq!(dest.receive(&good[..], "same")?, head);
        Ok(())
    }

    #[test]
    fn bounded_records_reject_bad_counts_ids_types_sizes_and_truncation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = Repo::init(tmp.path().join("source"))?;
        let header = repo.manifest(&repo.tip("work")?.head)?;
        let mut bytes = vec![];
        let len = header.write_large(&mut bytes)?;
        assert_eq!(len, bytes.len());
        assert_eq!(header.objects.len(), 2);
        let start = len - 2 * ENTRY;
        for cut in [0, 7, 8, start - 1, start, start + 1, len - 1] {
            assert!(Header::read(&mut &bytes[..cut], 2).is_err());
        }
        assert!(Header::read(&mut &bytes[..], 1).is_err());
        let mutate = |offset: usize, value: &[u8]| {
            let mut bad = bytes.clone();
            bad[offset..offset + value.len()].copy_from_slice(value);
            assert!(Header::read(&mut &bad[..], 2).is_err());
        };
        mutate(8, b"!");
        mutate(start - 4, &u32::MAX.to_be_bytes());
        mutate(start, b"!");
        mutate(start + 64, &[4]);
        mutate(start + 65, &u32::MAX.to_be_bytes());
        mutate(start + ENTRY, &bytes[start..start + 64]);
        let mut total = MAX_TRANSFER;
        assert!(account(&mut total, 1).is_err());
        Ok(())
    }

    #[test]
    fn both_formats_share_receipts_but_never_publish_incomplete_rewrites() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = Repo::init(tmp.path().join("source"))?;
        let dest = Repo::init(tmp.path().join("dest"))?;
        let file = File::plain(vec![1]);
        let plan = source.confirm("work", vec![Change::Put("x".into(), file.clone())])?;
        let before = source.record(&plan, &[], "seed", "seed", |_| Ok(file.clone()))?;
        let tip = source.rewrite(
            "work",
            &before,
            "amend",
            Edit::Amend {
                message: "edited".into(),
                draft: None,
            },
        )?;
        let mut legacy = vec![];
        source.send(&tip.head, &mut legacy)?;
        assert!(legacy.starts_with(MAGIC));
        let header = source.manifest(&tip.head)?;
        let raw = serde_json::to_vec(&header)?;
        assert_eq!(&legacy[12..12 + raw.len()], raw);
        assert_eq!(
            header.fingerprint("delta")?,
            (digest("delta", &raw), raw.len())
        );
        let mut large = vec![];
        header.write_large(&mut large)?;
        large.extend_from_slice(&legacy[12 + raw.len()..]);
        let mut corrupt = large.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        let mut trailing = large.clone();
        trailing.push(0);
        for bad in [&large[..large.len() - 1], &corrupt[..], &trailing[..]] {
            assert!(dest.receive(bad, "pull").is_err());
            assert!(dest.successors(&before.head)?.is_empty());
            assert_eq!(dest.tip("main")?.generation, 0);
        }
        assert_eq!(dest.receive(&large[..], "pull")?, tip.head);
        assert_eq!(dest.receive(&legacy[..], "pull")?, tip.head);
        assert_eq!(dest.successors(&before.head)?.len(), 1);
        for id in dest.db.object_ids(Some(REWRITE))? {
            dest.db.replace_object(&id, REWRITE, &[0])?;
        }
        assert!(dest.receive(&large[..], "pull").is_err());
        for id in dest.db.object_ids(Some(REWRITE))? {
            dest.db.remove_object(&id)?;
        }
        assert!(dest.audit_full(&tip.head).is_err());
        assert_eq!(dest.receive(&large[..], "pull")?, tip.head);
        assert_eq!(dest.successors(&before.head)?.len(), 1);
        dest.audit_full(&tip.head)?;
        let mut different = vec![];
        source.send(&before.head, &mut different)?;
        assert!(dest.receive(&different[..], "pull").is_err());
        Ok(())
    }
}
