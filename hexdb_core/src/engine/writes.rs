// HexDB Core Engine: document writes
//
// Every write goes through `commit`, which applies a batch of operations
// atomically: all expected versions are checked, the batch gets consecutive
// sequence numbers, and it is logged as a single WAL record, so recovery sees
// all of it or none of it.
//
// Operations that read before writing (replace, patch, delete, update by
// filter) use optimistic concurrency: they remember the version they read and
// the commit fails if any of those documents changed in the meantime, in which
// case the operation is planned again.
//
// Idempotency: when a caller passes an idempotency key, the operation's result
// is stored as a document in the `_idempotency` system tessellation, inside the
// same atomic batch as the write. A retry with the same key and the same
// request returns the stored result instead of writing again, even after a
// crash. Records expire after 24 hours.

use super::{EngineError, HexDBEngine, MAX_WRITE_RETRIES};
use crate::{
    changes::{Change, ChangeKind},
    filter::{sort_documents, Filter, SortKey},
    catalog::validate_tessellation_name,
    document::{is_reserved_field, CompactFields, Document, FieldValue},
    hex::DocKey,
    wal::{WalOp, WalRecord},
    integrations,
    slicing,
};
use anyhow::{anyhow, bail, Result};
use crate::clock::UtcTime;
use futures::future::BoxFuture;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use crate::auth::Action;
use std::collections::{HashMap, HashSet};
use ulid::Ulid;

/// System tessellation holding idempotency records.
pub const IDEMPOTENCY_TESSELLATION: &str = "_idempotency";
/// How long idempotency records are kept.
pub const IDEMPOTENCY_TTL_MILLIS: i64 = 24 * 60 * 60 * 1000;
/// Keys a replica adds to the writes it forwards, so it can retry one the
/// Overseer may have received (see hexdb_api's forward.rs). They only need to
/// outlast the replica's 30-second hold, so their records are kept briefly.
pub const FORWARDED_KEY_PREFIX: &str = "hexdb-forwarded-";
/// How long the records of forwarded writes' keys are kept.
pub const FORWARDED_IDEMPOTENCY_TTL_MILLIS: i64 = 2 * 60 * 1000;
/// Most documents accepted in one bulk request.
pub const MAX_BULK_ITEMS: usize = 10_000;
/// Most documents one update-by-filter may modify.
pub const MAX_UPDATE_MATCHES: usize = 100_000;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 255;

/// A client-supplied idempotency key plus a fingerprint of the request it came with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdempotencyKey {
    pub key: String,
    pub fingerprint: String,
    /// Store only document IDs and metadata, not their fields (for bulk
    /// requests whose response is a list of IDs), so a keyed 10,000-document
    /// insert doesn't write every document twice.
    pub compact: bool,
    /// The slice whose partition keeps the record: the document's, for a write to one
    /// document by its ID (which runs where the document is). None: the key's own (see
    /// [`IdempotencyKey::home_partition`]). A slice move carries the record with it.
    pub slice: Option<u32>,
}

impl IdempotencyKey {
    /// `request` should identify the request completely (e.g. method, path,
    /// query and canonical body) so reusing a key for a different request is detected.
    pub fn new(key: &str, request: &[u8]) -> Result<Self> {
        if key.is_empty() || key.len() > MAX_IDEMPOTENCY_KEY_LEN {
            return Err(EngineError::Invalid(format!(
                "Idempotency keys must be 1-{} characters long.",
                MAX_IDEMPOTENCY_KEY_LEN
            ))
            .into());
        }
        if !key.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
            return Err(EngineError::Invalid("Idempotency keys must be printable ASCII.".into()).into());
        }
        Ok(IdempotencyKey { key: key.to_string(), fingerprint: blake3::hash(request).to_hex().to_string(), compact: false, slice: None })
    }

    /// Keep only IDs in the stored result (see `compact`).
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Scope the key to one user, so users can't replay or block each other's keys.
    pub fn scoped_to(mut self, owner: &str) -> Self {
        self.key = format!("{}/{}", owner, self.key);
        self
    }

    pub(crate) fn doc_id(&self) -> Ulid {
        doc_id_of(&self.key)
    }

    /// For a write to one document by its ID: the record goes where the document goes.
    fn for_document(mut self, tess: &str, id: &str) -> Self {
        self.slice = Ulid::from_string(id).ok().map(|id| crate::slicing::slice_of(tess, id));
        self
    }

    /// The slice of a stored record (see [`IdempotencyKey::slice`]); records written before
    /// 3.0 have the key's own.
    pub(crate) fn record_slice(record: &Document) -> u32 {
        match record.data.get("slice") {
            Some(FieldValue::Integer(slice)) => *slice as u32,
            _ => crate::slicing::slice_of(IDEMPOTENCY_TESSELLATION, record.id),
        }
    }

    /// On a split lattice, the partition whose Overseer runs a transaction with this key
    /// and keeps its record, so a retry reaching any hex finds it (decision 3 of
    /// design/partitioning-stage-3.md).
    pub(crate) fn home_partition(&self, map: &crate::partitioning::PartitionMap) -> u32 {
        map.partition_of(IDEMPOTENCY_TESSELLATION, self.doc_id())
    }
}

pub(crate) fn doc_id_of(scoped_key: &str) -> Ulid {
    let hash = blake3::hash(scoped_key.as_bytes());
    Ulid::from_bytes(hash.as_bytes()[..16].try_into().unwrap())
}

impl HexDBEngine {
    /// On a split lattice, the partition a transaction sent by `owner` with the
    /// Idempotency-Key `key` runs in (see [`IdempotencyKey::home_partition`]); None otherwise.
    pub fn keyed_transaction_partition(&self, owner: &str, key: &str) -> Option<u32> {
        let map = self.partition_map();
        (!map.is_single()).then(|| map.partition_of(IDEMPOTENCY_TESSELLATION, doc_id_of(&format!("{}/{}", owner, key))))
    }
}

/// The result of a write, and whether it was replayed from an idempotency record.
#[derive(Debug, Clone)]
pub struct Outcome<T> {
    pub value: T,
    pub replayed: bool,
}

impl<T> Outcome<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Outcome<U> {
        Outcome { value: f(self.value), replayed: self.replayed }
    }
}

/// Result of an update by filter.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UpdateSummary {
    /// Documents that matched the filter.
    pub matched: usize,
    /// Matched documents that actually changed.
    pub modified: usize,
}

/// One page of documents.
#[derive(Debug, Clone)]
pub struct ListPage {
    pub documents: Vec<Document>,
    /// Pass as `after` to get the next page; `None` on the last page.
    pub next: Option<Ulid>,
}

/// A filtered, sorted, paged document query.
#[derive(Debug, Clone)]
pub struct DocumentQuery {
    pub filter: Filter,
    pub sort: Vec<SortKey>,
    pub offset: usize,
    pub limit: usize,
    /// Return documents with IDs after this one (ID order only).
    pub after: Option<Ulid>,
    /// Count every match for `total`. Without it, a query can stop reading
    /// once its page is full (much faster for sorted or filtered queries on
    /// large tessellations), and `total` is `None`.
    pub with_total: bool,
}

impl Default for DocumentQuery {
    fn default() -> Self {
        DocumentQuery { filter: Filter::all(), sort: Vec::new(), offset: 0, limit: 100, after: None, with_total: true }
    }
}

/// What an upsert did; `ids` follow the order of the request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpsertSummary {
    pub inserted: usize,
    pub replaced: usize,
    pub ids: Vec<String>,
}

impl Document {
    /// Queue this document as a put that requires the stored version `seq`
    /// (0: must not exist); returns its ID.
    fn with_expected(self, seq: u64, items: &mut Vec<BatchItem>) -> Ulid {
        let id = self.id;
        items.push(BatchItem { key: DocKey::new(&self.tessellation, id), op: WalOp::Put(self), expected_seq: Some(seq) });
        id
    }
}

/// One page of query results.
#[derive(Debug, Clone, Default)]
pub struct QueryPage {
    pub documents: Vec<Document>,
    /// Number of documents matching the filter, across all pages
    /// (`None` when the query was run without `with_total`).
    pub total: Option<usize>,
    /// Pass as `after` for the next page (ID order only); `None` on the last page.
    pub next: Option<Ulid>,
    /// Indexes the query used (empty: every document was scanned).
    pub indexes: Vec<String>,
    /// Documents read to answer the query.
    pub scanned: usize,
    /// Index entries the query looked at (candidates from its indexes, or entries walked
    /// in sort order), apart from the documents read: 0 without an index.
    pub index_entries: usize,
    /// How the query was answered: "id order", "index lookup", "index order", "full scan",
    /// "vector index".
    pub path: &'static str,
    /// Matches expected from this query shape's history on this hex (None: not seen yet).
    pub estimated_rows: Option<u64>,
    /// Time the query took on this hex, in milliseconds (None for a caller who sees only some
    /// rows or fields: it grows with what they can't see).
    pub millis: Option<f64>,
}

/// How a batch reaches `commit_inner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitMode {
    /// A write on this hex: through the whole pipeline.
    Local,
    /// From the Overseer: applied as it was committed there.
    Replicated,
    /// A prepared transaction's batch, processed when it was prepared.
    Prepared,
    /// Documents a slice move writes as they are (see `moves`): on the Overseer, without
    /// the pipeline or the placement, fence and unique checks; acknowledged like any write.
    Moved,
}

/// One operation in an atomic commit.
#[derive(Clone)]
pub(crate) struct BatchItem {
    pub(crate) key: DocKey,
    pub(crate) op: WalOp,
    /// If set, the commit fails unless the document's newest version has this
    /// sequence number (0 = no version exists).
    pub(crate) expected_seq: Option<u64>,
}

