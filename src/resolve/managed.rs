//! Managed tickets pin the conditions shown to the owner. Only the decision
//! keys (not the ticket, candidate or verification) can survive a new tip.
use super::{Answer, ConflictPath, File, Id, Patch, Repo, Review, Ticket};
use crate::store::{BLOB, digest};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const TICKET: &str = "hub-conflict-v1";
const DECISION: &str = "hub-decision-v1";

#[derive(Serialize)]
struct Identities {
    base: Option<Id>,
    left: Option<Id>,
    right: Option<Id>,
}

type Group = BTreeMap<String, Identities>;
type Groups = BTreeMap<Id, Group>;

// A missing input prevents recomputing the keys. Keep just enough of the
// original presentation to refuse stale, partial or conflicting answers
// even on that error path. These hints can never authorize a successful write.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Presentation {
    Scoped {
        revision: i64,
        groups: BTreeMap<Id, Vec<String>>,
        automatic: Vec<String>,
    },
    Legacy(Vec<Id>),
}

#[derive(Serialize)]
struct Point<'a> {
    entry: &'a ConflictPath<Id>,
    identities: Identities,
    namespace: Option<Id>,
    left_moves: Vec<&'a str>,
    right_moves: Vec<&'a str>,
}

impl Repo {
    // Unlike the legacy plan-wide guard, bind just this absent endpoint to
    // the blocking ancestor or the entire directory below it. Neither is an
    // editable path merely because it affects a decision.
    fn endpoint_namespace(&self, head: &str, snapshot: &str, path: &str) -> Result<Option<Id>> {
        let mut guard = None;
        let entry = self.lookup_with(snapshot, path, false, |id, prefix| {
            let node = self
                .node(id)
                .map_err(|e| crate::gap::Missing::locate(e, Some(head), prefix))?;
            node.validate_at(prefix)?;
            if prefix == path {
                guard = node.children.get(&b'/').cloned();
            } else if path[prefix.len()..].starts_with('/')
                && let Some(file) = &node.file
            {
                guard = Some(digest(
                    "hub-ancestor",
                    &serde_json::to_vec(&(prefix, file))?,
                ));
            }
            Ok(node)
        })?;
        ensure!(entry.is_none(), "incorrect absent endpoint");
        Ok(guard)
    }

    fn decision_groups(&self, ticket: &Ticket, answering: bool) -> Result<Groups> {
        let plan = &ticket.plan;
        ensure!(!plan.paths.is_empty(), "empty managed conflict");
        // Uncontested changes come from the submission. Automatically
        // merged bodies have already been stored by review_managed.
        for (path, file) in &plan.patch {
            if let Some(file) = file {
                self.get(BLOB, &file.data)
                    .map_err(|e| crate::gap::Missing::locate(e, Some(&ticket.item.source), path))?;
            }
        }
        let common = digest(
            "hub-comparison-v1",
            &serde_json::to_vec(&(
                &ticket.target,
                &ticket.item,
                &plan.base,
                &plan.patch,
                self.decision_context(ticket)?,
            ))?,
        );
        let snapshot = self.commit(&ticket.left)?.snapshot;
        let mut points = BTreeMap::new();
        let mut graph = BTreeMap::<&str, Vec<&str>>::new();
        for (path, entry) in &plan.paths {
            let identity = |head: &str, file: &Option<File<Id>>| -> Result<Option<Id>> {
                let Some(file) = file else { return Ok(None) };
                self.get(BLOB, &file.data)
                    .map_err(|e| crate::gap::Missing::locate(e, Some(head), path))?;
                let identity = self.decision_file_id(head, path).map_err(|e| {
                    if answering {
                        e
                    } else {
                        self.comparison_failure(e, Some(head))
                    }
                })?;
                Ok(Some(identity))
            };
            let identities = Identities {
                base: identity(&plan.base, &entry.base)?,
                left: identity(&ticket.left, &entry.left)?,
                right: identity(&ticket.item.source, &entry.right)?,
            };
            let namespace = if entry.left.is_none() {
                self.endpoint_namespace(&ticket.left, &snapshot, path)?
            } else {
                None
            };
            points.insert(
                path.as_str(),
                Point {
                    entry,
                    identities,
                    namespace,
                    left_moves: vec![],
                    right_moves: vec![],
                },
            );
            // Siblings only share a group if a disputed ancestor connects them.
            for (end, _) in path.match_indices('/') {
                let parent = &path[..end];
                if plan.paths.contains_key(parent) {
                    graph.entry(parent).or_default().push(path);
                    graph.entry(path).or_default().push(parent);
                }
            }
        }
        for (left, moves) in [(true, &plan.left_moves), (false, &plan.right_moves)] {
            for (from, to) in moves {
                ensure!(points.contains_key(to.as_str()), "missing move destination");
                let p = points
                    .get_mut(from.as_str())
                    .context("missing move source")?;
                if left {
                    p.left_moves.push(to)
                } else {
                    p.right_moves.push(to)
                }
                graph.entry(from).or_default().push(to);
                graph.entry(to).or_default().push(from);
            }
        }
        let mut groups = Groups::new();
        while let Some(&start) = points.keys().next() {
            let mut component = BTreeMap::new();
            let mut todo = vec![start];
            while let Some(path) = todo.pop() {
                if let Some(point) = points.remove(path) {
                    component.insert(path, point);
                    if let Some(neighbors) = graph.remove(path) {
                        todo.extend(neighbors);
                    }
                }
            }
            let key = digest("hub-group-v1", &serde_json::to_vec(&(&common, &component))?);
            let paths = component
                .into_iter()
                .map(|(p, point)| (p.to_owned(), point.identities))
                .collect();
            groups.insert(key, paths);
        }
        Ok(groups)
    }

