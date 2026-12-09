// HexDB Core Engine: parent links, cascading deletes, the document trash
//
// A schema field can be a parent link (see `crate::schema::ParentLink`): it
// holds the ID of the document or file that owns this one, and says what
// happens to this document when its parent is deleted. Links mark ownership
// only. HexDB stays a document store: there are no joins over them, and writes
// don't check that a parent exists.
//
// Each link field gets a field index (unless one already starts with it), so
// finding a document's children is an index lookup, not a scan.
//
// The trash: every delete of a user document goes through `trash_deletes`
// inside the commit, which adds, in the same atomic batch, a copy of the
// document to `_trash` (kept `storage.trash_days`) and one record of the
// whole delete to `_deletes` (the delete history, kept
// `storage.delete_history_days`). Everything one commit deleted is one delete
// batch, and `restore_batch` puts all of it back in one commit. Deleted files
// go to the files trash as before (see engine::files); the batch lists them.
//
// A trash entry is `{from, doc_id, batch, deleted_at, deleted_by, expires_at,
// document: {...the stored fields...}}` with a fresh ID. The document's sealed
// fields stay sealed there (under `document.`, see engine::sealing) and its
// tokens stay tokens, and a restore writes it back as it was stored: with its
// `_schema` stamp, without validating it against a newer version.
//
// Cascades: before the trash, `cascade_deletes` follows the parent links from
// every document the commit deletes (breadth-first, so trees and cycles end):
// `cascade` children are deleted too, `detach` children get their link set to
// null (the batch records the old value, so a restore puts it back), and a
// `restrict` child that isn't going anyway refuses the whole commit. All of
// it is one atomic commit; a document the caller may not change refuses it
// too, so a delete never goes through partially. A child inserted at the same
// moment as its parent is deleted can be left behind: inserts don't check
// that their parent exists.
//
// Not deletes, so not trashed: TTL expiry, writes HexDB makes itself (files
// internals, replication), dropping a tessellation, and system tessellations.

use super::{writes::BatchItem, EngineError, HexDBEngine};
use crate::{
    document::{infer_fields_from_json, CompactFields, Document, FieldValue},
    filter::Filter,
    hex::DocKey,
    index::{IndexDef, IndexKind},
    schema::{OnDelete, ParentLink, SchemaInput},
    wal::WalOp,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use tracing::warn;
use ulid::Ulid;

/// Deleted documents, until they're restored, purged or expire.
pub const TRASH_TESSELLATION: &str = "_trash";
/// One record per delete batch: who deleted what, when, and how.
pub const DELETES_TESSELLATION: &str = "_deletes";
/// The field of a trash entry holding the deleted document's fields.
pub const TRASHED_DOCUMENT: &str = "document";

const DAY_MILLIS: i64 = 86_400_000;

/// What a delete was, for its history record (set by the code that deletes). It travels
/// with a linked delete's prepare to every partition (see `commit_linked_delete`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteContext {
    /// delete (by ID), filter, transaction, folder; empty: delete.
    pub kind: String,
    /// The filter of a delete by filter (already redacted).
    pub filter: Option<Value>,
    /// The batch ID to use (the caller reports it); none: a new one.
    pub batch: Option<Ulid>,
    /// Refuse the commit unless exactly this many documents and files go.
    pub expect: Option<usize>,
    /// Who deletes, when it isn't this hex's caller (a partition preparing its part).
    #[serde(default)]
    pub by: Option<String>,
}

tokio::task_local! {
    static CONTEXT: DeleteContext;
    static RESTORING: ();
    /// A participant preparing its part of a linked delete: the coordinator planned the
    /// cascade across partitions, so it isn't planned again here.
    static CASCADE_PLANNED: ();
    /// A commit whose enforced parents in other partitions the coordinator holds as reads
    /// (see `foreign_parents`): they aren't refused or checked here.
    static PARENTS_HELD: ();
}

pub(crate) async fn with_parents_held<F: Future>(f: F) -> F::Output {
    PARENTS_HELD.scope((), f).await
}

pub(crate) fn parents_held() -> bool {
    PARENTS_HELD.try_with(|_| ()).is_ok()
}

/// Run `f` as a restore (documents go back as they were stored).
pub(crate) async fn with_restoring<F: Future>(f: F) -> F::Output {
    RESTORING.scope((), f).await
}

pub(crate) async fn with_cascade_planned<F: Future>(f: F) -> F::Output {
    CASCADE_PLANNED.scope((), f).await
}

pub(crate) fn cascade_planned() -> bool {
    CASCADE_PLANNED.try_with(|_| ()).is_ok()
}

/// Run `f` with `context` describing the deletes it commits.
pub async fn with_delete_context<F: Future>(context: DeleteContext, f: F) -> F::Output {
    CONTEXT.scope(context, f).await
}

fn context() -> DeleteContext {
    CONTEXT.try_with(Clone::clone).unwrap_or_default()
}

/// The delete context the current task runs with (empty if none).
pub(crate) fn current_context() -> DeleteContext {
    context()
}

/// True while a restore commits (documents go back as they were stored).
pub(crate) fn is_restoring() -> bool {
    RESTORING.try_with(|_| ()).is_ok()
}

fn now_text() -> String {
    crate::clock::rfc3339_millis(jiff::Timestamp::now())
}

fn caller_login() -> String {
    crate::access::caller().map(|p| p.login.clone()).unwrap_or_else(|| "system".into())
}

fn string_field(doc: &Document, field: &str) -> Option<String> {
    match doc.data.get(field) {
        Some(FieldValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// What restoring a batch did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub batch: String,
    /// Documents put back, per tessellation.
    pub restored: BTreeMap<String, usize>,
    /// Documents left out because a document with the same ID exists again.
    pub skipped: Vec<Value>,
    /// Detached links set back to their parent.
    pub relinked: usize,
}

/// A link from a child tessellation's field to a parent tessellation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChildLink {
    /// The tessellation whose documents hold the link.
    pub tessellation: String,
    pub field: String,
    pub on_delete: OnDelete,
}

impl HexDBEngine {
    /// `tess`'s parent links in its current schema version: (field, link).
    pub fn parent_links(&self, tess: &str) -> Vec<(String, ParentLink)> {
        self.schemas(tess)
            .last()
            .map(|v| v.links().map(|(f, l)| (f.clone(), l.clone())).collect())
            .unwrap_or_default()
    }

    /// Every link pointing at `parent` (its own, for trees, included).
    pub fn child_links(&self, parent: &str) -> Vec<ChildLink> {
        let catalog = self.catalog.lock().unwrap();
        let mut out = Vec::new();
        for (tess, info) in &catalog.tessellations {
            let Some(current) = info.schemas.last() else { continue };
            for (field, link) in current.links() {
                if link.tessellation == parent {
                    out.push(ChildLink { tessellation: tess.clone(), field: field.clone(), on_delete: link.on_delete });
                }
            }
        }
        out
    }

    /// Refuse links to tessellations that don't exist or hold no user data.
    pub(crate) fn check_links(&self, tess: &str, input: &SchemaInput) -> Result<()> {
        for (field, rule) in &input.fields {
            let Some(link) = &rule.parent else { continue };
            if link.tessellation == tess {
                continue;
            }
            match self.tessellation_info(&link.tessellation) {
                Some(info) if info.is_user_data() => {}
                Some(_) => return Err(EngineError::Invalid(format!("{}: '{}' is a system tessellation; it can't be a parent.", field, link.tessellation)).into()),
                None => return Err(EngineError::Invalid(format!("{}: the parent tessellation '{}' doesn't exist.", field, link.tessellation)).into()),
            }
        }
        Ok(())
    }

    /// Give each of `tess`'s link fields an index, unless one already starts with it.
    pub(crate) async fn ensure_link_indexes(&self, tess: &str) {
        for (field, _) in self.parent_links(tess) {
            let covered = self
                .list_indexes(tess)
                .iter()
                .any(|i| i.def.kind == IndexKind::Field && i.def.fields.first() == Some(&field));
            if covered {
                continue;
            }
            let def = IndexDef { fields: vec![field.clone()], ..Default::default() };
            if let Err(e) = self.create_index(tess, def).await {
                warn!("⚠️ Couldn't index the parent link '{}' of '{}': {:#}", field, tess, e);
            }
        }
    }

    /// Refuse to drop a tessellation other tessellations link to as a parent.
    pub(crate) fn check_not_parent(&self, tess: &str) -> Result<()> {
        let others: Vec<String> = self
            .child_links(tess)
            .into_iter()
            .filter(|l| l.tessellation != tess)
            .map(|l| format!("{}.{}", l.tessellation, l.field))
            .collect();
        if others.is_empty() {
            return Ok(());
        }
        Err(EngineError::Conflict(format!(
            "'{}' is the parent of {} (parent links in their schemas). Remove those links first.",
            tess,
            others.join(", ")
        ))
        .into())
    }
}

/// What deleting some documents would do, following parent links.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CascadePlan {
    /// Every document and file that goes, per tessellation (the roots included).
    pub deleted: BTreeMap<String, usize>,
    /// Documents that stay with their link set to null, per tessellation.
    pub detached: BTreeMap<String, usize>,
    /// Children whose `restrict` link refuses the delete: per tessellation,
    /// a count and the first few IDs.
    pub blocked: BTreeMap<String, Value>,
    /// A few of the documents that go (tessellation/id), for previews.
    pub sample: Vec<String>,
    #[serde(skip)]
    deletes: Vec<(DocKey, u64)>,
    /// Every child the links' indexes listed when the cascade was planned.
    #[serde(skip)]
    seen: HashSet<DocKey>,
    #[serde(skip)]
    detaches: Vec<(Document, u64, String)>,
    /// On a split lattice: the children each other partition showed, per partition.
    #[serde(skip)]
    remote_seen: HashMap<u32, HashSet<DocKey>>,
}

impl CascadePlan {
    /// Documents and files that go.
    pub fn total(&self) -> usize {
        self.deleted.values().sum()
    }
}

/// Most documents and files one delete may remove (its cascade included).
pub const MAX_DELETE: usize = 100_000;
const SAMPLE: usize = 10;

impl HexDBEngine {
    /// Follow the parent links from `roots` (documents being deleted): the
    /// children that cascade, detach or block, recursively. `written` are
    /// documents the same commit writes (a child written and cascaded in one
    /// request is refused). Fails if the caller may not change a document the
    /// delete would reach, or if it would remove more than MAX_DELETE.
    ///
    /// On a split lattice children can be in any partition, so `net` asks every other
    /// partition for them too. Without it (a transaction's own delete, prepared in one
    /// partition), a linked delete there is refused.
    pub(crate) async fn plan_cascade(&self, roots: &[DocKey], written: &HashSet<DocKey>, net: Option<&dyn super::coordinator::Participants>) -> Result<CascadePlan> {
        let map = self.partition_map();
        let me = self.my_partition().unwrap_or(0);
        let others: Vec<u32> = if map.is_single() { Vec::new() } else { map.partitions.iter().map(|p| p.id).filter(|p| *p != me).collect() };
        if !map.is_single() && net.is_none() {
            if let Some(root) = roots.iter().find(|k| !self.child_links(&k.tessellation).is_empty()) {
                return Err(EngineError::Conflict(format!(
                    "cross_partition: documents in '{}' have linked children, which can be in any partition of a split lattice; deleting them isn't available yet. Nothing was written.",
                    root.tessellation
                ))
                .into());
            }
        }
        let mut plan = CascadePlan::default();
        let mut going: HashSet<DocKey> = roots.iter().cloned().collect();
        let mut detach: HashMap<DocKey, (Document, u64, String)> = HashMap::new();
        let mut blocked: Vec<DocKey> = Vec::new();
        let mut queue: VecDeque<DocKey> = roots.iter().cloned().collect();
        for key in roots {
            *plan.deleted.entry(key.tessellation.clone()).or_default() += 1;
            if plan.sample.len() < SAMPLE {
                plan.sample.push(format!("{}/{}", key.tessellation, key.id));
            }
        }
        let mut links: HashMap<String, Vec<ChildLink>> = HashMap::new();
        while let Some(parent) = queue.pop_front() {
            let children = links.entry(parent.tessellation.clone()).or_insert_with(|| self.child_links(&parent.tessellation)).clone();
            for link in children {
                let filter = Filter::parse(&json!({ link.field.as_str(): parent.id.to_string() }))?;
                if let (_, Some(listed)) = self.prepare_filter(&link.tessellation, &filter) {
                    plan.seen.extend(listed.candidates.iter().map(|id| DocKey::new(&link.tessellation, *id)));
                }
                // This partition's children, then every other partition's, with their versions.
                let mut found: Vec<(Document, Option<u64>)> = self.matching_documents(&link.tessellation, &filter).await?.into_iter().map(|d| (d, None)).collect();
                if let Some(net) = net {
                    for partition in &others {
                        let source = json!({ link.field.as_str(): parent.id.to_string() });
                        for (doc, seq) in net.matching(*partition, &link.tessellation, source, MAX_DELETE + 1).await? {
                            plan.remote_seen.entry(*partition).or_default().insert(DocKey::new(&link.tessellation, doc.id));
                            found.push((doc, Some(seq)));
                        }
                    }
                }
                for (child, known) in found {
                    let key = DocKey::new(&link.tessellation, child.id);
                    if going.contains(&key) {
                        continue;
                    }
                    match link.on_delete {
                        OnDelete::Restrict => blocked.push(key),
                        OnDelete::Cascade => {
                            if written.contains(&key) {
                                return Err(EngineError::Invalid(format!(
                                    "Document {} in '{}' is written in this request and deleted with its parent; do one or the other.",
                                    child.id, link.tessellation
                                ))
                                .into());
                            }
                            self.check_may_change(&link.tessellation, &child, "delete")?;
                            let seq = match known {
                                Some(seq) => seq,
                                None => self.read_latest(&key).await?.1,
                            };
                            going.insert(key.clone());
                            detach.remove(&key);
                            *plan.deleted.entry(link.tessellation.clone()).or_default() += 1;
                            if plan.sample.len() < SAMPLE {
                                plan.sample.push(format!("{}/{}", link.tessellation, child.id));
                            }
                            if plan.total() > MAX_DELETE {
                                return Err(EngineError::TooMany(format!(
                                    "The delete would remove more than {} documents and files (with what cascades from them); narrow it.",
                                    MAX_DELETE
                                ))
                                .into());
                            }
                            plan.deletes.push((key.clone(), seq));
                            queue.push_back(key);
                        }
                        OnDelete::Detach => {
                            if detach.contains_key(&key) {
                                continue;
                            }
                            self.check_may_change(&link.tessellation, &child, "change")?;
                            let seq = match known {
                                Some(seq) => seq,
                                None => self.read_latest(&key).await?.1,
                            };
                            detach.insert(key, (child, seq, link.field.clone()));
                        }
                    }
                }
            }
        }
        // A restricting child that goes anyway (matched, or cascaded another way) doesn't block.
        for key in blocked.into_iter().filter(|k| !going.contains(k)) {
            let entry = plan.blocked.entry(key.tessellation.clone()).or_insert_with(|| json!({ "count": 0, "ids": [] }));
            entry["count"] = json!(entry["count"].as_u64().unwrap_or(0) + 1);
            if let Some(ids) = entry["ids"].as_array_mut().filter(|ids| ids.len() < 5) {
                ids.push(json!(key.id.to_string()));
            }
        }
        for (key, (doc, seq, field)) in detach {
            if going.contains(&key) {
                continue;
            }
            *plan.detached.entry(key.tessellation.clone()).or_default() += 1;
            plan.detaches.push((doc, seq, field));
        }
        Ok(plan)
    }

