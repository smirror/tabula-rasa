use crate::record::{Record, Rows};
use anyhow::{Context, Result};
use std::path::Path;
use tabula_rasa::segment::Segment;

pub struct P20(Segment);

impl P20 {
    pub fn open(path: &Path) -> Result<Self> {
        if path.try_exists()? {
            return Ok(Self(Segment::open(path)?));
        }
        match Segment::create(path, Default::default()) {
            Ok(segment) => Ok(Self(segment)),
            // Another writer may have published the shared file first.
            Err(err)
                if err
                    .downcast_ref::<tempfile::PersistError>()
                    .is_some_and(|e| e.error.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                Ok(Self(Segment::open(path)?))
            }
            Err(err) => Err(err),
        }
    }

    pub fn write(&mut self, record: &Record) -> Result<bool> {
        let mut tx = self.0.begin()?;
        if !record.is_new(|key| tx.get(key.as_bytes()))? {
            return Ok(false);
        }
        for (key, value) in record.rows() {
            tx.set(key.as_bytes().to_vec(), Some(value.clone()));
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn load(&mut self) -> Result<Rows> {
        let tx = self.0.begin()?;
        let mut rows = Rows::new();
        for key in tx.audit_keys() {
            let value = tx.get(key)?.context("missing indexed P20 value")?;
            rows.insert(std::str::from_utf8(key)?.to_owned(), value);
        }
        Ok(rows)
    }
}

#[test]
fn reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("segment");
    let (record, _) = crate::record::prepare(0, 0, 1, None, |_| Ok(vec![42]))?;
    assert!(P20::open(&path)?.write(&record)?);
    let mut reopened = P20::open(&path)?;
    assert!(!reopened.write(&record)?);
    let expected: Rows = record.rows().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(reopened.load()?, expected);
    Ok(())
}