/// A merge-patch: `Some` sets a field, `None` removes it.
type Changes = Vec<(String, Option<FieldValue>)>;

enum Modification {
    Replace(CompactFields),
    Patch(Changes),
}

enum IdempotencyLookup {
    Absent { seq: u64 },
    /// The stored result, and the sequence number of the idempotency record.
    Replay(Value, u64),
}

pub(crate) struct InflightGuard<'a> {
    engine: &'a HexDBEngine,
    key: String,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.engine.inflight.lock().unwrap().remove(&self.key);
    }
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    EngineError::Invalid(message.into()).into()
}

fn object_fields(json: &Value, what: &str) -> Result<CompactFields> {
    let Value::Object(map) = json else {
        return Err(invalid(format!("{}: expected a JSON object.", what)));
    };
    Ok(map
        .iter()
        .filter(|(k, _)| !is_reserved_field(k))
        .map(|(k, v)| (k.clone(), FieldValue::from_json(v)))
        .collect())
}

fn patch_changes(json: &Value, what: &str) -> Result<Changes> {
    let Value::Object(map) = json else {
        return Err(invalid(format!("{}: expected a JSON object.", what)));
    };
    Ok(map
        .iter()
        .filter(|(k, _)| !is_reserved_field(k))
        .map(|(k, v)| (k.clone(), if v.is_null() { None } else { Some(FieldValue::from_json(v)) }))
        .collect())
}

/// Apply a merge-patch. Returns true if anything changed.
fn apply_changes(data: &mut CompactFields, changes: &Changes) -> bool {
    let mut changed = false;
    for (k, v) in changes {
        match v {
            Some(v) => {
                if data.get(k) != Some(v) {
                    data.insert(k.clone(), v.clone());
                    changed = true;
                }
            }
            None => changed |= data.remove(k).is_some(),
        }
    }
    changed
}

fn check_bulk_size(len: usize) -> Result<()> {
    if len == 0 {
        return Err(invalid("The request contains no documents."));
    }
    if len > MAX_BULK_ITEMS {
        return Err(invalid(format!(
            "At most {} documents can be written in one request; got {}.",
            MAX_BULK_ITEMS, len
        )));
    }
    Ok(())
}

fn not_found_ids(tess: &str, missing: &[String]) -> anyhow::Error {
    let shown: Vec<&str> = missing.iter().take(10).map(String::as_str).collect();
    let more = if missing.len() > shown.len() { format!(" and {} more", missing.len() - shown.len()) } else { String::new() };
    EngineError::NotFound(format!(
        "{} document(s) not found in '{}': {}{}.",
        missing.len(),
        tess,
        shown.join(", "),
        more
    ))
    .into()
}

/// A document's fields as one JSON object.
fn fields_json(fields: &CompactFields) -> Value {
    Value::Object(fields.iter().map(|(k, v)| (k.clone(), v.to_json())).collect())
}

fn outside_scope(tess: &str) -> anyhow::Error {
    EngineError::Forbidden(format!("The document would be outside what your role may write in '{}'.", tess)).into()
}

fn validate_tess(tess: &str) -> Result<()> {
    validate_tessellation_name(tess).map_err(|e| invalid(e.to_string()))
}

impl HexDBEngine {
    // -----------------------------------------------------------------------
    // Reads
    // -----------------------------------------------------------------------

    /// Visible documents in a tessellation in ID order, starting after `after`.
    pub async fn list_documents(&self, tess: &str, after: Option<Ulid>, limit: usize) -> Result<ListPage> {
        // One extra ID tells whether there's a next page.
        let ids = self.readable_ids_after(tess, after, limit.saturating_add(1)).await;

        let mut documents = Vec::new();
        let mut next = None;
        for id in ids {
            if documents.len() == limit {
                next = documents.last().map(|d: &Document| d.id);
                break;
            }
            if let Some(doc) = self.read_latest(&DocKey::new(tess, id)).await?.0 {
                documents.push(doc);
            }
        }
        Ok(ListPage { documents, next })
    }

    /// Documents matching a filter, optionally sorted, one page at a time.
    /// Without `sort`, results are in ID order and `next` can be passed as
    /// `after` for the following page; with `sort`, page with `offset`.
    pub async fn query_documents(&self, tess: &str, query: &DocumentQuery) -> Result<QueryPage> {
        let started = std::time::Instant::now();
        // The caller's role may see only some documents and fields.
        let scope = self.caller_scope(tess, Action::Read);
        let page = if scope.is_full() {
            self.query_documents_inner(tess, query).await?
        } else {
            let sort: Vec<&str> = query.sort.iter().map(|k| k.field.as_str()).collect();
            self.check_scope_fields(tess, &scope, &query.filter, &sort)?;
            let narrowed = DocumentQuery { filter: scope.narrow(&query.filter), ..query.clone() };
            let mut page = self.query_documents_inner(tess, &narrowed).await?;
            page.documents = page.documents.into_iter().map(|d| scope.mask(d)).collect();
            // How many documents were read would reveal how many the caller can't see.
            page.scanned = page.total.unwrap_or(page.documents.len());
            page
        };
        let mut page = page;
        let millis = started.elapsed().as_secs_f64() * 1000.0;
        if !tess.starts_with('_') && !self.is_system_tessellation(tess) {
            let shape = crate::advisor::Shape::of(&query.filter, &query.sort);
            // The estimate comes from earlier runs of the shape, before this one counts. Only a
            // caller who sees every row and field gets it and the time: both count rows they
            // can't see (and the history, other callers' queries).
            if scope.is_full() {
                page.estimated_rows = if shape.is_empty() { Some(self.cached_count(tess).await as u64) } else { self.query_stats.estimate(tess, &shape) };
            }
            let matched = page.total.unwrap_or(page.documents.len());
            self.query_stats.record(tess, shape, page.scanned, matched, millis, &page.indexes);
        }
        page.millis = scope.is_full().then_some(millis);
        Ok(page)
    }

    pub(crate) async fn query_documents_inner(&self, tess: &str, query: &DocumentQuery) -> Result<QueryPage> {
        self.queries_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if query.after.is_some() && !query.sort.is_empty() {
            return Err(invalid("after can't be combined with sort; use offset to page sorted results."));
        }
        // No filter and no sort: read just the page, in ID order. The total
        // comes from the cached count.
        if query.filter.is_empty() && query.sort.is_empty() {
            let want = query.offset.saturating_add(query.limit).saturating_add(1);
            let ids = self.readable_ids_after(tess, query.after, want).await;
            let scanned = ids.len();
            let mut documents = Vec::new();
            let mut more = false;
            for id in ids.into_iter().skip(query.offset) {
                if documents.len() == query.limit {
                    more = true;
                    break;
                }
                if let Some(doc) = self.read_latest(&DocKey::new(tess, id)).await?.0 {
                    documents.push(doc);
                }
            }
            let next = if more { documents.last().map(|d| d.id) } else { None };
            let total = if query.with_total { Some(self.count_documents(tess).await?) } else { None };
            return Ok(QueryPage { documents, total, next, indexes: Vec::new(), scanned, index_entries: 0, path: "id order", ..Default::default() });
        }

        let (filter, plan) = self.prepare_filter(tess, &query.filter);

        // Sorted by a field with an index: walk the index in order and stop
        // once the page is full. With a filter that only pays off when the
        // total isn't needed (counting it reads every match anyway).
        if !query.sort.is_empty() && query.after.is_none() && (query.filter.is_empty() || !query.with_total) {
            if let Some(page) = self.query_sorted_by_index(tess, query, &filter, plan.as_ref()).await? {
                return Ok(page);
            }
        }

        // Filtered, in ID order, without a total: stop once the page is full.
        if query.sort.is_empty() && !query.with_total {
            let indexes = plan.as_ref().map(|p| p.indexes.clone()).unwrap_or_default();
            let index_entries = plan.as_ref().map_or(0, |p| p.candidates.len());
            let ids = self.candidate_ids(tess, plan, query.after).await;
            let want = query.offset.saturating_add(query.limit).saturating_add(1);
            let (mut matched, mut scanned) = (Vec::new(), 0);
            for id in ids {
                if matched.len() == want {
                    break;
                }
                scanned += 1;
                if let Some(doc) = self.read_latest(&DocKey::new(tess, id)).await?.0 {
                    if filter.matches(&doc) {
                        matched.push(doc);
                    }
                }
            }
            let more = matched.len() > query.offset + query.limit;
            let documents: Vec<Document> = matched.into_iter().skip(query.offset).take(query.limit).collect();
            let next = if more { documents.last().map(|d| d.id) } else { None };
            let path = if indexes.is_empty() { "full scan" } else { "index lookup" };
            return Ok(QueryPage { documents, total: None, next, indexes, scanned, index_entries, path, ..Default::default() });
        }

        let indexes = plan.as_ref().map(|p| p.indexes.clone()).unwrap_or_default();
        let index_entries = plan.as_ref().map_or(0, |p| p.candidates.len());
        // Every candidate is checked so `total` covers all pages; `after`
        // only decides where the returned page starts.
        let ids = self.candidate_ids(tess, plan, None).await;
        let scanned = ids.len();

        let mut matched = Vec::new();
        for id in ids {
            if let Some(doc) = self.read_latest(&DocKey::new(tess, id)).await?.0 {
                if filter.matches(&doc) {
                    matched.push(doc);
                }
            }
        }
        let total = matched.len();
        sort_documents(&mut matched, &query.sort);

        let start = match query.after {
            Some(after) => matched.partition_point(|d| d.id <= after),
            None => 0,
        };
        let remaining = matched.len() - start;
        let documents: Vec<Document> = matched.into_iter().skip(start + query.offset).take(query.limit).collect();
        let next = if query.sort.is_empty() && query.offset + documents.len() < remaining {
            documents.last().map(|d| d.id)
        } else {
            None
        };
        let path = if indexes.is_empty() { "full scan" } else { "index lookup" };
        Ok(QueryPage { documents, total: Some(total), next, indexes, scanned, index_entries, path, ..Default::default() })
    }