    /// Refuse a cascade that reaches a document the caller may not change.
    fn check_may_change(&self, tess: &str, doc: &Document, what: &str) -> Result<()> {
        let Some(principal) = crate::access::caller() else { return Ok(()) };
        let files = self.tessellation_info(tess).is_some_and(|t| t.is_files());
        let permission = if files && what == "delete" { crate::auth::Permission::Delete } else { crate::auth::Permission::Write };
        let action = if files && what == "delete" { crate::auth::Action::Delete } else { crate::auth::Action::Write };
        if !principal.can(permission, tess) || !principal.scope(tess, action).allows(doc) {
            return Err(EngineError::Forbidden(format!(
                "This delete would also {} documents in '{}' (through parent links) that your role may not {}; nothing was deleted.",
                what, tess, what
            ))
            .into());
        }
        Ok(())
    }

    /// Inside a commit: add what cascades from the deletes in `items`, or
    /// refuse the commit if a restricting child would be left behind.
    async fn cascade_deletes(&self, items: &mut Vec<BatchItem>) -> Result<(Vec<Value>, HashSet<DocKey>)> {
        if cascade_planned() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let roots: Vec<DocKey> = items
            .iter()
            .filter(|i| matches!(i.op, WalOp::Delete { .. }) && self.tessellation_info(&i.key.tessellation).is_some_and(|t| t.is_user_data()))
            .map(|i| i.key.clone())
            .collect();
        if roots.is_empty() || !roots.iter().any(|k| !self.child_links(&k.tessellation).is_empty()) {
            return Ok((Vec::new(), HashSet::new()));
        }
        let written: HashSet<DocKey> = items.iter().filter(|i| matches!(i.op, WalOp::Put(_))).map(|i| i.key.clone()).collect();
        let mut plan = self.plan_cascade(&roots, &written, None).await?;
        if !plan.blocked.is_empty() {
            return Err(blocked_error(&plan).into());
        }
        let seen = std::mem::take(&mut plan.seen);
        let mut added = Vec::new();
        for (key, seq) in plan.deletes {
            let op = WalOp::Delete { tessellation: key.tessellation.clone(), id: key.id };
            added.push(BatchItem { key, op, expected_seq: Some(seq) });
        }
        let mut detached = Vec::new();
        for (mut doc, seq, field) in plan.detaches {
            let key = DocKey::new(&doc.tessellation, doc.id);
            let parent = doc.data_json().get(&field).cloned().unwrap_or(Value::Null);
            detached.push(json!({ "tessellation": doc.tessellation, "id": doc.id.to_string(), "field": field, "value": parent }));
            if let Some(existing) = items.iter_mut().find(|i| i.key == key) {
                // Written in this request too: set the link to null in that write.
                if let WalOp::Put(written) = &mut existing.op {
                    set_null(written, &field);
                }
                continue;
            }
            set_null(&mut doc, &field);
            added.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
        }
        self.run_before_triggers(&mut added).await?;
        items.extend(added);
        Ok((detached, seen))
    }
}

impl HexDBEngine {
    /// On a split lattice: the parents that `items` link to through enforced links and that
    /// are in another partition than the document naming them, read from their partitions
    /// with their versions, per partition. A write then runs as a two-phase transaction that
    /// holds them as reads, so none is deleted before it commits. Only new and changed links
    /// count, as on one partition. Refused (422) if a parent doesn't exist.
    pub(crate) async fn foreign_parents(&self, items: &[BatchItem], net: &dyn super::coordinator::Participants) -> Result<BTreeMap<u32, Vec<(DocKey, u64)>>> {
        let map = self.partition_map();
        let mut out: BTreeMap<u32, Vec<(DocKey, u64)>> = BTreeMap::new();
        if map.is_single() {
            return Ok(out);
        }
        let me = self.my_partition().unwrap_or(0);
        let mut wanted: Vec<(DocKey, String, String)> = Vec::new();
        for item in items {
            let WalOp::Put(doc) = &item.op else { continue };
            let enforced: Vec<(String, ParentLink)> = self.parent_links(&doc.tessellation).into_iter().filter(|(_, l)| l.enforce).collect();
            if enforced.is_empty() {
                continue;
            }
            let home = map.partition_of(&item.key.tessellation, item.key.id);
            let json = doc.data_json();
            let mut previous: Option<Option<Value>> = None;
            for (field, link) in enforced {
                let Some(id) = get_path(&json, &field).and_then(Value::as_str).and_then(|s| Ulid::from_string(s).ok()) else { continue };
                let parent = DocKey::new(&link.tessellation, id);
                if map.partition_of(&parent.tessellation, id) == home || items.iter().any(|i| i.key == parent) || wanted.iter().any(|(k, _, _)| *k == parent) {
                    continue;
                }
                // Unchanged links were checked when they were written.
                if previous.is_none() {
                    let before = if home == me {
                        self.read_latest(&item.key).await?.0
                    } else {
                        net.read(home, vec![item.key.clone()]).await?.pop().and_then(|(d, _)| d)
                    };
                    previous = Some(before.map(|d| d.data_json()));
                }
                if previous.as_ref().and_then(|p| p.as_ref()).and_then(|p| get_path(p, &field)).and_then(Value::as_str) == Some(id.to_string().as_str()) {
                    continue;
                }
                wanted.push((parent, field, doc.tessellation.clone()));
            }
        }
        let mut by_partition: BTreeMap<u32, Vec<(DocKey, String, String)>> = BTreeMap::new();
        for entry in wanted {
            by_partition.entry(map.partition_of(&entry.0.tessellation, entry.0.id)).or_default().push(entry);
        }
        for (partition, entries) in by_partition {
            let found = net.read(partition, entries.iter().map(|(k, _, _)| k.clone()).collect()).await?;
            for ((parent, field, tessellation), (doc, seq)) in entries.into_iter().zip(found) {
                if doc.is_none() {
                    return Err(EngineError::ParentMissing(format!(
                        "'{}' of this document in '{}' names {}, which doesn't exist (the link to '{}' is enforced).",
                        field, tessellation, parent.id, parent.tessellation
                    ))
                    .into());
                }
                out.entry(partition).or_default().push((parent, seq));
            }
        }
        Ok(out)
    }

    /// A write in this partition with enforced parents in others (`foreign`, from
    /// `foreign_parents`) or unique values reserved there (`reserved`): a two-phase
    /// transaction where this partition writes, each parent's partition holds its parents
    /// and each reservation's partition writes it, until the decision.
    pub(crate) async fn commit_with_foreign_parents(&self, items: Vec<BatchItem>, checks: &[(DocKey, u64)], foreign: BTreeMap<u32, Vec<(DocKey, u64)>>, reserved: super::unique::Reservations) -> Result<Option<u64>> {
        use super::coordinator::{LatticeParticipants, Part};
        let net = LatticeParticipants(self);
        let me = self.my_partition().unwrap_or(0);
        let first = items.first().map(|i| i.key.clone());
        let mut parts: BTreeMap<u32, Part> = BTreeMap::new();
        parts.insert(me, Part { items, reads: checks.to_vec(), cascade: None });
        for (partition, reads) in foreign {
            parts.entry(partition).or_insert_with(|| Part { items: Vec::new(), reads: Vec::new(), cascade: None }).reads.extend(reads);
        }
        reserved.add_to(&mut parts);
        let versions = with_parents_held(self.coordinate(me, parts, &net, None)).await?;
        Ok(versions.map(|v| first.and_then(|k| v.get(&k).copied()).unwrap_or(0)))
    }

    /// On a split lattice: whether `items` delete a user document whose tessellation has
    /// linked children (see `commit_linked_delete`).
    pub(crate) fn linked_delete(&self, items: &[BatchItem]) -> bool {
        !self.partition_map().is_single()
            && items.iter().any(|i| matches!(i.op, WalOp::Delete { .. }) && self.tessellation_info(&i.key.tessellation).is_some_and(|t| t.is_user_data()) && !self.child_links(&i.key.tessellation).is_empty())
    }

    /// On a split lattice, a delete of documents with linked children (design/partitioning-
    /// stage-3.md, step 5). The cascade is planned by asking every partition for children,
    /// and committed as one transaction across every partition, each of which:
    /// - checks under its commit lock that its link indexes list no child it wasn't shown
    ///   (`prepared_children_appeared`), voting no otherwise so the delete is planned again;
    /// - holds the deleted parents until the decision, so a write linking to one waits.
    ///
    /// All partitions write their part of the history under one batch ID.
    pub(crate) async fn commit_linked_delete(&self, items: Vec<BatchItem>, checks: &[(DocKey, u64)]) -> Result<Option<u64>> {
        use super::coordinator::{Cascade, LatticeParticipants, Part};
        let net = LatticeParticipants(self);
        let map = self.partition_map();
        let me = self.my_partition().unwrap_or(0);
        let mut ctx = context();
        ctx.batch.get_or_insert_with(Ulid::generate);
        if ctx.by.is_none() {
            ctx.by = Some(caller_login());
        }
        let expect = ctx.expect.take();

        let roots: Vec<DocKey> = items
            .iter()
            .filter(|i| matches!(i.op, WalOp::Delete { .. }) && self.tessellation_info(&i.key.tessellation).is_some_and(|t| t.is_user_data()))
            .map(|i| i.key.clone())
            .collect();
        let written: HashSet<DocKey> = items.iter().filter(|i| matches!(i.op, WalOp::Put(_))).map(|i| i.key.clone()).collect();
        let mut plan = self.plan_cascade(&roots, &written, Some(&net)).await?;
        if !plan.blocked.is_empty() {
            return Err(blocked_error(&plan).into());
        }
        if let Some(expect) = expect {
            check_expected(expect, plan.total())?;
        }
        let mut items = items;
        let mut added = Vec::new();
        for (key, seq) in std::mem::take(&mut plan.deletes) {
            let op = WalOp::Delete { tessellation: key.tessellation.clone(), id: key.id };
            added.push(BatchItem { key, op, expected_seq: Some(seq) });
        }
        for (mut doc, seq, field) in std::mem::take(&mut plan.detaches) {
            let key = DocKey::new(&doc.tessellation, doc.id);
            if let Some(existing) = items.iter_mut().find(|i| i.key == key) {
                if let WalOp::Put(written) = &mut existing.op {
                    set_null(written, &field);
                }
                continue;
            }
            set_null(&mut doc, &field);
            added.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
        }
        self.run_before_triggers(&mut added).await?;
        items.extend(added);

        // Every partition takes part: each holds the deleted parents that have children.
        let parents: Vec<DocKey> = items.iter().filter(|i| matches!(i.op, WalOp::Delete { .. }) && !self.child_links(&i.key.tessellation).is_empty()).map(|i| i.key.clone()).collect();
        let first = items.first().map(|i| i.key.clone());
        let mut parts: BTreeMap<u32, Part> = map
            .partitions
            .iter()
            .map(|p| (p.id, Part { items: Vec::new(), reads: Vec::new(), cascade: Some(Cascade { parents: parents.clone(), seen: Vec::new() }) }))
            .collect();
        let part = |parts: &mut BTreeMap<u32, Part>, key: &DocKey| -> u32 {
            let partition = map.partition_of(&key.tessellation, key.id);
            parts.entry(partition).or_insert_with(|| Part { items: Vec::new(), reads: Vec::new(), cascade: Some(Cascade { parents: parents.clone(), seen: Vec::new() }) });
            partition
        };
        for item in items {
            let partition = part(&mut parts, &item.key);
            parts.get_mut(&partition).unwrap().items.push(item);
        }
        for (key, seq) in checks {
            let partition = part(&mut parts, key);
            parts.get_mut(&partition).unwrap().reads.push((key.clone(), *seq));
        }
        // The children each partition showed: its own check compares its indexes with these.
        let mut shown = std::mem::take(&mut plan.remote_seen);
        shown.entry(me).or_default().extend(std::mem::take(&mut plan.seen));
        for (partition, keys) in shown {
            if let Some(cascade) = parts.get_mut(&partition).and_then(|p| p.cascade.as_mut()) {
                cascade.seen.extend(keys);
            }
        }
        let versions = with_delete_context(ctx, self.coordinate(me, parts, &net, None)).await?;
        Ok(versions.map(|v| first.and_then(|k| v.get(&k).copied()).unwrap_or(0)))
    }

