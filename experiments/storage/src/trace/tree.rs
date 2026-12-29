//! Compare in-memory traversal of the same radix tree. Original IDs are
//! lookup keys only, not digests of the alternative representation.
use super::{Trace, path};
use crate::{
    record::Node,
    wire::{Edge, TreeNode, TreeNodeView},
};
use anyhow::{Result, ensure};
use buffa::{Message, MessageView};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, hint::black_box, time::Instant};
use tabula_rasa::{Commit, Tip};

#[derive(Clone, Copy, Debug)]
enum Mode {
    Json,
    Owned,
    View,
}

type Nodes<'a> = BTreeMap<&'a str, (&'a [u8], Vec<u8>)>;

fn lookup(mode: Mode, nodes: &Nodes<'_>, root: &str, path: &str, expected: &str) -> Result<()> {
    let mut node = &nodes[root];
    for label in path.bytes() {
        node = match mode {
            Mode::Json => {
                let n: Node = serde_json::from_slice(node.0)?;
                &nodes[n.children[&label].as_str()]
            }
            Mode::Owned => {
                let n = TreeNode::decode_from_slice(&node.1)?;
                let edge = n
                    .children
                    .iter()
                    .find(|e| e.label == u32::from(label))
                    .unwrap();
                &nodes[edge.id.as_str()]
            }
            Mode::View => {
                let n = TreeNodeView::decode_view(&node.1)?;
                let edge = n
                    .children
                    .iter()
                    .find(|e| e.label == u32::from(label))
                    .unwrap();
                &nodes[edge.id]
            }
        };
    }
    match mode {
        Mode::Json => {
            let f = serde_json::from_slice::<Node>(node.0)?.file.unwrap();
            ensure!(!f.executable && f.data == expected);
        }
        Mode::Owned => {
            let n = TreeNode::decode_from_slice(&node.1)?;
            ensure!(!n.executable && n.blob.as_deref() == Some(expected));
        }
        Mode::View => {
            let n = TreeNodeView::decode_view(&node.1)?;
            ensure!(!n.executable && n.blob == Some(expected));
        }
    }
    Ok(())
}

pub fn run() -> Result<()> {
    let trace = Trace::generate(40_000, 0, 0)?;
    let tip: Tip = serde_json::from_slice(&trace.seed.tip.1)?;
    let commit: Commit =
        serde_json::from_slice(&trace.seed.objects[&format!("commit/{}", tip.head)])?;
    let mut nodes = Nodes::new();
    for (key, bytes) in &trace.seed.objects {
        let Some(id) = key.strip_prefix("node/") else {
            continue;
        };
        let n: Node = serde_json::from_slice(bytes)?;
        let proto = TreeNode {
            executable: n.file.as_ref().is_some_and(|f| f.executable),
            blob: n.file.map(|f| f.data),
            children: n
                .children
                .into_iter()
                .map(|(label, id)| Edge {
                    label: label.into(),
                    id,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        nodes.insert(id, (bytes, proto.encode_to_vec()));
    }
    let queries: Vec<_> = (0..40_000)
        .map(|i| {
            let p = path(i);
            let version = if i == 39_999 { 31 } else { 0 };
            let id = format!("{:x}", Sha256::digest(format!("blob\0{p}:{version:02}\n")));
            (p, id)
        })
        .collect();
    let modes = [Mode::Json, Mode::Owned, Mode::View];
    let mut samples = [const { Vec::new() }; 3];
    for round in 0..=9 {
        for offset in 0..3 {
            let m = (round + offset) % 3;
            let start = Instant::now();
            for (p, id) in black_box(&queries) {
                lookup(modes[m], &nodes, &commit.snapshot, p, id)?;
            }
            if round != 0 {
                samples[m].push(start.elapsed().as_nanos());
            }
        }
    }
    for (mode, mut ns) in modes.into_iter().zip(samples) {
        ns.sort_unstable();
        println!(
            "{}",
            json!({"mode":format!("{mode:?}"),"paths":queries.len(),"samples":ns.len(),
            "median_ns_per_scan":ns[4],"min_ns_per_scan":ns[0],"max_ns_per_scan":ns[8],"verified":true})
        );
    }
    Ok(())
}