    // Identity and rule walks use their own read transactions. Fence their
    // results here: write() checks the policy revision, and adoption of any
    // pending prerequisite also changes the target generation.
    fn lock_decisions(&self, ticket: &Ticket, epoch: i64) -> Result<Transaction<'_>> {
        ensure!(
            self.hub_guard.get().is_some() && ticket.target == "main",
            "unmanaged ticket"
        );
        let tx = self.write()?;
        self.check_epoch(epoch)?;
        ensure!(
            self.tip(&ticket.target)? == ticket.expected,
            "stale conflict; prepare again"
        );
        for item in ticket.prefix.iter().chain([&ticket.item]) {
            ensure!(
                self.status(&ticket.target, &item.request)?
                    .is_some_and(|r| r.adopted.is_none() && r.submission == *item),
                "stale submission"
            );
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS hub_decisions(
            comparison TEXT PRIMARY KEY, decision TEXT NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(tx)
    }

    fn save_presentation(
        &self,
        ticket: &Ticket,
        groups: &Groups,
        automatic: &Answer,
    ) -> Result<Id> {
        let scope = Presentation::Scoped {
            revision: self.hub_guard.get().context("unmanaged ticket")?,
            groups: groups
                .iter()
                .map(|(key, paths)| (key.clone(), paths.keys().cloned().collect()))
                .collect(),
            automatic: automatic.keys().cloned().collect(),
        };
        self.put_json(TICKET, &(ticket, scope))
    }

    fn check_repair_answer(
        &self,
        groups: &BTreeMap<Id, Vec<String>>,
        answer: &Answer,
    ) -> Result<()> {
        for (key, paths) in groups {
            if !paths.iter().any(|p| answer.contains_key(p)) {
                continue;
            }
            ensure!(
                paths.iter().all(|p| answer.contains_key(p)),
                "incomplete decision group"
            );
            if let Some(old) = self.decision_id(key)? {
                let part: Patch = paths
                    .iter()
                    .map(|p| {
                        (
                            p.clone(),
                            answer[p].as_ref().map(|f| File {
                                data: digest(BLOB, &f.data),
                                executable: f.executable,
                            }),
                        )
                    })
                    .collect();
                ensure!(
                    digest(DECISION, &serde_json::to_vec(&(key, part))?) == old,
                    "conflict already answered differently"
                );
            }
        }
        Ok(())
    }

    fn open_decisions(
        &self,
        request: &str,
        id: &str,
        answer: Option<&Answer>,
    ) -> Result<(Transaction<'_>, Ticket, Groups)> {
        let epoch = self.epoch()?;
        // An unknown or foreign ticket is not proof of a dependency.
        let (ticket, presentation): (Ticket, Presentation) =
            serde_json::from_slice(&self.get(TICKET, id)?)?;
        ensure!(ticket.item.request == request, "wrong receipt");
        if let Presentation::Scoped { revision, .. } = &presentation {
            ensure!(
                self.hub_guard.get() == Some(*revision),
                "stale ticket revision"
            );
        }
        if let Some(answer) = answer {
            ensure!(self.may_reuse_answer(request)?, "inactive answer");
            ensure!(
                !answer.is_empty() && answer.keys().all(|p| ticket.plan.paths.contains_key(p)),
                "expected disputed paths only"
            );
        }
        let groups = match self.decision_groups(&ticket, answer.is_some()) {
            Err(e) if e.is::<crate::gap::Missing>() => {
                // Check freshness even on this early exit. The transaction
                // rolls back; the caller must replay the exact answer.
                let _tx = self.lock_decisions(&ticket, epoch)?;
                let Presentation::Scoped {
                    groups, automatic, ..
                } = &presentation
                else {
                    anyhow::bail!("legacy ticket needs fresh inspection");
                };
                let op = if let Some(answer) = answer {
                    self.check_repair_answer(groups, answer)?;
                    "answer"
                } else {
                    "compare"
                };
                return Err(crate::gap::Need::decision_input(
                    e,
                    op,
                    id,
                    &ticket.item.source,
                    automatic,
                ));
            }
            other => other?,
        };
        ensure!(
            match &presentation {
                Presentation::Legacy(keys) => groups.keys().eq(keys),
                Presentation::Scoped { groups: prior, .. } => groups.keys().eq(prior.keys()),
            },
            "stale decision inputs; prepare again"
        );
        let tx = self.lock_decisions(&ticket, epoch)?;
        Ok((tx, ticket, groups))
    }

    fn decision_id(&self, key: &str) -> Result<Option<Id>> {
        Ok(self
            .db
            .query_row(
                "SELECT decision FROM hub_decisions WHERE comparison=?",
                [key],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn group_answer(&self, key: &str, group: &Group) -> Result<Option<Patch>> {
        let Some(id) = self.decision_id(key)? else {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.group_misses += 1);
            return Ok(None);
        };
        let bytes = self
            .get(DECISION, &id)
            .map_err(|e| crate::gap::Missing::decision(e, None))?;
        let (prior, patch): (Id, Patch) = serde_json::from_slice(&bytes)?;
        ensure!(
            prior == key && group.keys().eq(patch.keys()),
            "invalid managed decision"
        );
        for (path, file) in &patch {
            if let Some(file) = file {
                self.get(BLOB, &file.data)
                    .map_err(|e| crate::gap::Missing::decision(e, Some(path)))?;
            }
        }
        #[cfg(feature = "hub-trials")]
        self.prepare.count(|c| c.group_hits += 1);
        Ok(Some(patch))
    }

    pub(super) fn review_managed(&self, mut ticket: Ticket, automatic: &Answer) -> Result<Review> {
        let epoch = self.epoch()?;
        if !automatic.is_empty() {
            let tx = self.write()?;
            ticket.plan.patch.extend(self.store_answer(automatic)?);
            tx.commit()?;
        }
        let groups = self.decision_groups(&ticket, false)?;
        let tx = self.lock_decisions(&ticket, epoch)?;
        let mut answered = Patch::new();
        if self.may_reuse_answer(&ticket.item.request)? {
            for (key, group) in &groups {
                match self.group_answer(key, group) {
                    Err(e) if e.is::<crate::gap::Missing>() => {
                        #[cfg(feature = "hub-trials")]
                        self.prepare.count(|c| c.missing_object += 1);
                        // An independent advance may have invalidated the
                        // original ticket without changing this group's key.
                        // Persist only a fresh ticket, never a partial answer.
                        let id = self.save_presentation(&ticket, &groups, automatic)?;
                        tx.commit()?;
                        return Err(crate::gap::Need::for_operation(e, "reuse-answer", &id));
                    }
                    found => answered.extend(found?.into_iter().flatten()),
                }
            }
        } else {
            #[cfg(feature = "hub-trials")]
            self.prepare.count(|c| c.reuse_denied += 1);
        }
        if ticket.plan.paths.keys().eq(answered.keys()) {
            // Only explicitly answered paths belong to the owner. The rest
            // of plan.patch may include automatic merges and unrelated edits.
            let paths = answered.keys().cloned().collect();
            ticket.plan.patch.extend(answered);
            let head = self.merge_commit(
                &ticket.target,
                &ticket.left,
                &ticket.item.source,
                &ticket.plan.patch,
            )?;
            tx.commit()?;
            return Ok(Review::Reused(head, paths));
        }
        // Keep the entire comparison for replay and inspection; only filter
        // the presentation. Never fold a partial decision into plan.patch.
        let id = self.save_presentation(&ticket, &groups, automatic)?;
        tx.commit()?;
        ticket.plan.paths.retain(|p, _| !answered.contains_key(p));
        ticket
            .plan
            .left_moves
            .retain(|(from, _)| !answered.contains_key(from));
        ticket
            .plan
            .right_moves
            .retain(|(from, _)| !answered.contains_key(from));
        self.pending_review(ticket, id)
    }

    pub(crate) fn answer_managed(
        &self,
        request: &str,
        ticket_id: &str,
        answer: &Answer,
    ) -> Result<()> {
        let (tx, mut ticket, groups) = self.open_decisions(request, ticket_id, Some(answer))?;
        let patch = self.store_answer(answer)?;
        for (key, group) in groups {
            if !group.keys().any(|p| patch.contains_key(p)) {
                continue;
            }
            ensure!(
                group.keys().all(|p| patch.contains_key(p)),
                "answer the entire move or namespace group"
            );
            let part: Patch = group
                .into_keys()
                .map(|p| (p.clone(), patch[&p].clone()))
                .collect();
            let id = self.put_json(DECISION, &(&key, &part))?;
            self.db.execute(
                "INSERT OR IGNORE INTO hub_decisions VALUES(?,?)",
                params![key, id],
            )?;
            let old: Id = self.db.query_row(
                "SELECT decision FROM hub_decisions WHERE comparison=?",
                [&key],
                |r| r.get(0),
            )?;
            ensure!(old == id, "conflict already answered differently");
        }
        // A contradictory file/directory choice must not poison an immutable
        // key. Validate the proposed tree without creating a merge or candidate.
        ticket.plan.patch.extend(patch);
        self.patch_version(&ticket.left, &ticket.plan.patch)
            .map_err(|e| crate::gap::Need::for_operation(e, "answer", ticket_id))?;
        #[cfg(feature = "hub-trials")]
        crate::hub::trials::gate("in-answer");
        tx.commit()?;
        #[cfg(feature = "hub-trials")]
        crate::hub::trials::gate("after-answer");
        Ok(())
    }

    pub(crate) fn decision_info(&self, request: &str, ticket_id: &str) -> Result<Value> {
        let (tx, ticket, groups) = self.open_decisions(request, ticket_id, None)?;
        let allowed = self.may_reuse_answer(request)?;
        let mut paths = BTreeMap::new();
        for (key, group) in groups {
            let answered = allowed
                && self
                    .group_answer(&key, &group)
                    .map_err(|e| crate::gap::Need::for_operation(e, "reuse-answer", ticket_id))?
                    .is_some();
            for (path, identities) in group {
                let kind = ticket.plan.paths[&path].kind;
                paths.insert(
                    path,
                    json!({"key":key,"kind":kind,"identities":identities,"answered":answered}),
                );
            }
        }
        tx.commit()?;
        Ok(json!({"paths":paths}))
    }
}

#[test]
fn independent_path_and_move_into_a_directory_are_separate_decisions() -> Result<()> {
    use crate::{
        Change, Rule,
        hub::{Member, Policy, Session},
    };
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("hub");
    let admin = Repo::init(&path)?;
    let put = |p: &str, v| Change::Put(p.into(), File::plain(vec![v]));
    let save = |task: &str, key: &str, edits: Vec<Change<Vec<u8>>>, v| {
        admin.record_fast(task, &admin.tip(task)?, edits, key, key, |_| {
            Ok(File::plain(vec![v]))
        })
    };
    let advance = |head: &str| -> Result<()> {
        let tx = admin.write()?;
        admin.advance("main", &admin.tip("main")?, head)?;
        tx.commit()?;
        Ok(())
    };
    let base = save(
        "work",
        "base",
        vec![put("old", 1), put("x", 1), put("check", 1)],
        1,
    )?;
    admin.branch("other", &base.head)?;
    let left = save("work", "left", vec![put("x", 2), put("dir/y", 2)], 2)?;
    advance(&left.head)?;
    let right = save(
        "other",
        "right",
        vec![put("x", 3), Change::Rename("old".into(), "dir".into())],
        3,
    )?;
    let leaf = "a".repeat(64);
    let member = Member {
        leaves: vec![leaf.clone()],
        grants: vec!["read".into(), "submit".into(), "answer".into()],
    };
    admin.set_policy(&Policy {
        rule: Rule::nonempty("check"),
        members: BTreeMap::from([("a".into(), member)]),
    })?;
    let hub = Repo::open(&path)?;
    let session = Session::open(&hub, &leaf)?;
    let request = "hub/a/job";
    hub.submit("main", &right.head, request, &[])?;
    let prepare = || hub.managed_batch(&session, 1);
    let issue = prepare()?.details.remove(request).unwrap();
    let ticket = &issue.id;
    let keys = hub.decision_info(request, ticket)?;
    // Existing complete presentations still validate without migration.
    let (saved, scope): (Ticket, Presentation) = serde_json::from_slice(&hub.get(TICKET, ticket)?)?;
    let Presentation::Scoped { groups, .. } = scope else {
        panic!("missing scope")
    };
    let legacy = hub.put_json(TICKET, &(saved, groups.into_keys().collect::<Vec<_>>()))?;
    assert_eq!(hub.decision_info(request, &legacy)?, keys);
    let paths = &keys["paths"];
    assert_eq!(paths["dir"]["key"], paths["dir/y"]["key"]);
    assert_eq!(paths["dir"]["key"], paths["old"]["key"]);
    assert_ne!(paths["dir"]["key"], paths["x"]["key"]);
    let mut keep_left: Answer = issue.paths.into_iter().map(|(p, f)| (p, f.left)).collect();
    let local = admin.batch("main", 1)?.details.remove(request).unwrap();
    admin.resolve(&local.id, &keep_left)?;
    assert!(hub.answer_managed(request, &local.id, &keep_left).is_err());
    assert!(prepare()?.candidate.is_none());
    let x = Answer::from([("x".into(), keep_left.remove("x").unwrap())]);
    assert!(hub.answer_managed("hub/a/other", ticket, &x).is_err());
    let outside = Answer::from([("check".into(), None)]);
    assert!(hub.answer_managed(request, ticket, &outside).is_err());
    let mut partial = x.clone();
    partial.insert("old".into(), None);
    assert!(hub.answer_managed(request, ticket, &partial).is_err());
    assert_eq!(hub.decision_info(request, ticket)?, keys);
    hub.answer_managed(request, &legacy, &keep_left)?;
    hub.answer_managed(request, ticket, &keep_left)?;
    let pending = prepare()?.details.remove(request).unwrap();
    assert!(pending.paths.keys().eq(x.keys()) && pending.right_moves.is_empty());
    assert_eq!(
        hub.decision_info(request, ticket)?["paths"]["dir"]["answered"],
        true
    );
    hub.answer_managed(request, ticket, &x)?;
    let different = Answer::from([("x".into(), None)]);
    assert!(hub.answer_managed(request, ticket, &different).is_err());
    assert_eq!(prepare()?.reused, [request]);
    advance(&left.head)?;
    assert!(hub.answer_managed(request, ticket, &x).is_err());
    assert_eq!(prepare()?.reused, [request]);
    save("work", "delete", vec![Change::Delete("x".into())], 0)?;
    let recreated = save("work", "again", vec![put("x", 2)], 2)?;
    advance(&recreated.head)?;
    let fresh = prepare()?.details.remove(request).unwrap();
    assert!(fresh.paths.keys().eq(x.keys()));
    let next = hub.decision_info(request, &fresh.id)?;
    assert_ne!(
        next["paths"]["x"]["identities"]["left"],
        paths["x"]["identities"]["left"]
    );
    // Misplace the previous proof's payload in the new row. The old
    // answer must still be ineligible, even for identical file contents.
    assert_eq!(admin.db.execute(
        "UPDATE decision_file_v2 SET (file_id,birth,bytes) =
        (SELECT file_id,birth,bytes FROM decision_file_v2 WHERE version=?1 AND path='x')
        WHERE version=?2 AND path='x' AND epoch=(SELECT epoch FROM decision_file_v2 WHERE version=?1 AND path='x')",
        [&left.head, &recreated.head],
    )?, 1);
    let mut after_damage = prepare()?;
    assert!(after_damage.reused.is_empty());
    let still_pending = after_damage.details.remove(request).unwrap();
    assert_eq!(still_pending.id, fresh.id);
    assert_eq!(hub.decision_info(request, &still_pending.id)?, next);
    Ok(())
}