    /// Under the commit lock, for the prepared record of a linked delete: true if this
    /// partition's link indexes list a child of a deleted parent that the coordinator
    /// wasn't shown (written since it planned). The partition then votes no, and the
    /// delete is planned again with it.
    pub(crate) fn prepared_children_appeared(&self, items: &[BatchItem]) -> bool {
        for item in items.iter().filter(|i| i.key.tessellation == super::prepared::TX_PREPARED_TESSELLATION) {
            let WalOp::Put(doc) = &item.op else { continue };
            let Ok(record) = super::prepared::PreparedRecord::from_document(doc) else { continue };
            if record.parents.is_empty() {
                continue;
            }
            let mut deletes: Vec<BatchItem> = record
                .parents
                .iter()
                .map(|(t, id)| BatchItem { key: DocKey::new(t, *id), op: WalOp::Delete { tessellation: t.clone(), id: *id }, expected_seq: None })
                .collect();
            deletes.extend(record.batch());
            let seen: HashSet<DocKey> = record.seen.iter().map(|(t, id)| DocKey::new(t, *id)).collect();
            if self.children_appeared(&deletes, &seen) {
                return true;
            }
        }
        false
    }
}

/// How a delete by filter runs.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct DeleteOptions {
    /// Required with a missing or empty filter: yes, every document.
    #[serde(default)]
    pub all: bool,
    /// Only say what would go.
    #[serde(default)]
    pub dry_run: bool,
    /// Refuse unless exactly this many documents and files would go (the
    /// cascade included), so a preview-then-delete can't remove more than it showed.
    #[serde(default)]
    pub expect: Option<usize>,
}

/// What a delete by filter did, or would do.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteSummary {
    /// The delete batch, to restore it (none for a dry run or when nothing matched).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    pub dry_run: bool,
    /// Documents the filter matched.
    pub matched: usize,
    /// Documents and files that go, per tessellation (matches and cascade).
    pub deleted: BTreeMap<String, usize>,
    /// Documents and files that go, in total.
    pub total: usize,
    pub detached: BTreeMap<String, usize>,
    /// Dry runs: restricting children that would refuse the delete.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked: BTreeMap<String, Value>,
    /// Dry runs: a few of the documents that would go.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<String>,
}

/// The guardrail for writes by filter: no filter means nothing, unless the
/// caller says `all`.
pub fn require_filter(filter: &Value, all: bool, what: &str, tess: &str) -> Result<()> {
    let empty = match filter {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    if empty && !all {
        return Err(EngineError::FilterRequired(format!(
            "This {} has no filter, so it would apply to every document in '{}'. Add a filter, or send \"all\": true if that's what you mean.",
            what, tess
        ))
        .into());
    }
    Ok(())
}

/// A filter as the delete history keeps it: values tested against sealed or
/// tokenized fields are replaced, so the history doesn't hold them.
fn redact_filter(filter: &Value, hidden: &[String]) -> Value {
    match filter {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    // Operators ($and, $or, ...; also written _and) hold more conditions.
                    let operator = k.starts_with('$') || (k.starts_with('_') && !hidden.contains(k));
                    let value = if operator {
                        redact_filter(v, hidden)
                    } else if hidden.iter().any(|h| h == k || h.starts_with(&format!("{}.", k)) || k.starts_with(&format!("{}.", h))) {
                        json!("[redacted]")
                    } else {
                        v.clone()
                    };
                    (k.clone(), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| redact_filter(v, hidden)).collect()),
        other => other.clone(),
    }
}

impl HexDBEngine {
    /// Delete every document of `tess` matching `filter`, and what cascades
    /// from them, as one atomic commit and one delete batch (see the module
    /// comment). Needs a filter, or `options.all`.
    pub async fn delete_where(&self, tess: &str, filter: &Value, options: DeleteOptions, idem: Option<super::writes::IdempotencyKey>) -> Result<super::writes::Outcome<DeleteSummary>> {
        crate::catalog::validate_tessellation_name(tess).map_err(|e| EngineError::Invalid(e.to_string()))?;
        require_filter(filter, options.all, "delete", tess)?;
        let parsed = Filter::parse(if filter.is_null() { &Value::Null } else { filter })?;
        let mut hidden = self.sealed_paths(tess);
        hidden.extend(self.tokenized_fields(tess).into_iter().map(|(path, _)| path));
        let context = DeleteContext { kind: "filter".into(), filter: Some(redact_filter(filter, &hidden)), batch: Some(Ulid::generate()), expect: options.expect, by: None };
        if options.dry_run {
            let (roots, matched) = self.delete_roots(tess, &parsed).await?;
            let plan = self.plan_cascade(&roots.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(), &HashSet::new(), Some(&super::coordinator::LatticeParticipants(self))).await?;
            return Ok(super::writes::Outcome { value: summary(None, true, matched, plan, true), replayed: false });
        }
        let batch = context.batch.map(|b| b.to_string());
        let parsed = &parsed;
        let run = self.run_write(idem, move || {
            let batch = batch.clone();
            Box::pin(async move { self.plan_delete_where(tess, parsed, options, batch).await })
        });
        with_delete_context(context, run).await
    }

    /// Delete the files in a folder of a files tessellation (`recursive`: and
    /// in every folder below it), as a delete by filter on their path. The
    /// root folder needs `options.all`, as an empty filter would.
    pub async fn delete_folder(&self, tess: &str, folder: &str, recursive: bool, options: DeleteOptions, idem: Option<super::writes::IdempotencyKey>) -> Result<super::writes::Outcome<DeleteSummary>> {
        if !self.tessellation_info(tess).is_some_and(|t| t.is_files()) {
            return Err(EngineError::Invalid(format!("'{}' isn't a files tessellation.", tess)).into());
        }
        let folder = crate::files::normalize_path(folder)?;
        if folder == "/" && recursive && !options.all {
            return Err(EngineError::FilterRequired(format!(
                "Deleting the root folder recursively deletes every file in '{}'. Send all=true if that's what you mean.",
                tess
            ))
            .into());
        }
        let filter = if recursive { json!({ "path": { "$startsWith": folder } }) } else { json!({ "path": folder }) };
        let context = DeleteContext { kind: "folder".into(), filter: Some(json!({ "folder": folder, "recursive": recursive })), batch: Some(Ulid::generate()), expect: options.expect, by: None };
        let summary_filter = Filter::parse(&filter)?;
        if options.dry_run {
            let (roots, matched) = self.delete_roots(tess, &summary_filter).await?;
            let plan = self.plan_cascade(&roots.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(), &HashSet::new(), Some(&super::coordinator::LatticeParticipants(self))).await?;
            return Ok(super::writes::Outcome { value: summary(None, true, matched, plan, true), replayed: false });
        }
        let batch = context.batch.map(|b| b.to_string());
        let parsed = &summary_filter;
        let run = self.run_write(idem, move || {
            let batch = batch.clone();
            Box::pin(async move { self.plan_delete_where(tess, parsed, options, batch).await })
        });
        with_delete_context(context, run).await
    }

    /// Plan a delete by filter: the matches as deletes (the commit adds the cascade).
    async fn plan_delete_where(&self, tess: &str, filter: &Filter, options: DeleteOptions, batch: Option<String>) -> Result<(Vec<BatchItem>, DeleteSummary)> {
        let (roots, matched) = self.delete_roots(tess, filter).await?;
        let keys: Vec<DocKey> = roots.iter().map(|(k, _)| k.clone()).collect();
        let plan = self.plan_cascade(&keys, &HashSet::new(), Some(&super::coordinator::LatticeParticipants(self))).await?;
        if !plan.blocked.is_empty() {
            return Err(blocked_error(&plan).into());
        }
        if let Some(expect) = options.expect {
            check_expected(expect, plan.total())?;
        }
        let mut items: Vec<BatchItem> = roots
            .into_iter()
            .map(|(key, seq)| {
                let op = WalOp::Delete { tessellation: key.tessellation.clone(), id: key.id };
                BatchItem { key, op, expected_seq: Some(seq) }
            })
            .collect();
        self.run_before_triggers(&mut items).await?;
        let batch = if items.is_empty() { None } else { batch };
        Ok((items, summary(batch, false, matched, plan, false)))
    }

    /// The documents of `tess` a delete by `filter` removes directly (those
    /// the caller can see and change), with their versions, and how many matched.
    async fn delete_roots(&self, tess: &str, filter: &Filter) -> Result<(Vec<(DocKey, u64)>, usize)> {
        let files = self.tessellation_info(tess).is_some_and(|t| t.is_files());
        let read = self.caller_scope(tess, crate::auth::Action::Read);
        let write = self.caller_scope(tess, if files { crate::auth::Action::Delete } else { crate::auth::Action::Write });
        if !read.is_full() || !write.is_full() {
            self.check_scope_fields(tess, &read, filter, &[])?;
        }
        // Only documents the caller can see and change.
        let narrowed = read.narrow(&write.narrow(filter));
        let mut roots = Vec::new();
        for doc in self.matching_documents(tess, &narrowed).await? {
            let key = DocKey::new(tess, doc.id);
            let (_, seq) = self.read_latest(&key).await?;
            roots.push((key, seq));
            if roots.len() > MAX_DELETE {
                return Err(EngineError::TooMany(format!("The filter matches more than {} documents; narrow it.", MAX_DELETE)).into());
            }
        }
        let matched = roots.len();
        Ok((roots, matched))
    }
}

fn check_expected(expect: usize, total: usize) -> Result<()> {
    if expect != total {
        return Err(EngineError::CountChanged(format!(
            "The delete would remove {} documents and files, not the {} expected (the data changed since it was previewed); nothing was deleted. Preview it again.",
            total, expect
        ))
        .into());
    }
    Ok(())
}

fn summary(batch: Option<String>, dry_run: bool, matched: usize, plan: CascadePlan, preview: bool) -> DeleteSummary {
    let total = plan.total();
    DeleteSummary {
        batch,
        dry_run,
        matched,
        total,
        deleted: plan.deleted,
        detached: plan.detached,
        blocked: if preview { plan.blocked } else { BTreeMap::new() },
        sample: if preview { plan.sample } else { Vec::new() },
    }
}

/// The filter a `GET /deletes` query makes (its limit and offset aside).
fn deletes_filter(query: &DeletesQuery) -> Result<Filter> {
    let mut conditions = Map::new();
    if let Some(by) = query.by.as_deref().filter(|s| !s.is_empty()) {
        conditions.insert("by".into(), json!(by));
    }
    if let Some(kind) = query.kind.as_deref().filter(|s| !s.is_empty()) {
        conditions.insert("kind".into(), json!(kind));
    }
    if let Some(tess) = query.tessellation.as_deref().filter(|s| !s.is_empty()) {
        conditions.insert(format!("counts.{}", tess), json!({ "$exists": true }));
    }
    let mut time = Map::new();
    if let Some(since) = query.since {
        time.insert("$gte".into(), json!(since));
    }
    if let Some(until) = query.until {
        time.insert("$lt".into(), json!(until));
    }
    if !time.is_empty() {
        conditions.insert("time".into(), Value::Object(time));
    }
    Filter::parse(&Value::Object(conditions))
}