    /// IDs to read for a query, in ID order: the planner's candidates, or
    /// every visible document.
    async fn candidate_ids(&self, tess: &str, plan: Option<crate::index::Plan>, after: Option<Ulid>) -> Vec<Ulid> {
        let mut ids = self.candidate_ids_all(tess, plan, after).await;
        if let Some(mask) = self.readable_slices(tess) {
            ids.retain(|id| crate::slicing::holds(mask, crate::slicing::slice_of(tess, *id)));
        }
        ids
    }

    async fn candidate_ids_all(&self, tess: &str, plan: Option<crate::index::Plan>, after: Option<Ulid>) -> Vec<Ulid> {
        match plan {
            Some(plan) => plan.candidates.into_iter().filter(|id| after.is_none_or(|a| *id > a)).collect(),
            None => {
                let mut ids: Vec<Ulid> = self
                    .versions(tess)
                    .await
                    .into_iter()
                    .filter(|(id, v)| v.visible() && after.is_none_or(|a| *id > a))
                    .map(|(id, _)| id)
                    .collect();
                ids.sort();
                ids
            }
        }
    }

    /// Every visible document matching a filter, in ID order (using indexes).
    pub async fn matching_documents(&self, tess: &str, filter: &Filter) -> Result<Vec<Document>> {
        let (filter, plan) = self.prepare_filter(tess, filter);
        let ids = self.candidate_ids(tess, plan, None).await;
        let mut matched = Vec::new();
        for id in ids {
            if let Some(doc) = self.read_latest(&DocKey::new(tess, id)).await?.0 {
                if filter.matches(&doc) {
                    matched.push(doc);
                }
            }
        }
        Ok(matched)
    }

    /// Like `matching_documents`, but always reads every document (no indexes).
    pub(crate) async fn matching_documents_scan(&self, tess: &str, filter: &Filter) -> Result<Vec<Document>> {
        let ids = self.candidate_ids(tess, None, None).await;
        let mut matched = Vec::new();
        for id in ids {
            if let Some(doc) = self.read_latest(&DocKey::new(tess, id)).await?.0 {
                if filter.matches(&doc) {
                    matched.push(doc);
                }
            }
        }
        Ok(matched)
    }

    /// Group and summarize the documents that match the aggregation's filter.
    pub async fn aggregate(&self, tess: &str, aggregation: &crate::aggregate::Aggregation) -> Result<crate::aggregate::AggregateResult> {
        self.queries_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let started = std::time::Instant::now();
        let scope = self.caller_scope(tess, Action::Read);
        let narrowed;
        let mut aggregation = aggregation;
        if !scope.is_full() {
            let mut fields: Vec<&str> = aggregation.group_by.iter().map(String::as_str).collect();
            fields.extend(aggregation.aggregates.iter().filter_map(|a| a.field.as_deref()));
            self.check_scope_fields(tess, &scope, &aggregation.filter, &fields)?;
            narrowed = crate::aggregate::Aggregation { filter: scope.narrow(&aggregation.filter), ..aggregation.clone() };
            aggregation = &narrowed;
        }
        let (filter, plan) = self.prepare_filter(tess, &aggregation.filter);
        let indexes = plan.as_ref().map(|p| p.indexes.clone()).unwrap_or_default();
        let ids = self.candidate_ids(tess, plan, None).await;
        let scanned = ids.len();
        let keys: Vec<DocKey> = ids.into_iter().map(|id| DocKey::new(tess, id)).collect();
        let documents: Vec<std::sync::Arc<Document>> = self.read_latest_many(&keys).await?.into_iter().flatten().filter(|doc| filter.matches(doc)).collect();
        let shape = crate::advisor::Shape::of(&aggregation.filter, &[]);
        self.query_stats.record(tess, shape, scanned, documents.len(), started.elapsed().as_secs_f64() * 1000.0, &indexes);
        aggregation.run(documents.iter().map(|d| d.as_ref()))
    }

    /// Number of documents matching a filter.
    pub async fn count_matching(&self, tess: &str, filter: &Filter) -> Result<usize> {
        if filter.is_empty() && self.caller_scope(tess, Action::Read).filter.is_none() {
            return self.count_documents(tess).await;
        }
        let query = DocumentQuery { filter: filter.clone(), limit: 0, ..DocumentQuery::default() };
        Ok(self.query_documents(tess, &query).await?.total.unwrap_or(0))
    }

    // -----------------------------------------------------------------------
    // Writes
    // -----------------------------------------------------------------------

    /// Insert one JSON object as a new document. `ttl` is an expiry time in epoch milliseconds.
    pub async fn insert_json(&self, tess: &str, json: Value, ttl: Option<i64>) -> Result<Document> {
        let mut docs = self.insert_documents(tess, vec![json], ttl, None).await?.value;
        Ok(docs.remove(0))
    }

