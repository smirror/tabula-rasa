use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use tabula_rasa::{Commit, File, Origin, Tip};

pub type Rows = BTreeMap<String, Vec<u8>>;
type Row = (String, Vec<u8>);

#[derive(Serialize, Deserialize)]
pub struct Record {
    pub objects: Rows,
    pub tip: Row,
    pub receipt: Row,
    pub(crate) expected: Option<Vec<u8>>,
}

impl Record {
    // Check the receipt first: a retry can arrive after a later commit.
    pub fn is_new(&self, get: impl Fn(&str) -> Result<Option<Vec<u8>>>) -> Result<bool> {
        if let Some(saved) = get(&self.receipt.0)? {
            ensure!(saved == self.receipt.1, "request ID reused");
            return Ok(false);
        }
        ensure!(get(&self.tip.0)? == self.expected, "stale tip");
        Ok(true)
    }

    pub fn rows(&self) -> impl Iterator<Item = (&String, &Vec<u8>)> {
        self.objects.iter().chain([
            (&self.tip.0, &self.tip.1),
            (&self.receipt.0, &self.receipt.1),
        ])
    }
}

fn put(objects: &mut Rows, kind: &str, body: Vec<u8>) -> String {
    let id = format!(
        "{:x}",
        Sha256::new()
            .chain_update(kind)
            .chain_update([0])
            .chain_update(&body)
            .finalize()
    );
    objects.insert(format!("{kind}/{id}"), body);
    id
}

// P8's private radix node format; the fixture has only single-byte paths.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Node {
    pub file: Option<File<String>>,
    pub children: BTreeMap<u8, String>,
}

pub fn prepare(
    who: usize,
    step: usize,
    k: u8,
    old: Option<&Tip>,
    read: impl Fn(u8) -> Result<Vec<u8>>,
) -> Result<(Record, Tip)> {
    let mut objects = Rows::new();
    let mut root = Node::default();
    for path in b'a'..b'a' + k {
        let blob = put(&mut objects, "blob", read(path)?);
        let leaf = Node {
            file: Some(File::plain(blob)),
            ..Node::default()
        };
        root.children
            .insert(path, put(&mut objects, "node", serde_json::to_vec(&leaf)?));
    }
    let request = format!("w{who}-{step}");
    let commit = Commit {
        origin: Origin::Ordinary,
        parents: old.iter().map(|t| t.head.clone()).collect(),
        snapshot: put(&mut objects, "node", serde_json::to_vec(&root)?),
        author: "p9".into(),
        message: "measure".into(),
        operation: request.clone(),
        renames: Some(vec![]),
    };
    let next = Tip {
        head: put(&mut objects, "commit", serde_json::to_vec(&commit)?),
        generation: old.map_or(1, |t| t.generation + 1),
    };
    let record = Record {
        objects,
        tip: (format!("tip/w{who}"), serde_json::to_vec(&next)?),
        // The result ID binds the operation, parent, index and every input byte.
        receipt: (
            format!("receipt/{request}"),
            serde_json::to_vec(&(old, &next))?,
        ),
        expected: old.map(serde_json::to_vec).transpose()?,
    };
    Ok((record, next))
}