/// Merge a partition's record of a batch into another's: counts, restored counts and
/// purged sums, files and detached links together, the earliest time.
fn merge_record(into: &mut Value, other: &Value) {
    for field in ["counts", "restored"] {
        let Some(theirs) = other.get(field).and_then(Value::as_object) else { continue };
        if !into.get(field).is_some_and(Value::is_object) {
            into[field] = json!({});
        }
        if let Some(mine) = into[field].as_object_mut() {
            for (key, n) in theirs {
                let sum = mine.get(key).and_then(Value::as_u64).unwrap_or(0) + n.as_u64().unwrap_or(0);
                mine.insert(key.clone(), json!(sum));
            }
        }
    }
    for field in ["files", "detached"] {
        let theirs = other.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
        if theirs.is_empty() {
            continue;
        }
        if !into.get(field).is_some_and(Value::is_array) {
            into[field] = json!([]);
        }
        if let Some(mine) = into[field].as_array_mut() {
            mine.extend(theirs);
        }
    }
    if let Some(n) = other.get("purged").and_then(Value::as_u64) {
        into["purged"] = json!(into.get("purged").and_then(Value::as_u64).unwrap_or(0) + n);
    }
    for field in ["restored_at", "restored_by", "purged_at", "purged_by"] {
        if into.get(field).is_none_or(Value::is_null) {
            if let Some(value) = other.get(field).filter(|v| !v.is_null()) {
                into[field] = value.clone();
            }
        }
    }
    if other.get("trashed") == Some(&json!(false)) {
        into["trashed"] = json!(false);
    }
    if let (Some(mine), Some(theirs)) = (into.get("time").and_then(Value::as_i64), other.get("time").and_then(Value::as_i64)) {
        into["time"] = json!(mine.min(theirs));
    }
}

/// What one partition would write to restore or purge a delete batch: its items, the
/// documents the caller's role must be allowed (true for files), and its part of the summary.
pub(crate) struct HistoryPlan {
    pub items: Vec<BatchItem>,
    pub checks: Vec<(Document, bool)>,
    pub summary: RestoreSummary,
    pub purged: usize,
}

/// A question about the delete history to one partition (see `HexDBEngine::answer_history`).
/// Each partition keeps the history of what it deleted; a batch across partitions has a
/// record in each.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum HistoryCall {
    /// (batch ID, time) of every batch matching the query, its limit and offset aside.
    List { query: DeletesQuery },
    /// The records of these batches, those this partition has.
    Records { batches: Vec<String> },
    /// The documents of a batch still in this partition's trash.
    Trash { batch: String },
    /// What restoring (or purging) a batch would write here, for `by`.
    Plan { batch: String, by: String, purge: bool },
}

#[derive(Serialize, Deserialize)]
struct PlanWire {
    items: Vec<super::prepared::PreparedItem>,
    checks: Vec<(Document, bool)>,
    summary: RestoreSummary,
    purged: usize,
}

impl HexDBEngine {
    /// Answer a question about this partition's delete history.
    pub(crate) async fn answer_history(&self, call: HistoryCall) -> Result<Value> {
        Ok(match call {
            HistoryCall::List { query } => {
                if !self.tessellation_exists(DELETES_TESSELLATION) {
                    return Ok(json!([]));
                }
                let found = self.matching_documents(DELETES_TESSELLATION, &deletes_filter(&query)?).await?;
                json!(found.iter().map(|d| (d.id.to_string(), d.data_json()["time"].as_i64().unwrap_or(0))).collect::<Vec<_>>())
            }
            HistoryCall::Records { batches } => {
                let mut out = Vec::new();
                for batch in &batches {
                    if let Some(record) = self.local_delete_batch(batch).await? {
                        out.push(batch_json(&record));
                    }
                }
                json!(out)
            }
            HistoryCall::Trash { batch } => json!(self.trashed_in_batch(&batch).await?.iter().filter_map(Self::trashed_document).collect::<Vec<_>>()),
            HistoryCall::Plan { batch, by, purge } => {
                let plan = if purge { self.plan_purge(&batch, &by).await? } else { self.plan_restore(&batch, &by).await? };
                match plan {
                    None => Value::Null,
                    Some(plan) => serde_json::to_value(PlanWire {
                        items: plan.items.iter().map(super::prepared::PreparedItem::from_batch).collect::<Result<_>>()?,
                        checks: plan.checks,
                        summary: plan.summary,
                        purged: plan.purged,
                    })?,
                }
            }
        })
    }

    /// Ask every partition (this hex's own directly) about the delete history.
    async fn ask_history(&self, call: impl Fn() -> HistoryCall) -> Result<Vec<(u32, Value)>> {
        let net = super::coordinator::LatticeParticipants(self);
        let partitions: Vec<u32> = self.partition_map().partitions.iter().map(|p| p.id).collect();
        let answers = futures::future::try_join_all(partitions.iter().map(|p| net.history(*p, call()))).await?;
        Ok(partitions.into_iter().zip(answers).collect())
    }

    /// `delete_batches` on a split lattice: every partition's matching batch IDs, ordered
    /// and paged here, then the page's records merged from every partition.
    async fn delete_batches_across(&self, query: &DeletesQuery) -> Result<(Vec<Value>, usize)> {
        let mut times: HashMap<String, i64> = HashMap::new();
        for (_, answer) in self.ask_history(|| HistoryCall::List { query: query.clone() }).await? {
            for (id, time) in serde_json::from_value::<Vec<(String, i64)>>(answer)? {
                let earliest = times.entry(id).or_insert(time);
                *earliest = (*earliest).min(time);
            }
        }
        let total = times.len();
        let mut ordered: Vec<(String, i64)> = times.into_iter().collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let page: Vec<String> = ordered.into_iter().skip(query.offset.unwrap_or(0)).take(query.limit.unwrap_or(100).clamp(1, 1000)).map(|(id, _)| id).collect();
        let mut records = self.batch_records(&page).await?;
        Ok((page.iter().filter_map(|id| records.remove(id)).collect(), total))
    }

    /// The records of `batches` (canonical IDs) from every partition, merged per batch.
    async fn batch_records(&self, batches: &[String]) -> Result<HashMap<String, Value>> {
        let mut out: HashMap<String, Value> = HashMap::new();
        if batches.is_empty() {
            return Ok(out);
        }
        for (_, answer) in self.ask_history(|| HistoryCall::Records { batches: batches.to_vec() }).await? {
            for record in serde_json::from_value::<Vec<Value>>(answer)? {
                let Some(id) = record["batch"].as_str().map(str::to_string) else { continue };
                match out.get_mut(&id) {
                    Some(into) => merge_record(into, &record),
                    None => {
                        out.insert(id, record);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The documents of a batch still in the trash, from every partition.
    pub async fn trashed_documents(&self, batch: &str) -> Result<Vec<Document>> {
        if self.partition_map().is_single() {
            return Ok(self.trashed_in_batch(batch).await?.iter().filter_map(Self::trashed_document).collect());
        }
        let mut out = Vec::new();
        for (_, answer) in self.ask_history(|| HistoryCall::Trash { batch: batch.to_string() }).await? {
            out.extend(serde_json::from_value::<Vec<Document>>(answer)?);
        }
        Ok(out)
    }

    /// Each partition's plan to restore or purge a batch, from those with a record of it.
    async fn history_plans(&self, batch: &str, by: &str, purge: bool) -> Result<BTreeMap<u32, HistoryPlan>> {
        let mut plans = BTreeMap::new();
        if self.partition_map().is_single() {
            let plan = if purge { self.plan_purge(batch, by).await? } else { self.plan_restore(batch, by).await? };
            plans.extend(plan.map(|p| (self.my_partition().unwrap_or(0), p)));
        } else {
            for (partition, answer) in self.ask_history(|| HistoryCall::Plan { batch: batch.to_string(), by: by.to_string(), purge }).await? {
                if answer.is_null() {
                    continue;
                }
                let wire: PlanWire = serde_json::from_value(answer)?;
                let items = wire.items.iter().map(super::prepared::PreparedItem::to_batch).collect();
                plans.insert(partition, HistoryPlan { items, checks: wire.checks, summary: wire.summary, purged: wire.purged });
            }
        }
        if plans.is_empty() {
            return Err(EngineError::NotFound(format!("There's no delete batch {}.", batch)).into());
        }
        Ok(plans)
    }

    /// Commit the plans of a restore or purge: one commit on one partition; on a split
    /// lattice one two-phase commit, which also holds enforced parents in partitions the
    /// batch doesn't restore in. Ok(false) if a document changed since it was planned.
    async fn commit_plans(&self, plans: BTreeMap<u32, HistoryPlan>) -> Result<bool> {
        use super::coordinator::{LatticeParticipants, Part};
        if self.partition_map().is_single() {
            return self.commit(plans.into_values().flat_map(|p| p.items).collect()).await;
        }
        let net = LatticeParticipants(self);
        let all: Vec<BatchItem> = plans.values().flat_map(|p| p.items.iter().cloned()).collect();
        let foreign = self.foreign_parents(&all, &net).await?;
        let reserved = self.unique_reservations(&all, &net).await?;
        let mut parts: BTreeMap<u32, Part> = plans.into_iter().map(|(partition, plan)| (partition, Part { items: plan.items, reads: Vec::new(), cascade: None })).collect();
        for (partition, reads) in foreign {
            parts.entry(partition).or_insert_with(|| Part { items: Vec::new(), reads: Vec::new(), cascade: None }).reads.extend(reads);
        }
        reserved.add_to(&mut parts);
        let me = self.my_partition().unwrap_or(0);
        Ok(with_parents_held(self.coordinate(me, parts, &net, None)).await?.is_some())
    }
}

/// Filters for `GET /deletes`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeletesQuery {
    /// Who deleted.
    pub by: Option<String>,
    /// Batches that deleted from this tessellation.
    pub tessellation: Option<String>,
    /// delete, filter, transaction, folder.
    pub kind: Option<String>,
    /// Epoch milliseconds, inclusive.
    pub since: Option<i64>,
    /// Epoch milliseconds, exclusive.
    pub until: Option<i64>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// A history record as the API shows it: its fields plus `batch`.
pub fn batch_json(record: &Document) -> Value {
    let mut map = match record.data_json() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    map.insert("batch".into(), json!(record.id.to_string()));
    Value::Object(map)
}

impl HexDBEngine {
    /// Delete batches, newest first, and how many match. On a split lattice, each batch is
    /// merged from every partition it deleted in.
    pub async fn delete_batches(&self, query: &DeletesQuery) -> Result<(Vec<Value>, usize)> {
        if !self.partition_map().is_single() {
            return self.delete_batches_across(query).await;
        }
        if !self.tessellation_exists(DELETES_TESSELLATION) {
            return Ok((Vec::new(), 0));
        }
        let page = self
            .query_documents(
                DELETES_TESSELLATION,
                &super::DocumentQuery {
                    filter: deletes_filter(query)?,
                    sort: vec![crate::filter::SortKey { field: "time".into(), descending: true }],
                    offset: query.offset.unwrap_or(0),
                    limit: query.limit.unwrap_or(100).clamp(1, 1000),
                    after: None,
                    with_total: true,
                },
            )
            .await?;
        Ok((page.documents.iter().map(batch_json).collect(), page.total.unwrap_or(0)))
    }

    /// Delete everything a batch still has in the trash, for good (its
    /// documents, and its files in the files trash). Returns how many.
    pub async fn purge_batch(&self, batch: &str) -> Result<usize> {
        self.ensure_writable()?;
        let by = caller_login();
        for _ in 0..super::MAX_WRITE_RETRIES {
            let plans = self.history_plans(batch, &by, true).await?;
            let mut purged = 0;
            for plan in plans.values() {
                for (doc, _) in &plan.checks {
                    if !self.caller_scope(&doc.tessellation, crate::auth::Action::Write).allows(doc) {
                        return Err(EngineError::Forbidden(format!("Your role may not purge documents of '{}'.", doc.tessellation)).into());
                    }
                }
                purged += plan.purged;
            }
            if crate::files::as_internal(self.commit_plans(plans)).await? {
                return Ok(purged);
            }
        }
        Err(EngineError::Conflict("The trash is being changed concurrently; try again.".into()).into())
    }

    /// What purging a batch would write in this partition: its trash entries and trashed
    /// files deleted, its record marked purged by `by`. None if this partition has no
    /// record of it.
    pub(crate) async fn plan_purge(&self, batch: &str, by: &str) -> Result<Option<HistoryPlan>> {
        let Ok(id) = Ulid::from_string(batch) else { return Ok(None) };
        if !self.tessellation_exists(DELETES_TESSELLATION) {
            return Ok(None);
        }
        let (Some(record), record_seq) = self.read_latest(&DocKey::new(DELETES_TESSELLATION, id)).await? else { return Ok(None) };
        let fields = record.data_json();
        let mut items = Vec::new();
        let mut checks = Vec::new();
        for entry in self.trashed_in_batch(batch).await? {
            let (_, seq) = self.read_latest(&DocKey::new(TRASH_TESSELLATION, entry.id)).await?;
            if let Some(doc) = Self::trashed_document(&entry) {
                checks.push((doc, false));
            }
            items.push(BatchItem { key: DocKey::new(TRASH_TESSELLATION, entry.id), op: WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: entry.id }, expected_seq: Some(seq) });
        }
        if self.tessellation_exists(crate::files::TRASH_TESSELLATION) {
            for file in fields["files"].as_array().cloned().unwrap_or_default() {
                let Some(file_id) = file["id"].as_str().and_then(|id| Ulid::from_string(id).ok()) else { continue };
                let key = DocKey::new(crate::files::TRASH_TESSELLATION, file_id);
                let (Some(trashed), seq) = self.read_latest(&key).await? else { continue };
                if trashed.data_json().get("from") != file.get("tessellation") {
                    continue;
                }
                items.push(BatchItem { key, op: WalOp::Delete { tessellation: crate::files::TRASH_TESSELLATION.into(), id: file_id }, expected_seq: Some(seq) });
            }
        }
        let purged = items.len();
        let mut map = match fields {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        map.insert("purged_at".into(), json!(now_text()));
        map.insert("purged_by".into(), json!(by));
        map.insert("purged".into(), json!(purged));
        let updated = Document { id, tessellation: DELETES_TESSELLATION.into(), data: infer_fields_from_json(&Value::Object(map)), ttl: record.ttl };
        items.push(BatchItem { key: DocKey::new(DELETES_TESSELLATION, id), op: WalOp::Put(updated), expected_seq: Some(record_seq) });
        Ok(Some(HistoryPlan { items, checks, summary: RestoreSummary::default(), purged }))
    }

    /// The newest deleted version of document `id` of `tess`, from the trash
    /// (for judging a delete against a reader's row filter). None if it isn't there.
    pub async fn deleted_version(&self, tess: &str, id: &str) -> Option<Document> {
        if !self.tessellation_exists(TRASH_TESSELLATION) {
            return None;
        }
        // Lattices whose trash predates this lookup get its index now.
        let index = IndexDef { fields: vec!["doc_id".into()], ..Default::default() };
        if let Err(e) = self.ensure_internal_index(TRASH_TESSELLATION, index).await {
            warn!("⚠️ Couldn't index the trash by document: {:#}", e);
        }
        let filter = Filter::parse(&json!({ "doc_id": id, "from": tess })).ok()?;
        let entries = self.matching_documents(TRASH_TESSELLATION, &filter).await.ok()?;
        entries.last().and_then(Self::trashed_document)
    }

    /// The trash entries of documents deleted from `tess`.
    async fn trash_entries_of(&self, tess: &str, doc_id: Option<&str>) -> Result<Vec<Document>> {
        if !self.tessellation_exists(TRASH_TESSELLATION) {
            return Ok(Vec::new());
        }
        let mut filter = json!({ "from": tess });
        if let Some(id) = doc_id {
            filter["doc_id"] = json!(id);
        }
        self.matching_documents(TRASH_TESSELLATION, &Filter::parse(&filter)?).await
    }

    /// Documents deleted from `tess` that the caller can see, newest first:
    /// each as it was, with `_deleted: {batch, at, by}`.
    pub async fn list_document_trash(&self, tess: &str) -> Result<Vec<Value>> {
        let read = self.caller_scope(tess, crate::auth::Action::Read);
        let mut out = Vec::new();
        for entry in self.trash_entries_of(tess, None).await?.into_iter().rev() {
            let Some(doc) = Self::trashed_document(&entry) else { continue };
            if !read.allows(&doc) {
                continue;
            }
            let meta = entry.data_json();
            let mut json = read.mask(doc).to_api_json();
            json["_deleted"] = json!({ "batch": meta["batch"], "at": meta["deleted_at"], "by": meta["deleted_by"] });
            out.push(json);
        }
        Ok(out)
    }

    /// The newest trash entry of document `id` of `tess` the caller may `action`.
    async fn trashed_entry(&self, tess: &str, id: &str, action: crate::auth::Action) -> Result<(Document, Document, u64)> {
        let missing = || EngineError::NotFound(format!("Document {} is not in the trash of '{}'.", id, tess));
        let entry = self.trash_entries_of(tess, Some(id)).await?.pop().ok_or_else(missing)?;
        let doc = Self::trashed_document(&entry).ok_or_else(missing)?;
        if !self.caller_scope(tess, crate::auth::Action::Read).allows(&doc) {
            return Err(missing().into());
        }
        if !self.caller_scope(tess, action).allows(&doc) {
            return Err(EngineError::Forbidden(format!("Your role may not {} this document in '{}'.", action.name(), tess)).into());
        }
        let (_, seq) = self.read_latest(&DocKey::new(TRASH_TESSELLATION, entry.id)).await?;
        Ok((entry, doc, seq))
    }

    /// Put one deleted document back (not the rest of its batch).
    pub async fn restore_document(&self, tess: &str, id: &str) -> Result<Document> {
        self.ensure_writable()?;
        let (entry, doc, entry_seq) = self.trashed_entry(tess, id, crate::auth::Action::Write).await?;
        let key = DocKey::new(tess, doc.id);
        let (current, seq) = self.read_latest(&key).await?;
        if current.is_some() {
            return Err(EngineError::Conflict(format!("Document {} exists in '{}' again; delete it first to restore the deleted one.", id, tess)).into());
        }
        let items = vec![
            BatchItem { key: DocKey::new(TRASH_TESSELLATION, entry.id), op: WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: entry.id }, expected_seq: Some(entry_seq) },
            BatchItem { key, op: WalOp::Put(doc.clone()), expected_seq: Some(seq) },
        ];
        if !RESTORING.scope((), self.commit(items)).await? {
            return Err(EngineError::Conflict("The document changed while being restored; try again.".into()).into());
        }
        Ok(self.caller_scope(tess, crate::auth::Action::Read).mask(doc))
    }

    /// Delete one document's trash entry for good. False if it isn't in the trash.
    pub async fn purge_document(&self, tess: &str, id: &str) -> Result<bool> {
        self.ensure_writable()?;
        let (entry, _, seq) = match self.trashed_entry(tess, id, crate::auth::Action::Write).await {
            Ok(found) => found,
            Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::NotFound(_))) => return Ok(false),
            Err(e) => return Err(e),
        };
        let op = WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: entry.id };
        self.commit(vec![BatchItem { key: DocKey::new(TRASH_TESSELLATION, entry.id), op, expected_seq: Some(seq) }]).await
    }

    /// Delete every document of `tess`'s trash for good. Returns how many.
    pub async fn empty_document_trash(&self, tess: &str) -> Result<usize> {
        self.ensure_writable()?;
        let items: Vec<BatchItem> = self
            .trash_entries_of(tess, None)
            .await?
            .into_iter()
            .map(|e| BatchItem { key: DocKey::new(TRASH_TESSELLATION, e.id), op: WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: e.id }, expected_seq: None })
            .collect();
        for chunk in items.chunks(1000) {
            self.commit(chunk.to_vec()).await?;
        }
        Ok(items.len())
    }
}