    /// Insert documents atomically: all are stored or none are. IDs are
    /// assigned by the server; `id` and `_expires_at` fields in the input are ignored.
    pub async fn insert_documents(
        &self,
        tess: &str,
        docs: Vec<Value>,
        ttl: Option<i64>,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<Vec<Document>>> {
        validate_tess(tess)?;
        check_bulk_size(docs.len())?;
        let fields: Vec<CompactFields> = docs
            .iter()
            .enumerate()
            .map(|(i, json)| object_fields(json, &format!("documents[{}]", i)))
            .collect::<Result<_>>()?;
        self.ensure_tessellation(tess)
            .map_err(|e| at_stage(e, "creating or loading the tessellation"))?;

        let fields = &fields;
        self.run_write(idem, move || Box::pin(self.plan_insert(tess, fields, ttl))).await
    }

    /// Insert or replace documents by key fields (for example an ID from
    /// another system): a document whose key fields equal an existing
    /// document's replaces it, keeping that document's ID; the rest are
    /// inserted. Atomic. Upserts on one hex are serialized; a unique index on
    /// the key fields also guards against duplicates from concurrent writers.
    pub async fn upsert_documents(
        &self,
        tess: &str,
        key: &[String],
        docs: Vec<Value>,
        ttl: Option<i64>,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<UpsertSummary>> {
        validate_tess(tess)?;
        check_bulk_size(docs.len())?;
        if key.is_empty() || key.len() > 4 || key.iter().any(|k| k.is_empty() || k == "id" || k.starts_with('_')) {
            return Err(invalid("key: 1-4 field names (not id or fields starting with '_')."));
        }
        let paths: Vec<Vec<String>> = key.iter().map(|k| k.split('.').map(String::from).collect()).collect();
        let mut seen = HashSet::new();
        let mut prepared = Vec::with_capacity(docs.len());
        for (i, json) in docs.iter().enumerate() {
            let what = format!("documents[{}]", i);
            let fields = object_fields(json, &what)?;
            let mut condition = serde_json::Map::new();
            for (name, path) in key.iter().zip(&paths) {
                let values = crate::filter::resolve(json, path);
                match values.as_slice() {
                    [value] if !value.is_null() && !value.is_array() && !value.is_object() => {
                        condition.insert(name.clone(), (*value).clone());
                    }
                    _ => return Err(invalid(format!("{}: key field '{}' must be present with a single scalar value.", what, name))),
                }
            }
            if !seen.insert(Value::Object(condition.clone()).to_string()) {
                return Err(invalid(format!("{}: another document in this request has the same key.", what)));
            }
            let described = Value::Object(condition.clone()).to_string();
            prepared.push((Filter::parse(&Value::Object(condition))?, fields, described));
        }
        self.ensure_tessellation(tess)?;
        // On a split lattice, each key is looked up through its unique index's reservation
        // and the upsert runs as one transaction (see `unique::upsert_across`).
        if !self.partition_map().is_single() {
            return Box::pin(self.upsert_across(tess, key, &docs, ttl, idem)).await;
        }
        let _serial = self.upsert_lock.lock().await;
        let prepared = &prepared;
        self.run_write(idem, move || Box::pin(self.plan_upsert(tess, prepared, ttl))).await
    }

    async fn plan_upsert(&self, tess: &str, prepared: &[(Filter, CompactFields, String)], ttl: Option<i64>) -> Result<(Vec<BatchItem>, UpsertSummary)> {
        let mut summary = UpsertSummary::default();
        let mut items = Vec::with_capacity(prepared.len());
        let write = self.caller_scope(tess, Action::Write);
        for (filter, fields, described) in prepared {
            let matches = self.matching_documents(tess, filter).await?;
            if matches.len() > 1 {
                return Err(EngineError::Conflict(format!(
                    "{} documents in '{}' have the key {}; an upsert key must identify one document.",
                    matches.len(),
                    tess,
                    described
                ))
                .into());
            }
            let doc = match matches.into_iter().next() {
                Some(existing) => {
                    if !write.allows(&existing) {
                        return Err(EngineError::Conflict(format!("A document with the key {} exists in '{}' outside what your role may change.", described, tess)).into());
                    }
                    write.check_replace(&fields_json(fields), Some(&existing))?;
                    let key = DocKey::new(tess, existing.id);
                    let (_, seq) = self.read_latest(&key).await?;
                    summary.replaced += 1;
                    let mut doc = Document { id: existing.id, tessellation: tess.to_string(), data: fields.clone(), ttl: ttl.or(existing.ttl) };
                    write.restore_hidden(&mut doc, &existing);
                    if !write.allows(&doc) {
                        return Err(outside_scope(tess));
                    }
                    doc.with_expected(seq, &mut items)
                }
                None => {
                    write.check_change(None, &fields_json(fields), fields.keys().map(String::as_str))?;
                    summary.inserted += 1;
                    let doc = Document { id: self.new_document_id(tess), tessellation: tess.to_string(), data: fields.clone(), ttl };
                    if !write.allows(&doc) {
                        return Err(outside_scope(tess));
                    }
                    doc.with_expected(0, &mut items)
                }
            };
            summary.ids.push(doc.to_string());
        }
        self.run_before_triggers(&mut items).await?;
        Ok((items, summary))
    }

    /// Replace the fields of one document. The TTL is kept unless a new one is given.
    pub async fn replace_document(
        &self,
        tess: &str,
        id: &str,
        json: Value,
        ttl: Option<i64>,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<Document>> {
        let idem = idem.map(|k| k.for_document(tess, id));
        let outcome = self.replace_documents(tess, vec![(id.to_string(), json)], ttl, idem).await?;
        Ok(outcome.map(|mut docs| docs.remove(0)))
    }

    /// Merge fields into one document (a `null` field removes it).
    pub async fn patch_document(
        &self,
        tess: &str,
        id: &str,
        json: Value,
        ttl: Option<i64>,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<Document>> {
        let idem = idem.map(|k| k.for_document(tess, id));
        let outcome = self.patch_documents(tess, vec![(id.to_string(), json)], ttl, idem).await?;
        Ok(outcome.map(|mut docs| docs.remove(0)))
    }

    /// Replace several documents atomically. Fails with NotFound, writing nothing,
    /// if any of them doesn't exist.
    pub async fn replace_documents(
        &self,
        tess: &str,
        items: Vec<(String, Value)>,
        ttl: Option<i64>,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<Vec<Document>>> {
        let targets = self.parse_targets(tess, items, |json, what| Ok(Modification::Replace(object_fields(json, what)?)))?;
        let targets = &targets;
        self.run_write(idem, move || Box::pin(self.plan_modify(tess, targets, ttl))).await
    }

    /// Merge-patch several documents atomically (a `null` field removes it).
    /// Fails with NotFound, writing nothing, if any of them doesn't exist.
    pub async fn patch_documents(
        &self,
        tess: &str,
        items: Vec<(String, Value)>,
        ttl: Option<i64>,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<Vec<Document>>> {
        let targets = self.parse_targets(tess, items, |json, what| Ok(Modification::Patch(patch_changes(json, what)?)))?;
        let targets = &targets;
        self.run_write(idem, move || Box::pin(self.plan_modify(tess, targets, ttl))).await
    }

    /// Delete a document. The value is false if it didn't exist.
    pub async fn delete_document(&self, tess: &str, id: &str, idem: Option<IdempotencyKey>) -> Result<Outcome<bool>> {
        validate_tess(tess)?;
        let idem = idem.map(|k| k.for_document(tess, id));
        let Ok(id) = Ulid::from_string(id) else {
            return Ok(Outcome { value: false, replayed: false });
        };
        self.run_write(idem, move || Box::pin(self.plan_delete(tess, id))).await
    }

    /// Merge-patch every document matching `filter` (see [`crate::filter`]).
    /// A missing or empty filter, which matches every document, needs `all`. Atomic.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_where(
        &self,
        tess: &str,
        filter: &Value,
        update: &Value,
        ttl: Option<i64>,
        all: bool,
        idem: Option<IdempotencyKey>,
    ) -> Result<Outcome<UpdateSummary>> {
        validate_tess(tess)?;
        super::deletes::require_filter(filter, all, "update", tess)?;
        let filter = Filter::parse(filter)?;
        let changes = patch_changes(update, "update")?;
        if changes.is_empty() && ttl.is_none() {
            return Err(invalid("update: nothing to change."));
        }

        let (filter, changes) = (&filter, &changes);
        self.run_write(idem, move || Box::pin(self.plan_update_where(tess, filter, changes, ttl))).await
    }

    // -----------------------------------------------------------------------
    // Planning
    // -----------------------------------------------------------------------

    fn parse_targets(
        &self,
        tess: &str,
        items: Vec<(String, Value)>,
        parse: impl Fn(&Value, &str) -> Result<Modification>,
    ) -> Result<Vec<(Ulid, String, Modification)>> {
        validate_tess(tess)?;
        check_bulk_size(items.len())?;
        let mut seen = HashSet::new();
        let mut targets = Vec::with_capacity(items.len());
        for (i, (id_str, json)) in items.into_iter().enumerate() {
            let what = format!("documents[{}]", i);
            let id = Ulid::from_string(&id_str).unwrap_or(Ulid::nil());
            if !seen.insert(id_str.clone()) {
                return Err(invalid(format!("{}: document {} appears more than once.", what, id_str)));
            }
            targets.push((id, id_str, parse(&json, &what)?));
        }
        Ok(targets)
    }

    async fn plan_insert(&self, tess: &str, fields: &[CompactFields], ttl: Option<i64>) -> Result<(Vec<BatchItem>, Vec<Document>)> {
        let write = self.caller_scope(tess, Action::Write);
        if write.protects_fields() {
            for data in fields {
                write.check_change(None, &fields_json(data), data.keys().map(String::as_str))?;
            }
        }
        let mut items = self.plan_insert_unchecked(tess, fields, ttl);
        self.run_before_triggers(&mut items).await?;
        let (items, docs) = self.stored_forms(items).await?;
        for doc in &docs {
            if !write.allows(doc) {
                return Err(outside_scope(tess));
            }
        }
        let read = self.caller_scope(tess, Action::Read);
        Ok((items, docs.into_iter().map(|d| read.mask(d)).collect()))
    }

    fn plan_insert_unchecked(&self, tess: &str, fields: &[CompactFields], ttl: Option<i64>) -> Vec<BatchItem> {
        fields
            .iter()
            .map(|data| {
                let doc = Document { id: self.new_document_id(tess), tessellation: tess.to_string(), data: data.clone(), ttl };
                BatchItem { key: DocKey::new(tess, doc.id), op: WalOp::Put(doc), expected_seq: None }
            })
            .collect()
    }

    /// Apply the tessellation's schema now (validation, defaults, the
    /// `_schema` stamp) so the response shows exactly what is stored. The
    /// commit applies it again, which changes nothing.
    async fn stored_forms(&self, mut items: Vec<BatchItem>) -> Result<(Vec<BatchItem>, Vec<Document>)> {
        self.guard_file_writes(&mut items).await.map_err(|e| at_stage(e, "checking file writes"))?;
        self.apply_schemas(&mut items).await?;
        // Answers (and idempotency records) show tokens, as stored, never the values.
        self.tokenize_items(&mut items).await?;
        // The caller's documents only: the vault entries tokenizing added are
        // committed with them, under internal rules, but aren't the caller's to
        // be checked against their row filter or returned (HDB-13).
        let docs = items
            .iter()
            .filter_map(|item| match &item.op {
                WalOp::Put(doc) if doc.tessellation != crate::tokens::VAULT_TESSELLATION => Some(doc.clone()),
                _ => None,
            })
            .collect();
        Ok((items, docs))
    }

    async fn plan_modify(
        &self,
        tess: &str,
        targets: &[(Ulid, String, Modification)],
        ttl: Option<i64>,
    ) -> Result<(Vec<BatchItem>, Vec<Document>)> {
        let mut items = Vec::with_capacity(targets.len());
        let mut missing = Vec::new();
        let (read, write) = (self.caller_scope(tess, Action::Read), self.caller_scope(tess, Action::Write));

        for (id, id_str, modification) in targets {
            let key = DocKey::new(tess, *id);
            let (current, seq) = if id.is_nil() { (None, 0) } else { self.read_latest(&key).await? };
            // Documents the caller can't see don't exist for them.
            let Some(mut doc) = current.filter(|d| read.allows(d)) else {
                missing.push(id_str.clone());
                continue;
            };
            if !write.allows(&doc) {
                return Err(outside_scope(tess));
            }
            match modification {
                Modification::Replace(fields) => {
                    write.check_replace(&fields_json(fields), Some(&doc))?;
                    let old = doc.clone();
                    doc.data = fields.clone();
                    write.restore_hidden(&mut doc, &old);
                }
                Modification::Patch(changes) => {
                    let old = write.protects_fields().then(|| doc.clone());
                    apply_changes(&mut doc.data, changes);
                    if let Some(old) = old {
                        write.check_change(Some(&old), &fields_json(&doc.data), changes.iter().map(|(k, _)| k.as_str()))?;
                    }
                }
            }
            if ttl.is_some() {
                doc.ttl = ttl;
            }
            items.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
        }

        if !missing.is_empty() {
            return Err(not_found_ids(tess, &missing));
        }
        self.run_before_triggers(&mut items).await?;
        let (items, docs) = self.stored_forms(items).await?;
        if docs.iter().any(|d| !write.allows(d)) {
            return Err(outside_scope(tess));
        }
        Ok((items, docs.into_iter().map(|d| read.mask(d)).collect()))
    }

    async fn plan_delete(&self, tess: &str, id: Ulid) -> Result<(Vec<BatchItem>, bool)> {
        let key = DocKey::new(tess, id);
        let (current, seq) = self.read_latest(&key).await?;
        let Some(doc) = current.filter(|d| self.caller_scope(tess, Action::Read).allows(d)) else {
            return Ok((Vec::new(), false));
        };
        if !self.caller_scope(tess, Action::Write).allows(&doc) {
            return Err(outside_scope(tess));
        }
        let op = WalOp::Delete { tessellation: tess.to_string(), id };
        let mut items = vec![BatchItem { key, op, expected_seq: Some(seq) }];
        self.run_before_triggers(&mut items).await?;
        Ok((items, true))
    }

    async fn plan_update_where(
        &self,
        tess: &str,
        filter: &Filter,
        changes: &Changes,
        ttl: Option<i64>,
    ) -> Result<(Vec<BatchItem>, UpdateSummary)> {
        let write = self.caller_scope(tess, Action::Write);
        let read = self.caller_scope(tess, Action::Read);
        if !write.is_full() || !read.is_full() {
            self.check_scope_fields(tess, &read, filter, &[])?;
            write.check_writable(changes.iter().map(|(k, _)| k.as_str()))?;
        }
        // Only documents the caller can see and change.
        let filter = &read.narrow(&write.narrow(filter));
        let (filter, plan) = self.prepare_filter(tess, filter);
        let filter = &filter;
        let ids = self.candidate_ids(tess, plan, None).await;

        let mut summary = UpdateSummary::default();
        let mut items = Vec::new();
        for id in ids {
            let key = DocKey::new(tess, id);
            let (Some(mut doc), seq) = self.read_latest(&key).await? else { continue };

            if !filter.matches(&doc) {
                continue;
            }
            summary.matched += 1;

            let before = (!write.is_full()).then(|| doc.clone());
            let mut changed = apply_changes(&mut doc.data, changes);
            if let Some(before) = &before {
                write.check_transition(before, &doc.data_json())?;
            }
            if ttl.is_some() && doc.ttl != ttl {
                doc.ttl = ttl;
                changed = true;
            }
            if changed {
                summary.modified += 1;
                if summary.modified > MAX_UPDATE_MATCHES {
                    return Err(invalid(format!(
                        "The update would modify more than {} documents; narrow the filter.",
                        MAX_UPDATE_MATCHES
                    )));
                }
                if !write.allows(&doc) {
                    return Err(outside_scope(tess));
                }
                items.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) });
            }
        }
        self.run_before_triggers(&mut items).await?;
        Ok((items, summary))
    }

    // -----------------------------------------------------------------------
    // Idempotency and commit
    // -----------------------------------------------------------------------

    /// Plan and commit a write, retrying on concurrent modification, with
    /// optional idempotency.
    pub(crate) async fn run_write<'a, T>(
        &'a self,
        idem: Option<IdempotencyKey>,
        plan: impl Fn() -> BoxFuture<'a, Result<(Vec<BatchItem>, T)>>,
    ) -> Result<Outcome<T>>
    where
        T: Serialize + DeserializeOwned,
    {
        let _guard = match &idem {
            Some(k) => {
                self.ensure_system_tessellation(IDEMPOTENCY_TESSELLATION)
                    .map_err(|e| at_stage(e, "creating or loading the idempotency tessellation"))?;
                Some(self.acquire_inflight(&k.key)?)
            }
            None => None,
        };

        for _ in 0..MAX_WRITE_RETRIES {
            let mut idem_seq = 0;
            if let Some(k) = &idem {
                match self
                    .idempotency_lookup(k)
                    .await
                    .map_err(|e| at_stage(e, "looking up the idempotency record"))?
                {
                    IdempotencyLookup::Replay(result, seq) => {
                        let result = self.replay_result(result, seq).await?;
                        let value = serde_json::from_value(result)
                            .map_err(|e| anyhow!("Stored idempotent result is unreadable: {}", e))?;
                        return Ok(Outcome { value, replayed: true });
                    }
                    IdempotencyLookup::Absent { seq } => idem_seq = seq,
                }
            }

            let (mut items, value) = plan().await.map_err(|e| at_stage(e, "planning the write"))?;
            if let Some(k) = &idem {
                items.push(
                    self.idempotency_item(k, &value, idem_seq)
                        .map_err(|e| at_stage(e, "building the idempotency record"))?,
                );
            }
            if self.commit(items).await.map_err(|e| at_stage(e, "committing the write"))? {
                return Ok(Outcome { value, replayed: false });
            }
        }
        Err(EngineError::Conflict("The documents are being modified concurrently; try again.".into()).into())
    }

    /// The stored result for an idempotency key, if this exact request already
    /// succeeded. Errors if the key was used with a different request.
    pub(crate) async fn replayed<T: DeserializeOwned>(&self, k: &IdempotencyKey) -> Result<Option<T>> {
        match self.idempotency_lookup(k).await? {
            IdempotencyLookup::Replay(result, seq) => Ok(Some(
                serde_json::from_value(self.replay_result(result, seq).await?).map_err(|e| anyhow!("Stored idempotent result is unreadable: {}", e))?,
            )),
            IdempotencyLookup::Absent { .. } => Ok(None),
        }
    }

    pub(crate) fn acquire_inflight(&self, key: &str) -> Result<InflightGuard<'_>> {
        if !self.inflight.lock().unwrap().insert(key.to_string()) {
            return Err(EngineError::Conflict(
                "A request with this Idempotency-Key is already in progress.".into(),
            )
            .into());
        }
        Ok(InflightGuard { engine: self, key: key.to_string() })
    }

