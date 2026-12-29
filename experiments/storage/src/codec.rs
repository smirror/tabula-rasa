use crate::record::{Record, Rows};
use crate::wire::{Frame, FrameLazyView, Row, RowLazyView};
use anyhow::{Context, Result, bail, ensure};
use buffa::{LazyMessageView, Message};

type Pair = (String, Vec<u8>);

pub fn encode(mode: &str, record: &Record) -> Result<Vec<u8>> {
    match mode {
        "log" => Ok(postcard::to_allocvec(record)?),
        "buffa" | "lazy" => {
            let row = |key: &str, value: &[u8]| Row {
                key: key.to_owned(),
                value: value.to_vec(),
                ..Default::default()
            };
            Ok(Frame {
                tip: row(&record.tip.0, &record.tip.1).into(),
                receipt: row(&record.receipt.0, &record.receipt.1).into(),
                expected: record.expected.clone(),
                objects: record.objects.iter().map(|(k, v)| row(k, v)).collect(),
                ..Default::default()
            }
            .encode_to_vec())
        }
        "binary" => encode_binary(record),
        _ => bail!("unknown log codec: {mode}"),
    }
}

fn insert(objects: &mut Rows, (key, value): Pair) -> Result<()> {
    ensure!(objects.insert(key, value).is_none(), "duplicate object");
    Ok(())
}

pub fn decode(mode: &str, body: &[u8], audit: bool) -> Result<Record> {
    let mut objects = Rows::new();
    let (tip, receipt, expected) = match mode {
        "log" => return Ok(postcard::from_bytes(body)?),
        "buffa" => {
            let frame = Frame::decode_from_slice(body)?;
            let pair = |row: Row| (row.key, row.value);
            for row in frame.objects {
                insert(&mut objects, pair(row))?;
            }
            (
                pair(frame.tip.into_option().context("missing tip")?),
                pair(frame.receipt.into_option().context("missing receipt")?),
                frame.expected,
            )
        }
        "lazy" => {
            let frame = FrameLazyView::decode_lazy(body)?;
            let pair = |row: RowLazyView<'_>| (row.key.to_owned(), row.value.to_vec());
            if audit {
                for row in frame.objects.iter() {
                    insert(&mut objects, pair(row?))?;
                }
            }
            (
                pair(frame.tip.get()?.context("missing tip")?),
                pair(frame.receipt.get()?.context("missing receipt")?),
                frame.expected.map(<[u8]>::to_vec),
            )
        }
        "binary" => return decode_binary(body, audit),
        _ => bail!("unknown log codec: {mode}"),
    };
    Ok(Record {
        objects,
        tip,
        receipt,
        expected,
    })
}

// LE u32 lengths; tip and receipt first, then tagged expected and counted objects.
fn encode_binary(record: &Record) -> Result<Vec<u8>> {
    fn put(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
        out.extend(u32::try_from(bytes.len())?.to_le_bytes());
        out.extend_from_slice(bytes);
        Ok(())
    }
    let mut out = Vec::new();
    for (key, value) in [&record.tip, &record.receipt] {
        put(&mut out, key.as_bytes())?;
        put(&mut out, value)?;
    }
    out.push(u8::from(record.expected.is_some()));
    if let Some(expected) = &record.expected {
        put(&mut out, expected)?;
    }
    out.extend(u32::try_from(record.objects.len())?.to_le_bytes());
    for (key, value) in &record.objects {
        put(&mut out, key.as_bytes())?;
        put(&mut out, value)?;
    }
    Ok(out)
}

fn decode_binary(mut body: &[u8], audit: bool) -> Result<Record> {
    fn len(body: &mut &[u8]) -> Result<usize> {
        Ok(u32::from_le_bytes(body.split_off(..4).context("short length")?.try_into()?) as usize)
    }
    fn bytes<'a>(body: &mut &'a [u8]) -> Result<&'a [u8]> {
        let n = len(body)?;
        body.split_off(..n).context("short field")
    }
    fn row(body: &mut &[u8]) -> Result<Pair> {
        Ok((
            str::from_utf8(bytes(body)?)?.to_owned(),
            bytes(body)?.to_vec(),
        ))
    }
    let tip = row(&mut body)?;
    let receipt = row(&mut body)?;
    let expected = match body.split_off_first() {
        Some(0) => None,
        Some(1) => Some(bytes(&mut body)?.to_vec()),
        _ => bail!("invalid expected tag"),
    };
    let count = len(&mut body)?;
    let mut objects = Rows::new();
    if audit {
        for _ in 0..count {
            insert(&mut objects, row(&mut body)?)?;
        }
        ensure!(body.is_empty(), "trailing object bytes");
    }
    Ok(Record {
        objects,
        tip,
        receipt,
        expected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_index_only_replay() -> Result<()> {
        let (mut record, _) = crate::record::prepare(0, 0, 1, None, |_| Ok(vec![0, 255]))?;
        for expected in [None, Some(vec![]), Some(vec![42])] {
            record.expected = expected;
            assert_eq!(encode("buffa", &record)?, encode("lazy", &record)?);
            for mode in ["log", "buffa", "lazy", "binary"] {
                let body = encode(mode, &record)?;
                for audit in [false, true] {
                    let got = decode(mode, &body, audit)?;
                    assert_eq!(got.tip, record.tip);
                    assert_eq!(got.receipt, record.receipt);
                    assert_eq!(got.expected, record.expected);
                    if !audit && matches!(mode, "lazy" | "binary") {
                        assert!(got.objects.is_empty());
                    } else {
                        assert_eq!(got.objects, record.objects);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn audit_rejects_truncation() -> Result<()> {
        let (record, _) = crate::record::prepare(0, 0, 1, None, |_| Ok(vec![1]))?;
        for mode in ["log", "buffa", "lazy", "binary"] {
            let mut body = encode(mode, &record)?;
            body.pop();
            assert!(decode(mode, &body, true).is_err(), "{mode}");
        }
        Ok(())
    }
}