impl HexDBEngine {
    /// Inside a commit, before the lock: the parents that enforced links in
    /// `items` name, with the versions to check again under the lock. A write
    /// naming a parent that doesn't exist (or that this commit deletes) is
    /// refused. Only new documents and changed links are checked, so a child
    /// written before its link was enforced can still be edited.
    pub(crate) async fn parent_checks(&self, items: &[BatchItem]) -> Result<Vec<(DocKey, u64)>> {
        let mut links: HashMap<String, Vec<(String, ParentLink)>> = HashMap::new();
        let mut checks = Vec::new();
        for item in items {
            let WalOp::Put(doc) = &item.op else { continue };
            let enforced = links
                .entry(doc.tessellation.clone())
                .or_insert_with(|| self.parent_links(&doc.tessellation).into_iter().filter(|(_, l)| l.enforce).collect());
            if enforced.is_empty() {
                continue;
            }
            let json = doc.data_json();
            let mut previous: Option<Option<Value>> = None;
            for (field, link) in enforced.iter() {
                let value = match get_path(&json, field) {
                    None | Some(Value::Null) => continue,
                    Some(value) => value,
                };
                // Unchanged links were checked when they were written.
                if previous.is_none() {
                    previous = Some(self.read_latest(&item.key).await?.0.map(|d| d.data_json()));
                }
                if previous.as_ref().and_then(|p| p.as_ref()).and_then(|p| get_path(p, field)) == Some(value) {
                    continue;
                }
                let missing = |why: &str| -> anyhow::Error {
                    EngineError::ParentMissing(format!(
                        "'{}' of this document in '{}' {} (the link to '{}' is enforced).",
                        field, doc.tessellation, why, link.tessellation
                    ))
                    .into()
                };
                let Some(id) = value.as_str().and_then(|s| Ulid::from_string(s).ok()) else {
                    return Err(missing(&format!("is {}, not a document ID", value)));
                };
                let parent = DocKey::new(&link.tessellation, id);
                match items.iter().find(|i| i.key == parent).map(|i| &i.op) {
                    Some(WalOp::Put(_)) => continue,
                    Some(WalOp::Delete { .. }) => return Err(missing(&format!("names {}, which this request deletes", id))),
                    _ => {}
                }
                if !self.tessellation_exists(&link.tessellation) {
                    return Err(missing(&format!("names {}, but '{}' doesn't exist", id, link.tessellation)));
                }
                // A parent in another partition is checked and held there, by the coordinator of
                // a two-phase write (see `foreign_parents`); outside one it can't be.
                let map = self.partition_map();
                if !map.is_single() && Some(map.partition_of(&link.tessellation, id)) != self.my_partition() {
                    if parents_held() {
                        continue;
                    }
                    return Err(EngineError::Conflict(format!(
                        "cross_partition: '{}' names {}, which is in partition {}; an enforced link to another partition isn't available yet. Nothing was written.",
                        field,
                        id,
                        map.partition_of(&link.tessellation, id)
                    ))
                    .into());
                }
                let (found, seq) = self.read_latest(&parent).await?;
                if found.is_none() {
                    return Err(missing(&format!("names {}, which doesn't exist", id)));
                }
                checks.push((parent, seq));
            }
        }
        Ok(checks)
    }

    /// Under the commit lock: true if a parent this commit deletes has a child
    /// (found through its link's index) that the commit neither deletes nor
    /// detaches: one written after the cascade was planned. The commit is then
    /// planned again, so its cascade includes it. Indexes change under the
    /// same lock, so every committed child is seen.
    pub(crate) fn children_appeared(&self, items: &[BatchItem], seen: &HashSet<DocKey>) -> bool {
        if is_restoring() || crate::files::is_internal() {
            return false;
        }
        let written: HashSet<&DocKey> = items.iter().map(|i| &i.key).collect();
        let mut links: HashMap<String, Vec<ChildLink>> = HashMap::new();
        for item in items {
            if !matches!(item.op, WalOp::Delete { .. }) || !self.tessellation_info(&item.key.tessellation).is_some_and(|t| t.is_user_data()) {
                continue;
            }
            let children = links.entry(item.key.tessellation.clone()).or_insert_with(|| self.child_links(&item.key.tessellation));
            for link in children.iter() {
                let Ok(filter) = Filter::parse(&json!({ link.field.as_str(): item.key.id.to_string() })) else { continue };
                // Without a usable index (e.g. the link field is masked), the
                // cascade's own lookup is all there is.
                let (_, Some(plan)) = self.prepare_filter(&link.tessellation, &filter) else { continue };
                if plan.candidates.iter().map(|id| DocKey::new(&link.tessellation, *id)).any(|child| !written.contains(&child) && !seen.contains(&child)) {
                    return true;
                }
            }
        }
        false
    }
}

/// The 409 for a delete that restricting children refuse.
pub fn blocked_error(plan: &CascadePlan) -> EngineError {
    let list = blocked_list(plan);
    EngineError::HasChildren(format!(
        "Documents link to what you're deleting with on_delete restrict: {}. Delete or move them first; nothing was deleted.",
        list
    ))
}

fn blocked_list(plan: &CascadePlan) -> String {
    let list: Vec<String> = plan
        .blocked
        .iter()
        .map(|(tess, b)| format!("{} in '{}' ({})", b["count"], tess, b["ids"].as_array().map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default()))
        .collect::<Vec<_>>();
    list.join("; ")
}

/// Set a (possibly dotted) field to null.
fn set_null(doc: &mut Document, field: &str) {
    let mut json = doc.data_json();
    set_path(&mut json, field, Value::Null);
    doc.data = infer_fields_from_json(&json);
}

/// A (possibly dotted) field of a JSON object.
pub(crate) fn get_path<'a>(json: &'a Value, field: &str) -> Option<&'a Value> {
    field.split('.').try_fold(json, |node, part| node.get(part))
}

/// Set a (possibly dotted) field of a JSON object, if its parents are objects.
fn set_path(json: &mut Value, field: &str, value: Value) {
    let mut node = json;
    let parts: Vec<&str> = field.split('.').collect();
    for part in &parts[..parts.len() - 1] {
        match node.get_mut(*part) {
            Some(next) if next.is_object() => node = next,
            _ => return,
        }
    }
    if let Some(map) = node.as_object_mut() {
        map.insert(parts[parts.len() - 1].to_string(), value);
    }
}