    /// A stored result as a replay may return it now. The write isn't run
    /// again, but what's returned is held to today's rules:
    /// - with `replication.min_acks`, the original commit (its idempotency
    ///   record, `seq`) must have reached the replicas, as the first attempt
    ///   required; a retry gets the same replication timeout until it has;
    /// - the documents in it are shown as the caller may see them now (their
    ///   current row filters, hidden and masked fields), and one the caller may
    ///   no longer read refuses the replay.
    pub(crate) async fn replay_result(&self, mut stored: Value, seq: u64) -> Result<Value> {
        self.wait_for_acks(seq, &[IDEMPOTENCY_TESSELLATION]).await?;
        self.project_replayed(&mut stored)?;
        Ok(stored)
    }

    /// Apply the caller's current read scope to every document in a stored result:
    /// whole documents (`{"id", "tessellation", "json"}`) and transaction results
    /// (`{"tessellation", "document"}`), wherever they are in it.
    fn project_replayed(&self, value: &mut Value) -> Result<()> {
        let gone = || -> anyhow::Error { EngineError::Forbidden("The result of this earlier request includes a document your role can no longer read.".into()).into() };
        match value {
            Value::Array(items) => items.iter_mut().try_for_each(|item| self.project_replayed(item)),
            Value::Object(map) => {
                let tess = map.get("tessellation").and_then(Value::as_str).map(String::from);
                if let Some(tess) = tess {
                    let scope = self.caller_scope(&tess, Action::Read);
                    if !scope.is_full() {
                        // A stored document: its fields under "json".
                        if map.get("json").is_some_and(Value::is_object) && map.get("id").is_some_and(Value::is_string) {
                            let doc: Document = serde_json::from_value(Value::Object(map.clone())).map_err(|e| anyhow!("Stored idempotent result is unreadable: {}", e))?;
                            if !scope.allows(&doc) {
                                return Err(gone());
                            }
                            if let Some(json) = map.get_mut("json") {
                                scope.mask_json(json);
                            }
                            return Ok(());
                        }
                        // A transaction's result: the document as the API returns it.
                        if let Some(document) = map.get_mut("document").filter(|d| d.is_object()) {
                            let fields: serde_json::Map<String, Value> = document.as_object().map(|m| m.iter().filter(|(k, _)| k.as_str() != "id" && !k.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
                            let doc = Document { id: Ulid::nil(), tessellation: tess.clone(), data: crate::document::infer_fields_from_json(&Value::Object(fields)), ttl: None };
                            if !scope.allows(&doc) {
                                return Err(gone());
                            }
                            scope.mask_json(document);
                            return Ok(());
                        }
                    }
                }
                map.values_mut().try_for_each(|v| self.project_replayed(v))
            }
            _ => Ok(()),
        }
    }

    /// The stored result for an idempotency key (if this request already
    /// succeeded) and the record's version, for `expected_seq`.
    pub(crate) async fn idempotency_lookup_seq(&self, k: &IdempotencyKey) -> Result<(Option<Value>, u64)> {
        Ok(match self.idempotency_lookup(k).await? {
            IdempotencyLookup::Replay(result, seq) => (Some(self.replay_result(result, seq).await?), seq),
            IdempotencyLookup::Absent { seq } => (None, seq),
        })
    }

    async fn idempotency_lookup(&self, k: &IdempotencyKey) -> Result<IdempotencyLookup> {
        let key = DocKey::new(IDEMPOTENCY_TESSELLATION, k.doc_id());
        let (doc, seq) = self.read_latest(&key).await?;
        let Some(doc) = doc else { return Ok(IdempotencyLookup::Absent { seq }) };

        let data = doc.data_json();
        if data.get("key").and_then(Value::as_str) != Some(k.key.as_str()) {
            // A different key with the same hash (vanishingly unlikely); treat as unused.
            return Ok(IdempotencyLookup::Absent { seq });
        }
        if data.get("fingerprint").and_then(Value::as_str) != Some(k.fingerprint.as_str()) {
            return Err(EngineError::Unprocessable(
                "This Idempotency-Key was already used with a different request.".into(),
            )
            .into());
        }
        Ok(IdempotencyLookup::Replay(data.get("result").cloned().unwrap_or(Value::Null), seq))
    }

    pub(crate) fn idempotency_item(&self, k: &IdempotencyKey, result: &impl Serialize, expected_seq: u64) -> Result<BatchItem> {
        let now = jiff::Timestamp::now().as_millisecond();
        let mut data = CompactFields::new();
        data.insert("key".into(), FieldValue::String(k.key.clone()));
        data.insert("fingerprint".into(), FieldValue::String(k.fingerprint.clone()));
        let mut result = serde_json::to_value(result)?;
        self.seal_nested_documents(&mut result);
        if k.compact {
            // Documents keep their ID and metadata; their fields are dropped.
            if let Value::Array(items) = &mut result {
                for item in items {
                    if let Some(data) = item.get_mut("data") {
                        *data = Value::Object(Default::default());
                    }
                }
            }
        }
        data.insert("result".into(), FieldValue::from_json(&result));
        data.insert("created".into(), FieldValue::Integer(now));
        let slice = k.slice.unwrap_or_else(|| crate::slicing::slice_of(IDEMPOTENCY_TESSELLATION, k.doc_id()));
        data.insert("slice".into(), FieldValue::Integer(slice as i64));

        let doc = Document {
            id: k.doc_id(),
            tessellation: IDEMPOTENCY_TESSELLATION.into(),
            data,
            ttl: Some(now + if k.key.starts_with(FORWARDED_KEY_PREFIX) { FORWARDED_IDEMPOTENCY_TTL_MILLIS } else { IDEMPOTENCY_TTL_MILLIS }),
        };
        Ok(BatchItem {
            key: DocKey::new(IDEMPOTENCY_TESSELLATION, doc.id),
            op: WalOp::Put(doc),
            expected_seq: Some(expected_seq),
        })
    }

    /// Apply operations atomically. Returns false, changing nothing, if any
    /// expected version no longer matches. Returns once the batch is durable.
    pub(crate) async fn commit(&self, items: Vec<BatchItem>) -> Result<bool> {
        Ok(self.commit_checked(items, &[]).await?.is_some())
    }

    /// Like `commit`, and also verify that `checks` (documents that were read
    /// but not written) still have the given versions. Returns the sequence
    /// number of the first item written (for a read-only batch, the next
    /// sequence number), or `None`, changing nothing, if any version changed.
    pub(crate) async fn commit_checked(&self, items: Vec<BatchItem>, checks: &[(DocKey, u64)]) -> Result<Option<u64>> {
        self.commit_with(items, checks, None).await
    }

    /// `commit_checked`, plus an optional trailing item built under the commit
    /// lock from the batch's first sequence number. Transactions use it to
    /// store an idempotency record that includes the versions being assigned.
    pub(crate) async fn commit_with(
        &self,
        items: Vec<BatchItem>,
        checks: &[(DocKey, u64)],
        trailer: Option<&(dyn Fn(u64) -> Result<BatchItem> + Sync)>,
    ) -> Result<Option<u64>> {
        self.commit_inner(items, checks, trailer, CommitMode::Local).await
    }

    /// Commit a prepared transaction's batch (see `prepared`): it went through the write
    /// pipeline (schemas, tokens, trash records, sealing) when it was prepared, so it's
    /// committed exactly as stored, with the version checks and holds of any commit.
    pub(crate) async fn commit_prepared(&self, items: Vec<BatchItem>) -> Result<Option<u64>> {
        self.commit_inner(items, &[], None, CommitMode::Prepared).await
    }

    /// The write pipeline a batch goes through before it's committed: deleted documents to
    /// the trash, file writes guarded, schemas applied, fields tokenized, enforced parents
    /// checked (their versions returned, to check under the lock) and masked fields sealed.
    /// A prepared transaction runs it when it's prepared, so the record holds what's committed.
    pub(crate) async fn process_batch(&self, items: &mut Vec<BatchItem>) -> Result<Vec<(DocKey, u64)>> {
        self.trash_deletes(items).await.map_err(|e| at_stage(e, "trashing the deleted documents"))?;
        self.guard_file_writes(items).await.map_err(|e| at_stage(e, "checking file writes"))?;
        if !super::deletes::is_restoring() {
            self.apply_schemas(items).await?;
        }
        self.tokenize_items(items).await?;
        let parent_checks = self.parent_checks(items).await?;
        self.seal_items(items);
        Ok(parent_checks)
    }

    /// Apply writes received from the Overseer: no write guard and no unique
    /// checks (the Overseer already enforced them, and a batch can pass
    /// through states that only look like duplicates).
    pub(crate) async fn commit_replicated(&self, items: Vec<BatchItem>) -> Result<()> {
        self.commit_inner(items, &[], None, CommitMode::Replicated).await.map(|_| ())
    }

    pub(super) async fn commit_inner(
        &self,
        items: Vec<BatchItem>,
        checks: &[(DocKey, u64)],
        trailer: Option<&(dyn Fn(u64) -> Result<BatchItem> + Sync)>,
        mode: CommitMode,
    ) -> Result<Option<u64>> {
        let replicated = mode == CommitMode::Replicated;
        // Applied as given: replicated, or copied by a slice move.
        let unchecked = replicated || mode == CommitMode::Moved;
        // Only a local write goes through the pipeline here; a replicated or prepared batch
        // already went through it.
        let process = mode == CommitMode::Local;
        if !replicated && (!items.is_empty() || trailer.is_some()) {
            self.ensure_writable()?;
        }
        if items.is_empty() && trailer.is_none() {
            let state = self.state.lock().await;
            for (key, expected) in checks {
                if self.current_seq(&state, key).await != *expected {
                    return Ok(None);
                }
            }
            return Ok(Some(state.next_seq));
        }
        if self.wal.has_failed() {
            bail!("Writes are disabled after a WAL failure. Check the disk and restart HexDB.");
        }
        if !unchecked {
            self.ensure_prepared_loaded().await.map_err(|e| at_stage(e, "reading the prepared transactions"))?;
        }
        {
            let mut seen = HashSet::new();
            if !items.iter().all(|i| seen.insert(&i.key)) {
                return Err(invalid("The same document appears more than once in one request."));
            }
        }

        // On a split lattice, a delete of documents with linked children runs as a transaction
        // across every partition (see `deletes::commit_linked_delete`). A participant's own
        // part, and a transaction being applied, aren't diverted again.
        if process && !super::deletes::cascade_planned() && super::prepared::applying().is_none() && self.linked_delete(&items) {
            if trailer.is_some() {
                return Err(EngineError::Conflict("cross_partition: an Idempotency-Key on a delete of documents with linked children isn't available on a split lattice yet; nothing was written.".into()).into());
            }
            return Box::pin(self.commit_linked_delete(items, checks)).await;
        }
        // An enforced link to a parent in another partition, or a unique value reserved in
        // another partition: a two-phase write that holds the parent and writes the
        // reservation there (see `deletes::foreign_parents`, `unique::unique_reservations`).
        // Reservations in this partition join this commit.
        let mut items = items;
        let mut reserved_checks = Vec::new();
        if process && !super::deletes::parents_held() && !super::deletes::cascade_planned() && super::prepared::applying().is_none() && !self.partition_map().is_single() {
            let net = super::coordinator::LatticeParticipants(self);
            let foreign = self.foreign_parents(&items, &net).await?;
            let mut reserved = self.unique_reservations(&items, &net).await?;
            let me = self.my_partition().unwrap_or(0);
            if !foreign.is_empty() || !reserved.only_in(me) {
                if trailer.is_some() {
                    return Err(EngineError::Conflict("cross_partition: an Idempotency-Key on a write with an enforced link, or a unique value, in another partition isn't available yet; nothing was written.".into()).into());
                }
                return Box::pin(self.commit_with_foreign_parents(items, checks, foreign, reserved)).await;
            }
            let (writes, reads) = reserved.take(me);
            if !writes.is_empty() {
                self.ensure_system_tessellation(super::unique::UNIQUE_TESSELLATION)?;
            }
            items.extend(writes);
            reserved_checks = reads;
        }
        let checks: Vec<(DocKey, u64)> = checks.iter().cloned().chain(reserved_checks).collect();
        let checks = checks.as_slice();
        let mut seen_children = HashSet::new();
        if process {
            seen_children = self.trash_deletes(&mut items).await.map_err(|e| at_stage(e, "trashing the deleted documents"))?;
            self.guard_file_writes(&mut items).await.map_err(|e| at_stage(e, "checking file writes"))?;
            if !super::deletes::is_restoring() {
                self.apply_schemas(&mut items).await?;
            }
        }
        if process {
            self.tokenize_items(&mut items).await?;
        }
        // Enforced parent links: the parents named, checked again under the lock.
        let parent_checks = if process { self.parent_checks(&items).await? } else { Vec::new() };
        // From here on, masked fields are sealed: in the WAL, the hex and the change feed.
        self.seal_items(&mut items);
        let roles_changed = items.iter().any(|i| i.key.tessellation == crate::users::ROLES_TESSELLATION);
        let user_writes = items.iter().filter(|i| i.key.tessellation != IDEMPOTENCY_TESSELLATION).count() as u64;
        let touched: Vec<String> = if replicated {
            Vec::new()
        } else {
            let mut t: Vec<String> = items.iter().map(|i| i.key.tessellation.clone()).collect();
            t.dedup();
            t
        };

        fn prepare(item: &BatchItem) -> Result<Prepared> {
            match &item.op {
                WalOp::Put(doc) => Ok((item.key.clone(), Some(serde_json::to_vec(doc)?), doc.ttl)),
                WalOp::Delete { .. } => Ok((item.key.clone(), None, None)),
                WalOp::Batch(_) => Err(anyhow!("Nested batches are not supported")),
            }
        }
        let mut prepared: Vec<Prepared> = items.iter().map(prepare).collect::<Result<_>>()?;
        if !unchecked {
            self.check_limits(&prepared)?;
        }

        let (ack, first, changes) = {
            // A document held by a prepared transaction (see `prepared`): wait, outside the
            // lock, until a transaction finishes, then check again.
            let deadline = tokio::time::Instant::now() + self.prepared.wait();
            let mut state = loop {
                let released = self.prepared.released.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                let state = self.state.lock().await;
                if unchecked {
                    break state;
                }
                match self.prepared_conflict(&items) {
                    None => break state,
                    Some(super::prepared::Held::Refuse(tx)) => return Err(super::prepared::held_error(tx)),
                    Some(super::prepared::Held::Wait(tx)) => {
                        drop(state);
                        if tokio::time::timeout_at(deadline, released).await.is_err() {
                            return Err(super::prepared::held_error(tx));
                        }
                    }
                }
            };
            // Checked again under the lock that assigns sequence numbers: a write that
            // passed `ensure_writable` just before a step-down began takes none, so the
            // stepping-down Overseer's last change is final (see `updates::step_down`).
            if !replicated && self.is_writable() && crate::updates::stepping_down() {
                return Err(EngineError::SteppingDown(crate::updates::STEPPING_DOWN_MESSAGE.into()).into());
            }
            // On a partitioned lattice, user documents only in the slices this hex's partition
            // owns: the backstop under routing, so nothing lands where it doesn't belong.
            if !unchecked {
                if let Some(misplaced) = self.misplaced_write(&items) {
                    return Err(EngineError::PartitionUnavailable(misplaced).into());
                }
            }
            // A slice fenced for a move takes no new write; a prepared transaction that
            // held documents of it before the fence still commits (the fence waits for it).
            if mode == CommitMode::Local {
                if let Some(fenced) = self.fenced_write(&items) {
                    return Err(EngineError::SliceMoving(fenced).into());
                }
            }
            // A new partition map is going in (see `set_partition_map`): no user document now.
            if !unchecked
                && self.partitions.changing.load(std::sync::atomic::Ordering::Acquire)
                && items.iter().any(|i| !self.is_system_tessellation(&i.key.tessellation))
            {
                return Err(EngineError::Conflict("The partition map is changing; try again in a moment.".into()).into());
            }
            for item in &items {
                if let Some(expected) = item.expected_seq {
                    if self.current_seq(&state, &item.key).await != expected {
                        return Ok(None);
                    }
                }
            }
            for (key, expected) in checks.iter().chain(&parent_checks) {
                if self.current_seq(&state, key).await != *expected {
                    return Ok(None);
                }
            }
            // A child written since this delete's cascade was planned: plan it again.
            if process && self.children_appeared(&items, &seen_children) {
                return Ok(None);
            }
            // A partition preparing its part of a linked delete: a child it wasn't shown
            // means the delete must be planned again (it votes no).
            if !unchecked && self.prepared_children_appeared(&items) {
                return Ok(None);
            }

            let first = state.next_seq;
            if let Some(build) = trailer {
                let item = build(first)?;
                if let Some(expected) = item.expected_seq {
                    if self.current_seq(&state, &item.key).await != expected {
                        return Ok(None);
                    }
                }
                prepared.push(prepare(&item)?);
                items.push(item);
            }
            if !unchecked {
                // A unique key held by a document whose TTL has passed is free: that document goes
                // in this commit (taking its index entry with it), so the key's next owner can claim it.
                let now = jiff::Timestamp::now().as_millisecond();
                while let Some((tess, other, message)) = self.unique_conflict(&items)? {
                    let key = DocKey::new(&tess, other);
                    let expired = match state.hex.meta(&key) {
                        Some(meta) => !meta.tombstone && meta.is_expired(now),
                        None => matches!(self.sst.lookup(&tess, &other).await, Some(crate::sst::DiskLookup::Live { entry, .. }) if entry.is_expired(now)),
                    };
                    if !expired || items.iter().any(|i| i.key == key) {
                        return Err(EngineError::Conflict(message).into());
                    }
                    let item = BatchItem { key, op: WalOp::Delete { tessellation: tess, id: other }, expected_seq: None };
                    prepared.push(prepare(&item)?);
                    items.push(item);
                }
            }
            let (deltas, created) = self.count_deltas(&state, &prepared).await;
            let origin = crate::access::current_trigger();
            if !replicated {
                self.ensure_system_tessellation(integrations::OUTBOX_TESSELLATION)?;
                let partition = self.my_partition().unwrap_or(0);
                let history = self.history_id();
                let source_items = items.clone();
                for (i, item) in source_items.iter().enumerate() {
                    let WalOp::Put(document) = &item.op else { continue };
                    if self.is_system_tessellation(&item.key.tessellation)
                        || item.key.tessellation.starts_with('_')
                        || origin.as_deref() == Some(crate::engine::moves::MOVE_ORIGIN)
                    {
                        continue;
                    }
                    let operation = if created.contains(&i) { "document.created" } else { "document.updated" };
                    let event_id = integrations::integration_event_id(
                        partition,
                        &history,
                        first + i as u64,
                        &item.key.tessellation,
                        &document.id,
                        operation,
                    );
                    let mut record = integrations::IntegrationOutboxRecord {
                        event_id: event_id.clone(),
                        partition,
                        history_id: history.clone(),
                        commit_seq: first + i as u64,
                        source_tessellation: item.key.tessellation.clone(),
                        source_id: document.id.to_string(),
                        operation: operation.to_string(),
                        committed_document: crate::sealed::unsealed(document).data_json(),
                        slice: slicing::slice_of(&item.key.tessellation, document.id),
                        created: jiff::Timestamp::now().as_millisecond(),
                    };
                    let hash = blake3::derive_key("HexDB 2026 integration outbox id v1", event_id.as_bytes());
                    let outbox_id = Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")));
                    let record_json = serde_json::to_value(&record)?;
                    crate::sealed::wipe(std::mem::take(&mut record.committed_document));
                    let outbox_doc = Document {
                        id: outbox_id,
                        tessellation: integrations::OUTBOX_TESSELLATION.to_string(),
                        data: crate::document::infer_fields_from_json(&record_json),
                        ttl: None,
                    };
                    crate::sealed::wipe(record_json);
                    let outbox_doc = self.sealer.seal_document(&outbox_doc, &self.doc_sealed_paths(&outbox_doc));
                    let key = DocKey::new(integrations::OUTBOX_TESSELLATION, outbox_id);
                    let bytes = serde_json::to_vec(&outbox_doc)?;
                    items.push(BatchItem {
                        key: key.clone(),
                        op: WalOp::Put(outbox_doc),
                        expected_seq: None,
                    });
                    prepared.push((key, Some(bytes), None));
                }
            }
            let count = items.len() as u64;
            let now = UtcTime::now();
            let changes: Vec<Change> = items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| {
                    let (kind, document) = match &item.op {
                        WalOp::Put(doc) => (ChangeKind::Put, Some(doc.clone())),
                        WalOp::Delete { .. } => (ChangeKind::Delete, None),
                        WalOp::Batch(_) => return None,
                    };
                    Some(Change {
                        seq: first + i as u64,
                        timestamp: now,
                        kind,
                        tessellation: item.key.tessellation.clone(),
                        id: Some(item.key.id),
                        document,
                        created: created.contains(&i),
                        origin: origin.clone(),
                        commit_last: first + count - 1,
                    })
                })
                .collect();
            let mut ops: Vec<WalOp> = items.into_iter().map(|i| i.op).collect();
            let op = if ops.len() == 1 { ops.pop().unwrap() } else { WalOp::Batch(ops) };

            // Queue to the WAL first so nothing is applied if the WAL is unavailable.
            let created_seqs = created.iter().map(|i| first + *i as u64).collect();
            let ack = self.wal.append(WalRecord { seq: first, op, time: jiff::Timestamp::now().as_millisecond(), created: created_seqs, origin }).await.map_err(|e| at_stage(e, "queueing the write to the write-ahead log"))?;
            state.next_seq += count;
            let changes = (changes, count);
            for (i, (key, bytes, ttl)) in prepared.iter().enumerate() {
                let seq = first + i as u64;
                match bytes {
                    Some(bytes) => state.hex.put(key, seq, *ttl, bytes, true),
                    None => state.hex.put_tombstone(key, seq, true),
                }
            }
            self.note_prepared(&changes.0);
            self.note_fences(&changes.0);
            let mut written: Vec<String> = prepared.iter().map(|(key, _, _)| key.tessellation.clone()).collect();
            written.sort();
            written.dedup();
            self.note_writes(&written, &deltas);
            {
                let mut indexes = self.indexes.write().unwrap();
                for change in &changes.0 {
                    if let Some(id) = change.id {
                        indexes.apply(&change.tessellation, &id, change.document.as_ref());
                    }
                }
            }
            if state.hex.dirty_bytes() >= self.flush_threshold {
                self.flush_needed.notify_one();
            }
            (ack, first, changes)
        };
        let (ack, first, (changes, count)) = (ack, first, changes);

        for change in &changes {
            if let Some(doc) = &change.document {
                self.note_for_embedding(&change.tessellation, doc);
            }
        }
        if roles_changed {
            // Done by the next commit if this request goes away before the refresh below.
            self.seal_refresh_pending.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // Publish once durable, in a task of its own: the commit is accepted (it's
        // in the hex and queued to the WAL), so its sequence numbers must reach the
        // feed even if this request is dropped meanwhile (a timeout, a client gone),
        // or every later change would wait behind the gap. A failed write still
        // consumes its numbers, so the feed is told about the range either way.
        let completer = self.changes.completer();
        let completion = tokio::spawn(async move {
            match ack.wait().await.map_err(|e| at_stage(e, "writing to the write-ahead log")) {
                Ok(()) => {
                    completer.complete(first, count, changes);
                    Ok(())
                }
                Err(e) => {
                    completer.complete(first, count, Vec::new());
                    Err(e)
                }
            }
        });
        completion.await.map_err(|e| anyhow!("The commit's completion stopped: {}", e))??;
        self.writes_total.fetch_add(user_writes, std::sync::atomic::Ordering::Relaxed);
        if self.seal_refresh_pending.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.refresh_seal_policy().await;
        }
        if !replicated {
            let touched: Vec<&str> = touched.iter().map(String::as_str).collect();
            self.wait_for_acks(first + count - 1, &touched).await?;
        }
        Ok(Some(first))
    }

    /// Replace tokenized fields' values with tokens (after schema checks, which
    /// see the real values), and add the vault entries of vault tokens.
    async fn tokenize_items(&self, items: &mut Vec<BatchItem>) -> Result<()> {
        let mut vault = Vec::new();
        for item in items.iter_mut() {
            let WalOp::Put(doc) = &mut item.op else { continue };
            let fields = self.tokenized_fields(&doc.tessellation);
            if fields.is_empty() {
                continue;
            }
            let mut json = doc.data_json();
            let entries = self.tokenize_json(&doc.tessellation, &mut json, &fields);
            doc.data = crate::document::infer_fields_from_json(&json);
            crate::sealed::wipe(json);
            vault.extend(entries);
        }
        if !vault.is_empty() {
            use crate::tokens::{VaultEntry, VAULT_TESSELLATION};
            self.ensure_system_tessellation(VAULT_TESSELLATION)?;
            for entry in vault {
                let (id, data) = match entry {
                    VaultEntry::New(id, data) => (id, Some(data)),
                    VaultEntry::Existing(id) => (id, None),
                };
                // One entry per token: the same value written again rewrites the same entry.
                if items.iter().any(|i| i.key.tessellation == VAULT_TESSELLATION && i.key.id == id) {
                    continue;
                }
                let doc = match data {
                    Some(data) => Document { id, tessellation: VAULT_TESSELLATION.into(), data: crate::document::infer_fields_from_json(&data), ttl: None },
                    None => match self.get_system_document(VAULT_TESSELLATION, id).await? {
                        Some(doc) => doc,
                        None => continue,
                    },
                };
                items.push(BatchItem { key: DocKey::new(VAULT_TESSELLATION, id), op: WalOp::Put(doc), expected_seq: None });
            }
        }
        Ok(())
    }

    /// Refuse documents over `limits.max_document_kb`, and writes that add
    /// data while the data directory is over `storage.disk_mb`.
    fn check_limits(&self, prepared: &[Prepared]) -> Result<()> {
        let live = self.live();
        let max = live.max_document_kb.saturating_mul(1024) as usize;
        for (key, bytes, _) in prepared {
            if let Some(bytes) = bytes {
                if bytes.len() > max && !key.tessellation.starts_with('_') {
                    return Err(EngineError::TooLarge(format!(
                        "A document in '{}' is {} KB; the limit is {} KB (limits.max_document_kb).",
                        key.tessellation,
                        bytes.len().div_ceil(1024),
                        live.max_document_kb
                    ))
                    .into());
                }
            }
        }
        let adds_data = prepared.iter().any(|(key, bytes, _)| bytes.is_some() && !key.tessellation.starts_with('_'));
        let used = self.disk_used_bytes();
        if adds_data && used > live.disk_mb.saturating_mul(1024 * 1024) {
            return Err(EngineError::DiskFull(format!(
                "The data directory uses {} MB, over its {} MB limit (storage.disk_mb). Delete data, or raise the limit on the Settings page.",
                used / (1024 * 1024),
                live.disk_mb
            ))
            .into());
        }
        Ok(())
    }

    /// Fail with a conflict if a write would break a unique index.
    /// The first unique-index conflict a batch would make: (tessellation, the document holding the
    /// key, the error to give). Errors for a document with too many keys to check.
    fn unique_conflict(&self, items: &[BatchItem]) -> Result<Option<(String, Ulid, String)>> {
        let indexes = self.indexes.read().unwrap();
        let mut changing: std::collections::HashMap<&str, HashSet<Ulid>> = std::collections::HashMap::new();
        for item in items {
            changing.entry(item.key.tessellation.as_str()).or_default().insert(item.key.id);
        }
        let mut claimed: HashSet<(String, String, Vec<String>)> = HashSet::new();
        for item in items {
            let WalOp::Put(doc) = &item.op else { continue };
            let Some(list) = indexes.by_tessellation.get(&doc.tessellation) else { continue };
            for index in list.iter().filter(|i| i.def.unique) {
                if index.overflows(doc) {
                    return Err(EngineError::Invalid(format!(
                        "Unique index '{}' on '{}': this document has more than {} values for {}, too many to check for duplicates.",
                        index.def.name,
                        doc.tessellation,
                        crate::index::MAX_KEYS_PER_DOCUMENT,
                        index.def.fields.join(" + ")
                    ))
                    .into());
                }
                if let Some(other) = index.unique_conflict(doc, &changing[doc.tessellation.as_str()]) {
                    let message = format!(
                        "Unique index '{}' on '{}': document {} already has this {}.",
                        index.def.name,
                        doc.tessellation,
                        other,
                        index.def.fields.join(" + ")
                    );
                    return Ok(Some((doc.tessellation.clone(), other, message)));
                }
                for key in index.unique_keys(doc) {
                    if !claimed.insert((doc.tessellation.clone(), index.def.name.clone(), key)) {
                        return Err(EngineError::Conflict(format!(
                            "Unique index '{}' on '{}': two documents in this request share a {}.",
                            index.def.name,
                            doc.tessellation,
                            index.def.fields.join(" + ")
                        ))
                        .into());
                    }
                }
            }
        }
        Ok(None)
    }

    /// Sequence number of a document's newest version (0 if it never existed).
    /// The caller's row filter and field mask on a user tessellation (full
    /// for internal work and system tessellations); see `crate::access`.
    /// True when the caller's role reads every row and field of `tess`: only then do plans
    /// carry estimates and times, which count what a narrower role can't see.
    pub(crate) fn caller_sees_all(&self, tess: &str) -> bool {
        self.caller_scope(tess, Action::Read).is_full()
    }

    pub(crate) fn caller_scope(&self, tess: &str, action: Action) -> crate::access::Scope {
        if tess.starts_with('_') || self.is_system_tessellation(tess) {
            return crate::access::Scope::full();
        }
        match crate::access::caller() {
            Some(principal) => principal.scope(tess, action),
            None => crate::access::Scope::full(),
        }
    }

    /// Refuse a query that tests, sorts, groups or aggregates on a field the
    /// caller can't see (or sees masked), or searches text that includes such fields.
    pub(crate) fn check_scope_fields(&self, tess: &str, scope: &crate::access::Scope, filter: &Filter, others: &[&str]) -> Result<()> {
        if !scope.protects_fields() {
            return Ok(());
        }
        let (mut paths, all_text) = filter.referenced_paths();
        if all_text {
            match self.indexes.read().unwrap().text_index(tess) {
                Some((fields, _)) => paths.extend(fields),
                None => {
                    return Err(EngineError::Forbidden(format!(
                        "Full-text search in '{}' without a text index searches every field, including fields hidden from or masked for your role.",
                        tess
                    ))
                    .into())
                }
            }
        }
        scope.check_fields(paths.iter().map(String::as_str).chain(others.iter().copied()))
    }

    /// How a batch changes the cached counts: for each write to a counted
    /// tessellation, whether the document was visible before and after.
    /// Called under the state lock, before the batch is applied.
    /// Also returns the positions of puts that create a document in a user
    /// tessellation (inserts, as opposed to updates; for the change feed).
    async fn count_deltas(&self, state: &super::EngineState, prepared: &[Prepared]) -> (HashMap<String, super::reads::CountDelta>, Vec<usize>) {
        let counted = self.counted_tessellations();
        let mut deltas: HashMap<String, super::reads::CountDelta> = HashMap::new();
        let mut created = Vec::new();
        let now = jiff::Timestamp::now().as_millisecond();
        // A batch may hold several versions of one document (replication).
        let mut within: HashMap<&DocKey, bool> = HashMap::new();
        for (i, (key, bytes, ttl)) in prepared.iter().enumerate() {
            let user = !key.tessellation.starts_with('_') && !self.is_system_tessellation(&key.tessellation);
            // A document reads here leave out isn't counted (see `readable_slices`).
            let is_counted = counted.contains(&key.tessellation) && !(user && self.hides(&key.tessellation, key.id));
            if !is_counted && !user {
                continue;
            }
            let before = match within.get(key) {
                Some(visible) => *visible,
                None => self.visible_at(state, key, now).await,
            };
            let after = bytes.is_some() && ttl.is_none_or(|t| t > now);
            within.insert(key, after);
            if user && bytes.is_some() && !before {
                created.push(i);
            }
            if !is_counted {
                continue;
            }
            let d = deltas.entry(key.tessellation.clone()).or_default();
            d.delta += after as i64 - before as i64;
            if after {
                if let Some(t) = ttl {
                    d.earliest_ttl = Some(d.earliest_ttl.map_or(*t, |e| e.min(*t)));
                }
            }
        }
        (deltas, created)
    }

    /// Whether a document's newest version is visible (not deleted or expired).
    async fn visible_at(&self, state: &super::EngineState, key: &DocKey, now: i64) -> bool {
        match state.hex.meta(key) {
            Some(meta) => !meta.tombstone && !meta.is_expired(now),
            None => match self.sst.lookup(&key.tessellation, &key.id).await {
                Some(crate::sst::DiskLookup::Live { entry, .. }) => !entry.is_expired(now),
                _ => false,
            },
        }
    }

    async fn current_seq(&self, state: &super::EngineState, key: &DocKey) -> u64 {
        match state.hex.meta(key) {
            Some(meta) => meta.seq,
            None => self.sst.seq_of(&key.tessellation, &key.id).await.unwrap_or(0),
        }
    }
}

/// A write ready for the WAL: its key, serialized document (None to delete), and TTL.
type Prepared = (DocKey, Option<Vec<u8>>, Option<i64>);

/// Label an unexpected error with the commit stage it came from (a bare I/O error says nothing
/// about where it happened). HexDB's own errors, refusals and conflicts, keep their message.
pub(crate) fn at_stage(e: anyhow::Error, stage: &str) -> anyhow::Error {
    if e.downcast_ref::<EngineError>().is_some() {
        e
    } else {
        e.context(stage.to_string())
    }
}
