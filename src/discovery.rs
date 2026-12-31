//! Explicit document dependency policy, not a general Markdown interpreter.
//! The client walks a pinned version breadth-first, using only path requests.
use crate::{Id, Repo, check_path};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Serialize)]
pub struct Discovery {
    head: Id,
    scope: String,
    manifest: String,
    pending: BTreeSet<String>,
    paths: BTreeSet<String>,
    rounds: usize,
    #[serde(skip)]
    validated_epoch: Option<i64>,
    #[serde(skip)]
    destination: Id,
}

fn inside(scope: &str, path: &str) -> Result<()> {
    check_path(path)?;
    ensure!(
        scope == "."
            || path
                .strip_prefix(scope)
                .is_some_and(|rest| rest.starts_with('/')),
        "outside scope: {path}"
    );
    Ok(())
}
fn resolve(scope: &str, origin: &str, target: &str) -> Result<String> {
    let dest = target.split('#').next().unwrap();
    if dest.is_empty() && target.starts_with('#') {
        return Ok(origin.to_owned());
    }
    let mut parts: Vec<_> = origin.split('/').collect();
    parts.pop();
    let floor = if scope == "." {
        0
    } else {
        scope.split('/').count()
    };
    for part in dest.split('/') {
        match part {
            ".." => {
                ensure!(parts.len() > floor, "reference escapes scope: {target}");
                parts.pop();
            }
            "." => {}
            "" => anyhow::bail!("invalid reference: {target}"),
            component => {
                check_path(component)?;
                parts.push(component);
            }
        }
    }
    let path = parts.join("/");
    inside(scope, &path)?;
    Ok(path)
}
fn links(text: &str) -> Result<Vec<&str>> {
    let mut found = vec![];
    for line in text.lines() {
        ensure!(
            !line.contains(['<', '\\']),
            "unsupported markup; specify dependencies explicitly"
        );
        let mut rest = line;
        while let Some((_, link)) = rest.split_once('[') {
            let (label, after) = link
                .split_once("](")
                .context("expected [label](path) or ![label](path)")?;
            ensure!(
                !label.contains(['[', ']']),
                "unsupported indirect reference"
            );
            let (target, tail) = after.split_once(')').context("unterminated reference")?;
            ensure!(!target.contains(['(', '[', ']']), "unsupported reference");
            found.push(target);
            rest = tail;
        }
    }
    Ok(found)
}
impl Discovery {
    /// Seeds are repository-relative; links and manifest entries are relative
    /// to the referring file. An absent deps.list is optional, not an unknown one.
    pub fn new(destination: &Repo, head: &str, scope: &str, seeds: &[String]) -> Result<Self> {
        if scope != "." {
            check_path(scope)?;
        }
        ensure!(!seeds.is_empty(), "document seeds required");
        let manifest = if scope == "." {
            "deps.list".to_string()
        } else {
            format!("{scope}/deps.list")
        };
        check_path(&manifest)?;
        let mut pending = BTreeSet::from([manifest.clone()]);
        for p in seeds {
            inside(scope, p)?;
            ensure!(p.ends_with(".md"), "expected .md seed");
            pending.insert(p.clone());
        }
        Ok(Self {
            head: head.into(),
            scope: scope.into(),
            manifest,
            pending,
            paths: BTreeSet::new(),
            rounds: 0,
            validated_epoch: None,
            destination: destination.actor.clone(),
        })
    }
    pub fn rounds(&self) -> usize {
        self.rounds
    }
    /// Result as of the last successful step, not a lease on a live DB.
    pub fn paths(&self) -> Result<&BTreeSet<String>> {
        ensure!(
            self.pending.is_empty() && self.validated_epoch.is_some(),
            "dependency discovery incomplete"
        );
        Ok(&self.paths)
    }
    fn check_previous(&self, destination: &Repo) -> Result<()> {
        if self.rounds == 0 {
            return Ok(());
        }
        for path in &self.paths {
            destination
                .read(&self.head, path)
                .with_context(|| format!("previously fetched dependency unavailable: {path}"))?;
        }
        if !self.paths.contains(&self.manifest) {
            let snapshot = destination.commit(&self.head)?.snapshot;
            ensure!(
                destination.lookup(&snapshot, &self.manifest)?.is_none(),
                "invalid manifest absence proof"
            );
        }
        Ok(())
    }
    /// Advance exactly one frontier. An error leaves that frontier retryable.
    pub fn step(&mut self, destination: &Repo, source: &Repo) -> Result<bool> {
        ensure!(
            destination.actor == self.destination,
            "different destination"
        );
        let previous = self.validated_epoch.take();
        let epoch = destination.epoch()?;
        let recheck = previous != Some(epoch) || self.pending.is_empty();
        if recheck {
            self.check_previous(destination)?;
        }
        if self.pending.is_empty() {
            destination.check_epoch(epoch)?;
            self.validated_epoch = Some(epoch);
            return Ok(true);
        }
        ensure!(
            self.paths.len() + self.pending.len() <= 4096 && self.rounds < 128,
            "dependency discovery limit"
        );
        destination.fetch_paths(
            source,
            &self.head,
            &self.pending.iter().cloned().collect::<Vec<_>>(),
        )?;
        let snapshot = destination.commit(&self.head)?.snapshot;
        let mut next = BTreeSet::new();
        let mut loaded = vec![];
        for p in &self.pending {
            if *p == self.manifest && destination.lookup(&snapshot, p)?.is_none() {
                continue;
            }
            let f = destination
                .read(&self.head, p)
                .with_context(|| format!("unavailable dependency: {p}"))?;
            loaded.push(p.clone());
            if *p != self.manifest && !p.ends_with(".md") {
                continue;
            }
            let text = std::str::from_utf8(&f.data).with_context(|| format!("not UTF-8: {p}"))?;
            let entries = if *p == self.manifest {
                text.lines()
                    .filter(|s| !s.is_empty() && !s.trim_start().starts_with('#'))
                    .collect()
            } else {
                links(text).with_context(|| format!("cannot discover references in {p}"))?
            };
            for reference in entries {
                let q = resolve(&self.scope, p, reference)?;
                ensure!(
                    q != self.manifest,
                    "deps.list is reserved for common inputs"
                );
                if !self.paths.contains(&q) && !self.pending.contains(&q) {
                    next.insert(q);
                    ensure!(next.len() <= 4096, "frontier too large");
                }
            }
        }
        // A final result covers every frontier, including the optional list's
        // absence proof. A destructive change during this step aborts it.
        if next.is_empty() && !recheck {
            self.check_previous(destination)?;
        }
        destination.check_epoch(epoch)?;
        self.validated_epoch = Some(epoch);
        self.rounds += 1;
        self.paths.extend(loaded);
        self.pending = next;
        Ok(self.pending.is_empty())
    }
}