impl HexDBEngine {
    /// Inside a commit: trash the user documents `items` delete and record
    /// the batch. Returns the batch ID, if the commit deletes any.
    pub(crate) async fn trash_deletes(&self, items: &mut Vec<BatchItem>) -> Result<HashSet<DocKey>> {
        if is_restoring() || crate::files::is_internal() {
            return Ok(HashSet::new());
        }
        let (detached, seen) = self.cascade_deletes(items).await?;
        let deletes: Vec<DocKey> = items
            .iter()
            .filter(|i| matches!(i.op, WalOp::Delete { .. }) && self.tessellation_info(&i.key.tessellation).is_some_and(|t| t.is_user_data()))
            .map(|i| i.key.clone())
            .collect();
        if deletes.is_empty() {
            return Ok(seen);
        }
        let ctx = context();
        let batch = ctx.batch.unwrap_or_else(Ulid::generate);
        let now = jiff::Timestamp::now().as_millisecond();
        let (at, by) = (now_text(), ctx.by.clone().unwrap_or_else(caller_login));
        let trash_days = self.config.storage.trash_days as i64;
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut files = Vec::new();
        let mut added = Vec::new();
        for key in &deletes {
            let (Some(mut previous), _) = self.read_latest(key).await? else { continue };
            *counts.entry(key.tessellation.clone()).or_default() += 1;
            if self.tessellation_info(&key.tessellation).is_some_and(|t| t.is_files()) {
                // The files trash keeps it (engine::files); the batch remembers where.
                files.push(json!({ "tessellation": key.tessellation, "id": key.id.to_string() }));
                continue;
            }
            if trash_days == 0 {
                continue;
            }
            let mut data: CompactFields = BTreeMap::new();
            data.insert("from".into(), FieldValue::String(key.tessellation.clone()));
            data.insert("doc_id".into(), FieldValue::String(key.id.to_string()));
            data.insert("batch".into(), FieldValue::String(batch.to_string()));
            data.insert("deleted_at".into(), FieldValue::String(at.clone()));
            data.insert("deleted_by".into(), FieldValue::String(by.clone()));
            if let Some(expires) = previous.ttl {
                data.insert("expires_at".into(), FieldValue::Integer(expires));
            }
            data.insert(TRASHED_DOCUMENT.into(), FieldValue::Object(std::mem::take(&mut previous.data)));
            let entry = Document { id: Ulid::generate(), tessellation: TRASH_TESSELLATION.into(), data, ttl: Some(now + trash_days * DAY_MILLIS) };
            added.push(BatchItem { key: DocKey::new(TRASH_TESSELLATION, entry.id), op: WalOp::Put(entry), expected_seq: None });
        }
        if counts.is_empty() {
            return Ok(seen);
        }
        // Checked again here, at commit, so nothing that changed since the plan slips through.
        if let Some(expect) = ctx.expect {
            check_expected(expect, counts.values().sum())?;
        }
        let kind = if ctx.kind.is_empty() { "delete".to_string() } else { ctx.kind };
        let record = json!({
            "time": now,
            "at": at,
            "by": by,
            "kind": kind,
            "tessellation": deletes[0].tessellation,
            "filter": ctx.filter,
            "counts": counts,
            "documents": counts.values().sum::<usize>() - files.len(),
            "files": files,
            "detached": detached,
            "trashed": trash_days > 0,
        });
        let history_days = self.config.storage.delete_history_days.max(1) as i64;
        let record = Document { id: batch, tessellation: DELETES_TESSELLATION.into(), data: infer_fields_from_json(&record), ttl: Some(now + history_days * DAY_MILLIS) };
        added.push(BatchItem { key: DocKey::new(DELETES_TESSELLATION, batch), op: WalOp::Put(record), expected_seq: Some(0) });
        self.ensure_trash().await?;
        items.extend(added);
        Ok(seen)
    }

    /// Create the trash and the delete history, with their indexes.
    async fn ensure_trash(&self) -> Result<()> {
        // Ready once the last of its indexes is (another delete may be making them right now).
        if self.tessellation_exists(DELETES_TESSELLATION) && !self.list_indexes(DELETES_TESSELLATION).is_empty() {
            return Ok(());
        }
        self.ensure_system_tessellation(TRASH_TESSELLATION)
            .map_err(|e| {
                super::writes::at_stage(e, "creating or loading the trash tessellation")
            })?;
        self.ensure_system_tessellation(DELETES_TESSELLATION)
            .map_err(|e| {
                super::writes::at_stage(e, "creating or loading the delete-history tessellation")
            })?;
        for field in ["batch", "from", "doc_id"] {
            self.ensure_internal_index(TRASH_TESSELLATION, IndexDef { fields: vec![field.into()], ..Default::default() }).await.map_err(|e| super::writes::at_stage(e, &format!("indexing the trash by {}", field)))?;
        }
        self.ensure_internal_index(
            DELETES_TESSELLATION,
            IndexDef {
                fields: vec!["time".into()],
                ..Default::default()
            },
        )
            .await
            .map_err(|e| super::writes::at_stage(e, "indexing delete history by time"))?;
        Ok(())
    }

    /// A delete batch's history record; on a split lattice, merged from every partition it
    /// deleted in.
    pub async fn delete_batch(&self, batch: &str) -> Result<Option<Document>> {
        if self.partition_map().is_single() {
            return self.local_delete_batch(batch).await;
        }
        let Ok(id) = Ulid::from_string(batch) else { return Ok(None) };
        let Some(Value::Object(mut map)) = self.batch_records(&[id.to_string()]).await?.remove(&id.to_string()) else { return Ok(None) };
        map.remove("batch");
        Ok(Some(Document { id, tessellation: DELETES_TESSELLATION.into(), data: infer_fields_from_json(&Value::Object(map)), ttl: None }))
    }

    /// This partition's record of a delete batch.
    async fn local_delete_batch(&self, batch: &str) -> Result<Option<Document>> {
        let Ok(id) = Ulid::from_string(batch) else { return Ok(None) };
        if !self.tessellation_exists(DELETES_TESSELLATION) {
            return Ok(None);
        }
        Ok(self.read_latest(&DocKey::new(DELETES_TESSELLATION, id)).await?.0)
    }

    /// The trash entries of a batch.
    pub async fn trashed_in_batch(&self, batch: &str) -> Result<Vec<Document>> {
        if !self.tessellation_exists(TRASH_TESSELLATION) {
            return Ok(Vec::new());
        }
        self.matching_documents(TRASH_TESSELLATION, &Filter::parse(&json!({ "batch": batch }))?).await
    }

    /// The document a trash entry holds, as it was stored.
    pub fn trashed_document(entry: &Document) -> Option<Document> {
        let tessellation = string_field(entry, "from")?;
        let id = Ulid::from_string(&string_field(entry, "doc_id")?).ok()?;
        let data = match entry.data.get(TRASHED_DOCUMENT) {
            Some(FieldValue::Object(fields)) => fields.clone(),
            _ => BTreeMap::new(),
        };
        let ttl = match entry.data.get("expires_at") {
            Some(FieldValue::Integer(at)) => Some(*at),
            _ => None,
        };
        Some(Document { id, tessellation, data, ttl })
    }

    /// What restoring a batch would write in this partition: its documents and files put
    /// back, detached links set again, its record marked restored by `by`. Documents whose
    /// IDs exist again are left out and listed in `skipped`; the caller's permissions are
    /// checked by `restore_batch` (`checks`). None if this partition has no record of it.
    pub(crate) async fn plan_restore(&self, batch: &str, by: &str) -> Result<Option<HistoryPlan>> {
        {
            let (record, record_seq) = match Ulid::from_string(batch) {
                Ok(id) if self.tessellation_exists(DELETES_TESSELLATION) => self.read_latest(&DocKey::new(DELETES_TESSELLATION, id)).await?,
                _ => (None, 0),
            };
            let Some(record) = record else { return Ok(None) };
            let fields = record.data_json();
            if let Some(at) = fields.get("restored_at").and_then(Value::as_str) {
                return Err(EngineError::Conflict(format!("Delete batch {} was already restored ({}).", batch, at)).into());
            }
            if fields.get("purged_at").and_then(Value::as_str).is_some() || fields["trashed"] == false {
                return Err(EngineError::Conflict(format!("Delete batch {} can't be restored: its documents weren't kept or were purged.", batch)).into());
            }

            let mut summary = RestoreSummary { batch: batch.to_string(), ..Default::default() };
            let mut items = Vec::new();
            let mut checks = Vec::new();
            let mut existing = Vec::new();
            for entry in self.trashed_in_batch(batch).await? {
                let (entry_now, entry_seq) = self.read_latest(&DocKey::new(TRASH_TESSELLATION, entry.id)).await?;
                if entry_now.is_none() {
                    continue;
                }
                let Some(doc) = Self::trashed_document(&entry) else { continue };
                if !self.tessellation_info(&doc.tessellation).is_some_and(|t| t.is_user_data()) {
                    return Err(EngineError::Conflict(format!("The tessellation '{}' no longer exists; create it to restore batch {}.", doc.tessellation, batch)).into());
                }
                checks.push((doc.clone(), false));
                let key = DocKey::new(&doc.tessellation, doc.id);
                let (current, seq) = self.read_latest(&key).await?;
                if current.is_some() {
                    existing.push(json!({ "tessellation": doc.tessellation, "id": doc.id.to_string() }));
                    continue;
                }
                // A vault value that's gone can't come back: refuse rather than restore a token nothing opens.
                let missing = self.missing_vault_values(&doc).await?;
                if !missing.is_empty() {
                    return Err(EngineError::Conflict(format!(
                        "Document {} in '{}' can't be restored: the vault no longer holds the values behind {} of its tokens.",
                        doc.id,
                        doc.tessellation,
                        missing.len()
                    ))
                    .into());
                }
                *summary.restored.entry(doc.tessellation.clone()).or_default() += 1;
                items.push(BatchItem { key: DocKey::new(TRASH_TESSELLATION, entry.id), op: WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: entry.id }, expected_seq: Some(entry_seq) });
                items.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
            }
            for file in fields["files"].as_array().cloned().unwrap_or_default() {
                let (Some(tess), Some(id)) = (file["tessellation"].as_str(), file["id"].as_str().and_then(|id| Ulid::from_string(id).ok())) else { continue };
                if !self.tessellation_exists(crate::files::TRASH_TESSELLATION) {
                    break;
                }
                let trash_key = DocKey::new(crate::files::TRASH_TESSELLATION, id);
                let (Some(trashed), trash_seq) = self.read_latest(&trash_key).await? else { continue };
                let mut map = match trashed.data_json() {
                    Value::Object(map) => map,
                    _ => continue,
                };
                if map.get("from").and_then(Value::as_str) != Some(tess) {
                    continue;
                }
                for key in crate::files::TRASH_FIELDS {
                    map.remove(*key);
                }
                let doc = Document { id, tessellation: tess.to_string(), data: infer_fields_from_json(&Value::Object(map)), ttl: None };
                checks.push((doc.clone(), true));
                let key = DocKey::new(tess, id);
                let (current, seq) = self.read_latest(&key).await?;
                if current.is_some() {
                    existing.push(json!({ "tessellation": tess, "id": id.to_string() }));
                    continue;
                }
                *summary.restored.entry(tess.to_string()).or_default() += 1;
                items.push(BatchItem { key: trash_key, op: WalOp::Delete { tessellation: crate::files::TRASH_TESSELLATION.into(), id }, expected_seq: Some(trash_seq) });
                items.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
            }
            summary.skipped = existing;
            for link in fields["detached"].as_array().cloned().unwrap_or_default() {
                let (Some(tess), Some(id), Some(field)) = (link["tessellation"].as_str(), link["id"].as_str().and_then(|id| Ulid::from_string(id).ok()), link["field"].as_str()) else { continue };
                let key = DocKey::new(tess, id);
                if items.iter().any(|i| i.key == key) {
                    continue;
                }
                let (Some(mut doc), seq) = self.read_latest(&key).await? else { continue };
                let mut json = doc.data_json();
                if !get_path(&json, field).is_none_or(Value::is_null) {
                    continue;
                }
                set_path(&mut json, field, link["value"].clone());
                doc.data = infer_fields_from_json(&json);
                items.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
                summary.relinked += 1;
            }

            let mut map = match fields {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            map.insert("restored_at".into(), json!(now_text()));
            map.insert("restored_by".into(), json!(by));
            map.insert("restored".into(), json!(summary.restored));
            let record = Document { id: record.id, tessellation: DELETES_TESSELLATION.into(), data: infer_fields_from_json(&Value::Object(map)), ttl: record.ttl };
            items.push(BatchItem { key: DocKey::new(DELETES_TESSELLATION, record.id), op: WalOp::Put(record), expected_seq: Some(record_seq) });

            Ok(Some(HistoryPlan { items, checks, summary, purged: 0 }))
        }
    }

