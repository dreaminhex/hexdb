// HexDB Core Engine: prepared transactions (partitioning stage 3, design/partitioning-stage-3.md)
//
// A write that spans partitions commits in two phases. In the first, each partition it
// touches checks its part and promises it: a `_tx_prepared` record holding the batch it
// will commit, written like any other document, so it's replicated with `min_acks`, kept
// across a failover and in every backup. Until the coordinator's decision, the documents
// in that batch are held: every commit checks the prepared set under the commit lock, and
// a write to a held document waits for the transaction to finish.
//
// The prepared set is derived from the `_tx_prepared` records alone. It's updated inside
// the commit that writes or deletes one, on the Overseer and on every replica (replicated
// batches pass through the same commit), and loaded from storage before this hex's first
// write as an Overseer. So a newly elected Overseer holds exactly what its predecessor
// promised.

use super::{writes::BatchItem, EngineError, HexDBEngine};
use crate::{changes::{Change, ChangeKind}, document::Document, hex::DocKey, wal::WalOp};
use anyhow::{anyhow, bail, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use ulid::Ulid;

/// The coordinator's decisions, one per cross-partition write (partition-local).
pub const TX_TESSELLATION: &str = "_tx";
/// Each participant's promises, one per prepared transaction (partition-local).
pub const TX_PREPARED_TESSELLATION: &str = "_tx_prepared";
/// How long a write to a held document waits for its transaction to finish.
const PREPARED_WAIT: Duration = Duration::from_secs(10);
/// The record's one field: the whole record as JSON text, so it comes back exactly.
const RECORD_FIELD: &str = "record";

tokio::task_local! {
    /// The transaction whose prepared batch this task is applying: its own holds don't block it.
    static APPLYING: Ulid;
}

/// This hex's prepared set.
pub(crate) struct PreparedState {
    /// Held documents, and the transaction holding each.
    held: Mutex<HashMap<DocKey, Ulid>>,
    /// Notified whenever a transaction's holds are released.
    pub(crate) released: tokio::sync::Notify,
    /// The set reflects storage (loaded, then kept by commits). Cleared when that may not hold:
    /// at startup, and when this hex becomes the Overseer.
    loaded: AtomicBool,
    /// How long a write to a held document waits, in milliseconds.
    wait_ms: AtomicU64,
    /// How long the coordinator waits for votes, in milliseconds.
    timeout_ms: AtomicU64,
    /// Tests: the step at which the coordinator "crashes" (returns an error, leaving its records).
    #[cfg(test)]
    crash_at: Mutex<Option<&'static str>>,
}

impl PreparedState {
    /// With `timeout`: how long a coordinator waits for votes (`partitioning.prepare_timeout_ms`).
    pub(crate) fn with_timeout(timeout: Duration) -> Self {
        PreparedState {
            held: Mutex::new(HashMap::new()),
            released: tokio::sync::Notify::new(),
            loaded: AtomicBool::new(false),
            wait_ms: AtomicU64::new(PREPARED_WAIT.as_millis() as u64),
            timeout_ms: AtomicU64::new(timeout.as_millis() as u64),
            #[cfg(test)]
            crash_at: Mutex::new(None),
        }
    }
}

impl PreparedState {
    /// Load the set again before this hex's next write as an Overseer.
    pub(crate) fn invalidate(&self) {
        self.loaded.store(false, Ordering::Release);
    }

    pub(crate) fn wait(&self) -> Duration {
        Duration::from_millis(self.wait_ms.load(Ordering::Relaxed))
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn held_count(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    #[cfg(test)]
    pub(crate) fn set_wait(&self, wait: Duration) {
        self.wait_ms.store(wait.as_millis() as u64, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_timeout(&self, timeout: Duration) {
        self.timeout_ms.store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn crash_at(&self, step: &'static str) {
        *self.crash_at.lock().unwrap() = Some(step);
    }

    /// Tests: fail here, once, if a test asked to.
    #[cfg_attr(not(test), allow(unused_variables, dead_code))]
    pub(crate) fn crash_point(&self, step: &'static str) -> Result<()> {
        #[cfg(test)]
        {
            let mut at = self.crash_at.lock().unwrap();
            if *at == Some(step) {
                *at = None;
                bail!("crashed at {}", step);
            }
        }
        Ok(())
    }
}

/// A transaction record as a document: the record as JSON text in one field, so it comes
/// back exactly.
pub(crate) fn record_document<T: Serialize>(tessellation: &str, id: Ulid, record: &T) -> Result<Document> {
    let mut map = Map::new();
    map.insert(RECORD_FIELD.into(), Value::String(serde_json::to_string(record)?));
    Ok(Document { id, tessellation: tessellation.into(), data: crate::document::infer_fields_from_json(&Value::Object(map)), ttl: None })
}

pub(crate) fn record_of<T: DeserializeOwned>(doc: &Document) -> Result<T> {
    let data = doc.data_json();
    let text = data.get(RECORD_FIELD).and_then(Value::as_str).ok_or_else(|| anyhow!("transaction record {} has no record", doc.id))?;
    Ok(serde_json::from_str(text)?)
}

/// One document a participant promised to write or delete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedItem {
    pub tessellation: String,
    pub id: Ulid,
    /// The new version, or None to delete.
    pub document: Option<Document>,
    /// The version it was checked against (0: it didn't exist), or None for no check.
    pub expected: Option<u64>,
}

/// A participant's promise: the batch it commits if the coordinator decides to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedRecord {
    pub tx: Ulid,
    /// The partition whose Overseer decides.
    pub coordinator: u32,
    /// When it was prepared (Unix milliseconds).
    pub created: i64,
    pub items: Vec<PreparedItem>,
    /// Documents the transaction only read here: held too, so none changes before the
    /// decision (the transaction's reads stay valid until it commits).
    #[serde(default)]
    pub reads: Vec<(String, Ulid)>,
    /// A linked delete (see `deletes::commit_linked_delete`): the deleted documents with
    /// linked children, held here too, so a write linking to one waits for the decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<(String, Ulid)>,
    /// ...and the children of theirs in this partition the coordinator was shown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen: Vec<(String, Ulid)>,
}

impl PreparedItem {
    /// A batch item, as the coordinator sends it (only puts and deletes travel).
    pub(crate) fn from_batch(item: &BatchItem) -> Result<Self> {
        let document = match &item.op {
            WalOp::Put(doc) => Some(doc.clone()),
            WalOp::Delete { .. } => None,
            WalOp::Batch(_) => bail!("a nested batch can't be prepared"),
        };
        Ok(PreparedItem { tessellation: item.key.tessellation.clone(), id: item.key.id, document, expected: item.expected_seq })
    }

    pub(crate) fn to_batch(&self) -> BatchItem {
        let op = match &self.document {
            Some(doc) => WalOp::Put(doc.clone()),
            None => WalOp::Delete { tessellation: self.tessellation.clone(), id: self.id },
        };
        BatchItem { key: DocKey::new(&self.tessellation, self.id), op, expected_seq: self.expected }
    }
}

impl PreparedRecord {
    /// Every document it holds: those it writes, those it read and a linked delete's parents.
    pub fn keys(&self) -> impl Iterator<Item = DocKey> + '_ {
        self.items
            .iter()
            .map(|i| DocKey::new(&i.tessellation, i.id))
            .chain(self.reads.iter().chain(&self.parents).map(|(t, id)| DocKey::new(t, *id)))
    }

    fn to_document(&self) -> Result<Document> {
        record_document(TX_PREPARED_TESSELLATION, self.tx, self)
    }

    pub fn from_document(doc: &Document) -> Result<Self> {
        let record: PreparedRecord = record_of(doc)?;
        if record.tx != doc.id {
            bail!("prepared record {} names transaction {}", doc.id, record.tx);
        }
        Ok(record)
    }

    pub(crate) fn batch(&self) -> Vec<BatchItem> {
        self.items.iter().map(PreparedItem::to_batch).collect()
    }
}

/// What holds a commit back.
pub(crate) enum Held {
    /// A document it writes is held by this transaction: wait for it to finish.
    Wait(Ulid),
    /// It prepares a document another transaction holds: refused at once (a participant
    /// votes no rather than wait, so two transactions can't wait on each other).
    Refuse(Ulid),
}

impl HexDBEngine {
    /// Under the commit lock: whether `items` touch a held document.
    pub(crate) fn prepared_conflict(&self, items: &[BatchItem]) -> Option<Held> {
        let held = self.prepared.held.lock().unwrap();
        if held.is_empty() {
            return None;
        }
        let applying = APPLYING.try_with(|t| *t).ok();
        for item in items {
            if item.key.tessellation == TX_PREPARED_TESSELLATION {
                if let WalOp::Put(doc) = &item.op {
                    let record = PreparedRecord::from_document(doc).ok()?;
                    let other = record.keys().find_map(|k| held.get(&k).copied().filter(|t| *t != record.tx));
                    if let Some(other) = other {
                        return Some(Held::Refuse(other));
                    }
                }
                continue;
            }
            if let Some(tx) = held.get(&item.key) {
                if Some(*tx) != applying {
                    return Some(Held::Wait(*tx));
                }
            }
            // A link to a parent a linked delete holds: wait for its decision.
            if let WalOp::Put(doc) = &item.op {
                let links = self.parent_links(&doc.tessellation);
                if !links.is_empty() {
                    let json = doc.data_json();
                    for (field, link) in links {
                        let Some(id) = super::deletes::get_path(&json, &field).and_then(Value::as_str).and_then(|s| Ulid::from_string(s).ok()) else { continue };
                        if let Some(tx) = held.get(&DocKey::new(&link.tessellation, id)) {
                            if Some(*tx) != applying {
                                return Some(Held::Wait(*tx));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Under the commit lock, once a batch is applied: its `_tx_prepared` writes update the
    /// set. Runs for replicated batches too, so a replica's set is always current.
    pub(crate) fn note_prepared(&self, changes: &[Change]) {
        let mut released = false;
        for change in changes.iter().filter(|c| c.tessellation == TX_PREPARED_TESSELLATION) {
            let Some(tx) = change.id else { continue };
            let mut held = self.prepared.held.lock().unwrap();
            let before = held.len();
            held.retain(|_, t| *t != tx);
            released |= held.len() != before;
            if let (ChangeKind::Put, Some(doc)) = (&change.kind, &change.document) {
                match PreparedRecord::from_document(doc) {
                    Ok(record) => held.extend(record.keys().map(|k| (k, tx))),
                    Err(e) => tracing::warn!("⚠️ A prepared transaction record can't be read: {:#}", e),
                }
            }
        }
        if released {
            self.prepared.released.notify_waiters();
        }
    }

    /// True while a prepared transaction holds a document `f` picks.
    pub(crate) fn prepared_holds_in(&self, f: impl Fn(&str, Ulid) -> bool) -> bool {
        self.prepared.held.lock().unwrap().keys().any(|k| f(&k.tessellation, k.id))
    }

    /// Before this hex's first write as an Overseer: the set from the stored records, and
    /// the slices fenced for moves (see `moves`).
    pub(crate) async fn ensure_prepared_loaded(&self) -> Result<()> {
        if self.prepared.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let fences = self.load_fences().await?;
        let mut found: HashMap<DocKey, Ulid> = HashMap::new();
        for doc in self.all_documents(TX_PREPARED_TESSELLATION).await? {
            let record = PreparedRecord::from_document(&doc)?;
            found.extend(record.keys().map(|k| (k, record.tx)));
        }
        // Under the commit lock, so no commit changes the records meanwhile.
        let _state = self.state.lock().await;
        if !self.prepared.loaded.load(Ordering::Acquire) {
            let count = found.len();
            *self.prepared.held.lock().unwrap() = found;
            self.set_fences(fences);
            self.prepared.loaded.store(true, Ordering::Release);
            if count > 0 {
                tracing::info!("🔒 {} document(s) are held by prepared transactions.", count);
            }
        }
        Ok(())
    }

    /// Every document in a (small, system) tessellation; none if it doesn't exist.
    pub(crate) async fn all_documents(&self, tessellation: &str) -> Result<Vec<Document>> {
        let mut out = Vec::new();
        if !self.tessellation_exists(tessellation) {
            return Ok(out);
        }
        let mut after = None;
        loop {
            let page = self.list_documents(tessellation, after, 1000).await?;
            out.extend(page.documents);
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(out),
            }
        }
    }

    /// Tests: `prepare_local_with` for a part that isn't a linked delete.
    #[cfg(test)]
    pub(crate) async fn prepare_local(&self, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: &[(DocKey, u64)]) -> Result<bool> {
        self.prepare_local_with(tx, coordinator, items, reads, None).await
    }

    /// Prepare this partition's part of a transaction: run the batch through the write
    /// pipeline (schemas, tokens, trash records, sealing), check the versions it was planned
    /// against and the transaction's reads (`reads`), and that no other transaction holds any
    /// of it; then store the processed batch as the record, which holds its documents.
    /// Ok(false) if a version changed (the participant votes no); an error if the batch is
    /// refused (a schema, a permission) or another transaction holds one of its documents.
    /// With `cascade`, a part of a linked delete: the cascade was planned by the coordinator
    /// across partitions, so it isn't planned again here.
    pub(crate) async fn prepare_local_with(&self, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: &[(DocKey, u64)], cascade: Option<&super::coordinator::Cascade>) -> Result<bool> {
        self.ensure_system_tessellation(TX_PREPARED_TESSELLATION)?;
        if items.iter().any(|i| i.key.tessellation == super::unique::UNIQUE_TESSELLATION) {
            self.ensure_system_tessellation(super::unique::UNIQUE_TESSELLATION)?;
        }
        let mut items = items;
        let parents = match cascade {
            Some(_) => super::deletes::with_cascade_planned(self.process_batch(&mut items)).await?,
            None => self.process_batch(&mut items).await?,
        };
        let record = PreparedRecord {
            tx,
            coordinator,
            created: jiff::Timestamp::now().as_millisecond(),
            items: items.iter().map(PreparedItem::from_batch).collect::<Result<_>>()?,
            reads: reads.iter().map(|(k, _)| (k.tessellation.clone(), k.id)).collect(),
            parents: cascade.map(|c| c.parents.iter().map(|k| (k.tessellation.clone(), k.id)).collect()).unwrap_or_default(),
            seen: cascade.map(|c| c.seen.iter().map(|k| (k.tessellation.clone(), k.id)).collect()).unwrap_or_default(),
        };
        let mut checks: Vec<(DocKey, u64)> = record.items.iter().filter_map(|i| i.expected.map(|e| (DocKey::new(&i.tessellation, i.id), e))).collect();
        checks.extend(reads.iter().cloned());
        checks.extend(parents);
        let key = DocKey::new(TX_PREPARED_TESSELLATION, tx);
        let item = BatchItem { key, op: WalOp::Put(record.to_document()?), expected_seq: Some(0) };
        // A crossing step: the coordinator's decision follows every part's prepare. Without
        // the gate a cut could have a decision to commit while a part's position lacks the
        // prepare, and the restored part, finding nothing to apply, would leave half of it.
        let _crossing = self.cuts.crossing().await;
        Ok(self.commit_checked(vec![item], &checks).await?.is_some())
    }

    /// Apply (`commit`) or drop this partition's part of a transaction, and release its
    /// holds. Returns the version each document written got (none when aborting, or when
    /// it had already finished). Idempotent: with no record, it's already finished (or was
    /// never prepared), and this only waits for that to be replicated.
    pub(crate) async fn finish_prepared(&self, tx: Ulid, commit: bool) -> Result<Vec<(DocKey, u64)>> {
        let key = DocKey::new(TX_PREPARED_TESSELLATION, tx);
        let (doc, seq) = self.read_latest(&key).await?;
        let Some(doc) = doc else {
            if seq > 0 {
                self.wait_for_acks(seq, &[TX_PREPARED_TESSELLATION]).await?;
            }
            return Ok(Vec::new());
        };
        let record = PreparedRecord::from_document(&doc)?;
        let mut items = vec![BatchItem { key, op: WalOp::Delete { tessellation: TX_PREPARED_TESSELLATION.into(), id: tx }, expected_seq: Some(seq) }];
        if commit {
            // Applied without their versions: they were checked at prepare and held since, so
            // nothing else changed them. And a new Overseer numbers what it replicated in its
            // own sequence, so the versions seen at prepare (on the Overseer of the time) would
            // never match there, and a transaction decided as committed couldn't apply its part.
            // The record's own version still makes this apply once.
            items.extend(record.batch().into_iter().map(|item| BatchItem { expected_seq: None, ..item }));
        }
        // A crossing step: it follows the coordinator's decision (see `engine::cuts`).
        let applied = {
            let _crossing = self.cuts.crossing().await;
            APPLYING.scope(tx, self.commit_prepared(items)).await?
        };
        match applied {
            // The record's deletion takes `first`; its items follow in order.
            Some(first) if commit => Ok(record.items.iter().enumerate().map(|(i, item)| (DocKey::new(&item.tessellation, item.id), first + 1 + i as u64)).collect()),
            Some(_) => Ok(Vec::new()),
            // Only the record's version is checked; it changes if this was finished concurrently. Then this answers once that commit is on the
            // replicas `min_acks` asks for, as that call does, so the coordinator can't forget
            // its decision while this partition might still lose the commit.
            None => match self.read_latest(&DocKey::new(TX_PREPARED_TESSELLATION, tx)).await? {
                (None, gone) => {
                    if gone > 0 {
                        self.wait_for_acks(gone, &[TX_PREPARED_TESSELLATION]).await?;
                    }
                    Ok(Vec::new())
                }
                (Some(_), _) => Err(anyhow!("prepared transaction {} couldn't be applied; it will be tried again", tx)),
            },
        }
    }
}

/// The prepared transaction this task is applying, if any.
pub(crate) fn applying() -> Option<Ulid> {
    APPLYING.try_with(|t| *t).ok()
}

/// The error a write gets after waiting out a held document.
pub(crate) fn held_error(tx: Ulid) -> anyhow::Error {
    EngineError::Conflict(format!(
        "prepared: a document in this write is part of transaction {} across partitions, which hasn't finished; try again.",
        tx
    ))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HexConfig;
    use crate::engine::HexIdentity;
    use serde_json::json;
    use std::sync::Arc;

    fn put(tess: &str, id: Ulid, data: Value, expected: u64) -> BatchItem {
        let doc = Document { id, tessellation: tess.into(), data: crate::document::infer_fields_from_json(&data), ttl: None };
        BatchItem { key: DocKey::new(tess, id), op: WalOp::Put(doc), expected_seq: Some(expected) }
    }

    fn delete(tess: &str, id: Ulid, expected: u64) -> BatchItem {
        BatchItem { key: DocKey::new(tess, id), op: WalOp::Delete { tessellation: tess.into(), id }, expected_seq: Some(expected) }
    }

    async fn version(engine: &HexDBEngine, tess: &str, id: Ulid) -> u64 {
        engine.read_latest(&DocKey::new(tess, id)).await.unwrap().1
    }

    async fn patch(engine: &HexDBEngine, tess: &str, id: Ulid, data: Value) -> Result<()> {
        engine.patch_documents(tess, vec![(id.to_string(), data)], None, None).await.map(|_| ())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_prepared_document_holds_writes_until_its_transaction_finishes() {
        let (engine, dir) = crate::engine::test_engine().await;
        let engine = Arc::new(engine);
        let id = engine.insert_json("accounts", json!({ "balance": 100 }), None).await.unwrap().id;
        let seq = version(&engine, "accounts", id).await;
        let tx = Ulid::generate();
        let item = put("accounts", id, json!({ "balance": 70 }), seq);
        assert!(engine.prepare_local(tx, 0, vec![item], &[]).await.unwrap());

        // Another transaction can't prepare the same document: refused at once.
        let refused = engine.prepare_local(Ulid::generate(), 0, vec![delete("accounts", id, seq)], &[]).await.unwrap_err();
        assert!(format!("{:#}", refused).contains("prepared"), "{:#}", refused);

        // A plain write waits for the transaction, then applies on top of it.
        let writer = {
            let engine = engine.clone();
            tokio::spawn(async move { patch(&engine, "accounts", id, json!({ "note": "after" })).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!writer.is_finished(), "the write waits while the document is held");
        engine.finish_prepared(tx, true).await.unwrap();
        writer.await.unwrap().unwrap();
        let doc = engine.read_latest(&DocKey::new("accounts", id)).await.unwrap().0.unwrap().data_json();
        assert_eq!((doc["balance"].clone(), doc["note"].clone()), (json!(70), json!("after")));
        // Finishing again does nothing.
        engine.finish_prepared(tx, true).await.unwrap();

        // An aborted transaction releases without writing; a write that waits too long gets 409.
        let seq = version(&engine, "accounts", id).await;
        let tx = Ulid::generate();
        assert!(engine.prepare_local(tx, 0, vec![delete("accounts", id, seq)], &[]).await.unwrap());
        engine.prepared.set_wait(Duration::from_millis(200));
        let held = patch(&engine, "accounts", id, json!({ "note": "waited" })).await.unwrap_err();
        assert!(matches!(held.downcast_ref::<EngineError>(), Some(EngineError::Conflict(m)) if m.starts_with("prepared")), "{:#}", held);
        engine.finish_prepared(tx, false).await.unwrap();
        patch(&engine, "accounts", id, json!({ "note": "released" })).await.unwrap();
        assert_eq!(engine.read_latest(&DocKey::new("accounts", id)).await.unwrap().0.unwrap().data_json()["balance"], 70);

        // A version that changed before the prepare, or a read that changed: the participant votes no.
        assert!(!engine.prepare_local(Ulid::generate(), 0, vec![delete("accounts", id, seq)], &[]).await.unwrap());
        let now = version(&engine, "accounts", id).await;
        let other = engine.insert_json("accounts", json!({ "balance": 1 }), None).await.unwrap().id;
        let read = (DocKey::new("accounts", id), now - 1);
        assert!(!engine.prepare_local(Ulid::generate(), 0, vec![delete("accounts", other, version(&engine, "accounts", other).await)], &[read]).await.unwrap());
        Arc::try_unwrap(engine).ok().unwrap().shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_record_holds_the_processed_batch() {
        let (engine, dir) = crate::engine::test_engine().await;
        let id = engine.insert_json("notes", json!({ "text": "keep" }), None).await.unwrap().id;
        let tx = Ulid::generate();
        assert!(engine.prepare_local(tx, 0, vec![delete("notes", id, version(&engine, "notes", id).await)], &[]).await.unwrap());
        // The delete went through the pipeline at prepare: its trash records are in the batch.
        let (doc, _) = engine.read_latest(&DocKey::new(TX_PREPARED_TESSELLATION, tx)).await.unwrap();
        let record = PreparedRecord::from_document(&doc.unwrap()).unwrap();
        assert!(record.items.iter().any(|i| i.tessellation == super::super::deletes::TRASH_TESSELLATION), "{:?}", record.items.iter().map(|i| &i.tessellation).collect::<Vec<_>>());
        engine.finish_prepared(tx, true).await.unwrap();
        assert!(engine.read_latest(&DocKey::new("notes", id)).await.unwrap().0.is_none());
        let trashed = engine.list_documents(super::super::deletes::TRASH_TESSELLATION, None, 10).await.unwrap();
        assert_eq!(trashed.documents.len(), 1, "the deleted document is in the trash, once");
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn holds_survive_a_restart() {
        let (engine, dir) = crate::engine::test_engine().await;
        let id = engine.insert_json("accounts", json!({ "balance": 5 }), None).await.unwrap().id;
        let tx = Ulid::generate();
        assert!(engine.prepare_local(tx, 0, vec![delete("accounts", id, version(&engine, "accounts", id).await)], &[]).await.unwrap());
        let config = engine.config.clone();
        engine.shutdown().await.unwrap();

        // The same storage, opened again (as a successor Overseer would find it).
        let keys = Arc::new(crate::crypt::KeyRing::new(&[7u8; 32], &[]));
        let identity = HexIdentity { id: Ulid::generate(), name: "Test".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
        let engine = HexDBEngine::open(HexConfig::clone(&config), identity, keys).await.unwrap();
        engine.prepared.set_wait(Duration::from_millis(200));
        let held = patch(&engine, "accounts", id, json!({ "balance": 6 })).await.unwrap_err();
        assert!(format!("{:#}", held).contains("prepared"), "{:#}", held);
        // The coordinator's decision arrives: the delete it promised applies.
        engine.finish_prepared(tx, true).await.unwrap();
        assert!(engine.read_latest(&DocKey::new("accounts", id)).await.unwrap().0.is_none());
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