    /// Put back everything a delete batch removed, in one commit (on a split lattice, one
    /// two-phase commit across the partitions it deleted in). Documents whose IDs exist
    /// again are a conflict, or left out with `skip_existing`. The caller needs write
    /// access to every document it puts back.
    pub async fn restore_batch(&self, batch: &str, skip_existing: bool) -> Result<RestoreSummary> {
        self.ensure_writable()?;
        let by = caller_login();
        for _ in 0..super::MAX_WRITE_RETRIES {
            let plans = self.history_plans(batch, &by, false).await?;
            let mut summary = RestoreSummary { batch: batch.to_string(), ..Default::default() };
            for plan in plans.values() {
                for (doc, file) in &plan.checks {
                    let (action, what) = if *file { (crate::auth::Action::Restore, "files") } else { (crate::auth::Action::Write, "documents") };
                    if !self.caller_scope(&doc.tessellation, action).allows(doc) {
                        return Err(EngineError::Forbidden(format!("Your role may not restore {} in '{}'.", what, doc.tessellation)).into());
                    }
                }
                for (tess, n) in &plan.summary.restored {
                    *summary.restored.entry(tess.clone()).or_default() += n;
                }
                summary.skipped.extend(plan.summary.skipped.iter().cloned());
                summary.relinked += plan.summary.relinked;
            }
            if !summary.skipped.is_empty() && !skip_existing {
                let list: Vec<String> = summary.skipped.iter().take(10).map(|e| format!("{}/{}", e["tessellation"].as_str().unwrap_or(""), e["id"].as_str().unwrap_or(""))).collect();
                return Err(EngineError::Conflict(format!(
                    "{} document(s) or file(s) of batch {} exist again ({}). Restore the rest with skip_existing=true, or delete those first.",
                    summary.skipped.len(),
                    batch,
                    list.join(", ")
                ))
                .into());
            }

            // As the files subsystem: file documents go back as they were (no upload).
            let committed = RESTORING.scope((), crate::files::as_internal(self.commit_plans(plans))).await;
            match committed {
                Ok(true) => return Ok(summary),
                Ok(false) => continue,
                Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))) => {
                    return Err(EngineError::Conflict(format!("A restored file's name is taken in its folder again; rename or move that file first. ({})", e)).into())
                }
                Err(e) => return Err(e),
            }
        }
        Err(EngineError::Conflict("The documents are being modified concurrently; try again.".into()).into())
    }
}

#[cfg(test)]
mod tests {
    use crate::schema::{new_version, OnDelete, SchemaInput};
    use serde_json::json;

    fn input(v: serde_json::Value) -> SchemaInput {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn link_rules() {
        let ok = new_version(&[], input(json!({ "fields": { "order_id": { "type": "string", "required": true, "parent": { "tessellation": "orders", "on_delete": "cascade" } } } }))).unwrap();
        let links: Vec<_> = ok.links().collect();
        assert_eq!(links.len(), 1);
        assert_eq!((links[0].0.as_str(), links[0].1.on_delete), ("order_id", OnDelete::Cascade));

        let refused = |rule: serde_json::Value| new_version(&[], input(json!({ "fields": { "p": rule } }))).unwrap_err().to_string();
        assert!(refused(json!({ "type": "integer", "parent": { "tessellation": "orders", "on_delete": "cascade" } })).contains("string field"));
        assert!(refused(json!({ "type": "string", "tokenize": "one_way", "parent": { "tessellation": "orders", "on_delete": "cascade" } })).contains("tokenized"));
        assert!(refused(json!({ "type": "string", "required": true, "parent": { "tessellation": "orders", "on_delete": "detach" } })).contains("nullable"));
        assert!(refused(json!({ "type": "string", "parent": { "tessellation": "_users", "on_delete": "cascade" } })).contains("parent tessellation"));
        // on_delete is required: no silent default for what a delete does.
        assert!(serde_json::from_value::<SchemaInput>(json!({ "fields": { "p": { "parent": { "tessellation": "orders" } } } })).is_err());
        // Detach on a nullable required field is fine.
        new_version(&[], input(json!({ "fields": { "p": { "type": "string", "required": true, "nullable": true, "parent": { "tessellation": "orders", "on_delete": "detach" } } } }))).unwrap();
    }

    use super::{DELETES_TESSELLATION, TRASH_TESSELLATION};
    use crate::{engine::writes::BatchItem, hex::DocKey, users, wal::WalOp, Document, EngineError};

    fn batch_of(engine: &super::HexDBEngine) -> String {
        let ids = engine.state.try_lock().map(|s| s.hex.keys()).unwrap_or_default();
        let mut batches: Vec<String> = ids.into_iter().filter(|k| k.tessellation == DELETES_TESSELLATION).map(|k| k.id.to_string()).collect();
        batches.sort();
        batches.pop().expect("a delete batch")
    }

    fn kind(e: &anyhow::Error) -> Option<&EngineError> {
        e.downcast_ref::<EngineError>()
    }

    #[tokio::test]
    async fn deletes_go_to_the_trash_and_restore_as_they_were() {
        let (engine, dir) = crate::engine::test_engine().await;
        let doc = engine.insert_json("orders", json!({ "customer": "ada", "total": 12.5, "lines": [{ "sku": "A" }] }), Some(4_102_444_800_000)).await.unwrap();
        let id = doc.id.to_string();
        assert!(engine.delete_document("orders", &id, None).await.unwrap().value);
        assert!(engine.get_document("orders", &id).await.unwrap().is_none());

        // One trash entry and one history record.
        let batch = batch_of(&engine);
        let record = engine.delete_batch(&batch).await.unwrap().unwrap().data_json();
        assert_eq!((record["kind"].as_str(), record["documents"].as_u64(), record["counts"]["orders"].as_u64()), (Some("delete"), Some(1), Some(1)), "{}", record);
        assert_eq!(record["by"], "system");
        let trashed = engine.trashed_in_batch(&batch).await.unwrap();
        assert_eq!(trashed.len(), 1);
        let entry = trashed[0].data_json();
        assert_eq!((entry["from"].as_str(), entry["doc_id"].as_str(), entry["document"]["customer"].as_str()), (Some("orders"), Some(id.as_str()), Some("ada")));
        assert!(trashed[0].ttl.is_some(), "trash entries expire");

        // Restore puts back the same document (ID, fields, expiry) and empties the batch.
        let summary = engine.restore_batch(&batch, false).await.unwrap();
        assert_eq!(summary.restored.get("orders"), Some(&1));
        let back = engine.get_document("orders", &id).await.unwrap().unwrap();
        assert_eq!(back.data_json(), doc.data_json());
        assert_eq!(back.ttl, Some(4_102_444_800_000));
        assert!(engine.trashed_in_batch(&batch).await.unwrap().is_empty());
        let record = engine.delete_batch(&batch).await.unwrap().unwrap().data_json();
        assert!(record["restored_at"].is_string(), "{}", record);
        let again = engine.restore_batch(&batch, false).await.unwrap_err();
        assert!(matches!(kind(&again), Some(EngineError::Conflict(_))), "{:#}", again);
        assert!(matches!(kind(&engine.restore_batch("01J00000000000000000000000", false).await.unwrap_err()), Some(EngineError::NotFound(_))));

        // A document whose ID exists again blocks the restore, unless skipped.
        assert!(engine.delete_document("orders", &id, None).await.unwrap().value);
        let batch = batch_of(&engine);
        let twin = Document { id: doc.id, tessellation: "orders".into(), data: doc.data.clone(), ttl: None };
        assert!(engine.commit(vec![BatchItem { key: DocKey::new("orders", doc.id), op: WalOp::Put(twin), expected_seq: None }]).await.unwrap());
        let blocked = engine.restore_batch(&batch, false).await.unwrap_err();
        assert!(blocked.to_string().contains("exist again"), "{:#}", blocked);
        let summary = engine.restore_batch(&batch, true).await.unwrap();
        assert_eq!((summary.restored.len(), summary.skipped.len()), (0, 1));

        // Deleting from a system tessellation isn't trashed.
        let entries = engine.count_documents(TRASH_TESSELLATION).await.unwrap();
        let record_id = DocKey::new(DELETES_TESSELLATION, ulid::Ulid::from_string(&batch).unwrap());
        let op = WalOp::Delete { tessellation: DELETES_TESSELLATION.into(), id: record_id.id };
        assert!(engine.commit(vec![BatchItem { key: record_id, op, expected_seq: None }]).await.unwrap());
        assert_eq!(engine.count_documents(TRASH_TESSELLATION).await.unwrap(), entries);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn masked_fields_stay_sealed_in_the_trash() {
        const CARD: &str = "4111111111111111";
        let (engine, dir) = crate::engine::test_engine().await;
        engine.create_tessellation(users::ROLES_TESSELLATION, "system").unwrap();
        users::create_role(
            &engine,
            users::RoleInput {
                name: Some("clerk".into()),
                description: None,
                permissions: Some(vec!["read".into()]),
                restrictions: Some(serde_json::from_value(json!({ "orders": { "mask": { "card": { "show_last": 4 } } } })).unwrap()),
            },
        )
        .await
        .unwrap();
        let id = engine.insert_json("orders", json!({ "card": CARD, "name": "Ada" }), None).await.unwrap().id;
        engine.delete_document("orders", &id.to_string(), None).await.unwrap();
        let batch = batch_of(&engine);
        let entry = engine.trashed_in_batch(&batch).await.unwrap().remove(0);

        // In memory the trash entry holds the card sealed; reading it opens it.
        let held = match engine.state.lock().await.hex.read(&DocKey::new(TRASH_TESSELLATION, entry.id)) {
            Some(crate::hex::Lookup::Live { bytes, .. }) => String::from_utf8_lossy(&bytes).into_owned(),
            _ => String::new(),
        };
        assert!(!held.contains(CARD) && held.contains(crate::sealed::MARK), "{}", held);
        assert_eq!(entry.data_json()["document"]["card"], CARD);

        engine.restore_batch(&batch, false).await.unwrap();
        assert_eq!(engine.get_document("orders", &id.to_string()).await.unwrap().unwrap().data_json()["card"], CARD);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn principal(name: &str, permissions: Vec<crate::auth::Action>, tessellations: &[&str]) -> crate::auth::Principal {
        let mut defs = crate::auth::RoleDefinitions::builtin();
        defs.0.insert(name.into(), crate::auth::RoleRules { permissions, restrictions: Default::default() });
        let grants = vec![crate::users::RoleGrant { name: name.into(), tessellations: tessellations.iter().map(|t| t.to_string()).collect() }];
        crate::auth::Principal::new("u1".into(), "ada".into(), "ada@example.com".into(), grants, crate::auth::Credential::ApiKey { key_id: "k".into() }, &defs)
    }

    async fn link(engine: &super::HexDBEngine, tess: &str, fields: serde_json::Value) {
        engine.create_tessellation(tess, "user").unwrap();
        let admin = principal("schema-admin", vec![crate::auth::Action::Manage], &["*"]);
        engine.add_schema(tess, input(json!({ "fields": fields })), &admin).await.unwrap();
    }

    async fn exists(engine: &super::HexDBEngine, tess: &str, id: &ulid::Ulid) -> bool {
        engine.get_document(tess, &id.to_string()).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn deletes_cascade_detach_and_restrict_along_parent_links() {
        let (engine, dir) = crate::engine::test_engine().await;
        engine.create_tessellation("orders", "user").unwrap();
        let cascade = |t: &str| json!({ "type": "string", "parent": { "tessellation": t, "on_delete": "cascade" } });
        link(&engine, "items", json!({ "order_id": cascade("orders") })).await;
        link(&engine, "item_notes", json!({ "item_id": cascade("items") })).await;
        link(&engine, "notes", json!({ "order_id": { "type": "string", "nullable": true, "parent": { "tessellation": "orders", "on_delete": "detach" } } })).await;
        link(&engine, "invoices", json!({ "order_id": { "type": "string", "parent": { "tessellation": "orders", "on_delete": "restrict" } } })).await;

        let order = engine.insert_json("orders", json!({ "n": 1 }), None).await.unwrap().id;
        let o = order.to_string();
        let item1 = engine.insert_json("items", json!({ "order_id": o }), None).await.unwrap().id;
        let item2 = engine.insert_json("items", json!({ "order_id": o }), None).await.unwrap().id;
        let deep = engine.insert_json("item_notes", json!({ "item_id": item1.to_string() }), None).await.unwrap().id;
        let note = engine.insert_json("notes", json!({ "order_id": o, "text": "call" }), None).await.unwrap().id;
        let other = engine.insert_json("items", json!({ "order_id": "01J00000000000000000000000" }), None).await.unwrap().id;

        // Cascades two levels down; detaches the note; leaves unrelated documents alone.
        assert!(engine.delete_document("orders", &o, None).await.unwrap().value);
        for (t, id) in [("orders", order), ("items", item1), ("items", item2), ("item_notes", deep)] {
            assert!(!exists(&engine, t, &id).await, "{} {} should be gone", t, id);
        }
        assert!(exists(&engine, "items", &other).await);
        let detached = engine.get_document("notes", &note.to_string()).await.unwrap().unwrap().data_json();
        assert!(detached["order_id"].is_null() && detached["text"] == "call", "{}", detached);

        // One batch, which restores everything and relinks the note.
        let batch = batch_of(&engine);
        let record = engine.delete_batch(&batch).await.unwrap().unwrap().data_json();
        assert_eq!(record["counts"], json!({ "orders": 1, "items": 2, "item_notes": 1 }), "{}", record);
        assert_eq!(record["detached"][0]["value"], o.as_str());
        let summary = engine.restore_batch(&batch, false).await.unwrap();
        assert_eq!(summary.relinked, 1);
        for (t, id) in [("orders", order), ("items", item1), ("items", item2), ("item_notes", deep)] {
            assert!(exists(&engine, t, &id).await, "{} {} should be back", t, id);
        }
        assert_eq!(engine.get_document("notes", &note.to_string()).await.unwrap().unwrap().data_json()["order_id"], o.as_str());

        // A restricting child refuses the delete, and nothing goes.
        let invoice = engine.insert_json("invoices", json!({ "order_id": o }), None).await.unwrap().id;
        let refused = engine.delete_document("orders", &o, None).await.unwrap_err();
        assert!(matches!(kind(&refused), Some(EngineError::HasChildren(_))) && refused.to_string().contains("invoices"), "{:#}", refused);
        assert!(exists(&engine, "orders", &order).await && exists(&engine, "items", &item1).await);
        // Unless it goes in the same request.
        let ops = crate::engine::parse_transaction(&json!({ "operations": [
            { "op": "delete", "tessellation": "invoices", "id": invoice.to_string() },
            { "op": "delete", "tessellation": "orders", "id": o },
        ] }))
        .unwrap();
        engine.transaction(&ops, None).await.unwrap();
        assert!(!exists(&engine, "orders", &order).await && !exists(&engine, "items", &item1).await);

        // The parent's tessellation can't be dropped while others link to it.
        assert!(engine.delete_tessellation("orders").await.is_err());
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn enforced_links_need_a_parent() {
        let (engine, dir) = crate::engine::test_engine().await;
        engine.create_tessellation("customers", "user").unwrap();
        link(&engine, "messages", json!({ "customer_id": { "type": "string", "nullable": true, "parent": { "tessellation": "customers", "on_delete": "cascade", "enforce": true } } })).await;
        let ada = engine.insert_json("customers", json!({ "name": "Ada" }), None).await.unwrap().id.to_string();
        let msg = engine.insert_json("messages", json!({ "customer_id": ada, "text": "hi" }), None).await.unwrap().id.to_string();
        // No parent, a wrong one, or not an ID: refused.
        for bad in [json!("01J00000000000000000000000"), json!("not-an-id")] {
            let refused = engine.insert_json("messages", json!({ "customer_id": bad }), None).await.unwrap_err();
            assert!(matches!(kind(&refused), Some(EngineError::ParentMissing(_))), "{:#}", refused);
        }
        let refused = engine.patch_documents("messages", vec![(msg.clone(), json!({ "customer_id": "01J00000000000000000000000" }))], None, None).await.unwrap_err();
        assert!(matches!(kind(&refused), Some(EngineError::ParentMissing(_))), "{:#}", refused);
        // No link at all is fine (the field is nullable), and so is editing other fields.
        engine.insert_json("messages", json!({ "text": "no customer" }), None).await.unwrap();
        engine.patch_documents("messages", vec![(msg.clone(), json!({ "text": "edited" }))], None, None).await.unwrap();
        // A parent created in the same transaction counts; one deleted in it doesn't.
        let new_id = ulid::Ulid::generate().to_string();
        let ops = crate::engine::parse_transaction(&json!({ "operations": [
            { "op": "insert", "tessellation": "customers", "id": new_id, "data": { "name": "Bo" } },
            { "op": "insert", "tessellation": "messages", "data": { "customer_id": new_id } },
        ] })).unwrap();
        engine.transaction(&ops, None).await.unwrap();
        let ops = crate::engine::parse_transaction(&json!({ "operations": [
            { "op": "delete", "tessellation": "customers", "id": ada },
            { "op": "insert", "tessellation": "messages", "data": { "customer_id": ada } },
        ] })).unwrap();
        let refused = engine.transaction(&ops, None).await.unwrap_err();
        assert!(matches!(kind(&refused), Some(EngineError::ParentMissing(_)) | Some(EngineError::Invalid(_))), "{:#}", refused);
        assert!(exists(&engine, "customers", &ulid::Ulid::from_string(&ada).unwrap()).await);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A partition's part of a linked delete on a split lattice: it votes no if its index
    /// lists a child it wasn't shown, and holds the parent so a new child waits.
    #[tokio::test]
    async fn a_partition_preparing_a_linked_delete_checks_and_holds_children() {
        use crate::engine::coordinator::Cascade;
        let (engine, dir) = crate::engine::test_engine().await;
        engine.create_tessellation("customers", "user").unwrap();
        link(&engine, "messages", json!({ "customer_id": { "type": "string", "nullable": true, "parent": { "tessellation": "customers", "on_delete": "cascade" } } })).await;
        let ada = engine.insert_json("customers", json!({ "name": "Ada" }), None).await.unwrap().id;
        let first = engine.insert_json("messages", json!({ "customer_id": ada.to_string() }), None).await.unwrap().id;
        let cascade = |seen: Vec<DocKey>| Cascade { parents: vec![DocKey::new("customers", ada)], seen };

        // A child the coordinator wasn't shown: this partition votes no.
        assert!(!engine.prepare_local_with(ulid::Ulid::generate(), 0, vec![], &[], Some(&cascade(vec![]))).await.unwrap());
        // Shown: it votes yes and holds the parent, so a new child naming it waits.
        let tx = ulid::Ulid::generate();
        assert!(engine.prepare_local_with(tx, 0, vec![], &[], Some(&cascade(vec![DocKey::new("messages", first)]))).await.unwrap());
        engine.prepared.set_wait(std::time::Duration::from_millis(200));
        let held = engine.insert_json("messages", json!({ "customer_id": ada.to_string() }), None).await.unwrap_err();
        assert!(format!("{:#}", held).contains("prepared"), "{:#}", held);
        // A message without that parent doesn't wait.
        engine.insert_json("messages", json!({ "customer_id": null }), None).await.unwrap();
        engine.finish_prepared(tx, false).await.unwrap();
        engine.insert_json("messages", json!({ "customer_id": ada.to_string() }), None).await.unwrap();
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// On a split lattice, children and parents can be in any partition, and a hex only
    /// sees its own: a delete with linked children asks every partition (refused untouched
    /// when one can't be reached), and an enforced link to a parent in another partition is
    /// refused before anything is written.
    #[tokio::test]
    async fn split_lattices_refuse_links_across_partitions() {
        use crate::partitioning::{Partition, PartitionMap};
        let (engine, dir) = crate::engine::test_engine().await;
        engine.create_tessellation("customers", "user").unwrap();
        link(&engine, "messages", json!({ "customer_id": { "type": "string", "nullable": true, "parent": { "tessellation": "customers", "on_delete": "cascade", "enforce": true } } })).await;
        engine.create_tessellation("notes", "user").unwrap();
        // In partition 0's slices: reads there leave out the other partition's documents.
        let ada = loop {
            let id = engine.insert_json("customers", json!({ "name": "Ada" }), None).await.unwrap().id;
            if crate::slicing::slice_of("customers", id) < 32 {
                break id;
            }
            engine.delete_document("customers", &id.to_string(), None).await.unwrap();
        };
        let low: crate::slicing::SliceMask = (1u64 << 32) - 1;
        engine.set_partition_map_for_test(PartitionMap {
            generations: Default::default(),
            epoch: 2,
            partitions: vec![Partition { id: 0, slices: low, hexes: vec![engine.id.to_string()] }, Partition { id: 1, slices: !low, hexes: vec!["b0".into()] }],
        });
        let map = engine.partition_map();

        // A parent with linked children: its delete asks every partition, and partition 1
        // has no Overseer here, so it's refused untouched.
        let refused = engine.delete_document("customers", &ada.to_string(), None).await.unwrap_err();
        assert!(matches!(kind(&refused), Some(EngineError::PartitionUnavailable(_))), "{:#}", refused);
        assert!(exists(&engine, "customers", &ada).await);
        // A tessellation without children deletes as usual.
        let note = engine.insert_json("notes", json!({ "text": "x" }), None).await.unwrap().id;
        assert!(engine.delete_document("notes", &note.to_string(), None).await.unwrap().value);

        // An enforced link to a parent in the other partition: the parent is read there, and
        // partition 1 has no Overseer here, so the write is refused untouched.
        let elsewhere = std::iter::repeat_with(ulid::Ulid::generate).find(|id| map.partition_of("customers", *id) == 1).unwrap();
        let refused = engine.insert_json("messages", json!({ "customer_id": elsewhere.to_string() }), None).await.unwrap_err();
        assert!(matches!(kind(&refused), Some(EngineError::PartitionUnavailable(_))), "{:#}", refused);
        // One in this partition is checked as before.
        if map.partition_of("customers", ada) == 0 {
            engine.insert_json("messages", json!({ "customer_id": ada.to_string() }), None).await.unwrap();
        }
        engine.set_partition_map_for_test(PartitionMap::default());
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Children written while their parents are deleted: with an enforced
    /// link, no child is ever left without its parent, whatever the timing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_orphans_when_inserts_race_deletes() {
        let (engine, dir) = crate::engine::test_engine().await;
        let engine = std::sync::Arc::new(engine);
        engine.create_tessellation("customers", "user").unwrap();
        link(&engine, "messages", json!({ "customer_id": { "type": "string", "parent": { "tessellation": "customers", "on_delete": "cascade", "enforce": true } } })).await;
        let mut parents = Vec::new();
        for i in 0..40 {
            parents.push(engine.insert_json("customers", json!({ "n": i }), None).await.unwrap().id.to_string());
        }
        let mut tasks = Vec::new();
        for (i, parent) in parents.iter().enumerate() {
            for _ in 0..5 {
                let (engine, parent) = (engine.clone(), parent.clone());
                tasks.push(tokio::spawn(async move {
                    // Refusals (the parent is gone) and conflicts are expected outcomes.
                    let _ = engine.insert_json("messages", json!({ "customer_id": parent }), None).await;
                }));
            }
            if i % 2 == 0 {
                let (engine, parent) = (engine.clone(), parent.clone());
                tasks.push(tokio::spawn(async move {
                    engine.delete_document("customers", &parent, None).await.unwrap();
                }));
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        let messages = engine.matching_documents("messages", &crate::filter::Filter::all()).await.unwrap();
        assert!(!messages.is_empty());
        for message in messages {
            let parent = message.data_json()["customer_id"].as_str().unwrap().to_string();
            assert!(engine.get_document("customers", &parent).await.unwrap().is_some(), "message {} was left without customer {}", message.id, parent);
        }
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn trees_and_cycles_end_and_permissions_are_all_or_nothing() {
        let (engine, dir) = crate::engine::test_engine().await;
        link(&engine, "folders", json!({ "parent_id": { "type": "string", "parent": { "tessellation": "folders", "on_delete": "cascade" } } })).await;
        let root = engine.insert_json("folders", json!({ "name": "root" }), None).await.unwrap().id;
        let child = engine.insert_json("folders", json!({ "parent_id": root.to_string() }), None).await.unwrap().id;
        let grandchild = engine.insert_json("folders", json!({ "parent_id": child.to_string() }), None).await.unwrap().id;
        // A cycle: root points at the grandchild.
        let patch = vec![(root.to_string(), json!({ "parent_id": grandchild.to_string() }))];
        engine.patch_documents("folders", patch, None, None).await.unwrap();
        let keep = engine.insert_json("folders", json!({ "name": "other" }), None).await.unwrap().id;
        engine.delete_document("folders", &child.to_string(), None).await.unwrap();
        for id in [root, child, grandchild] {
            assert!(!exists(&engine, "folders", &id).await);
        }
        assert!(exists(&engine, "folders", &keep).await);

        // A caller who may change orders but not items can't delete an order with items.
        engine.create_tessellation("orders", "user").unwrap();
        link(&engine, "items", json!({ "order_id": { "type": "string", "parent": { "tessellation": "orders", "on_delete": "cascade" } } })).await;
        let order = engine.insert_json("orders", json!({}), None).await.unwrap().id;
        let item = engine.insert_json("items", json!({ "order_id": order.to_string() }), None).await.unwrap().id;
        let clerk = std::sync::Arc::new(principal("clerk", vec![crate::auth::Action::Read, crate::auth::Action::Write], &["orders"]));
        let refused = crate::access::as_caller(clerk, engine.delete_document("orders", &order.to_string(), None)).await.unwrap_err();
        assert!(matches!(kind(&refused), Some(EngineError::Forbidden(_))), "{:#}", refused);
        assert!(exists(&engine, "orders", &order).await && exists(&engine, "items", &item).await);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
