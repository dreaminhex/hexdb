// HexDB Core Engine: the coordinator of a write across partitions (partitioning stage 3,
// design/partitioning-stage-3.md)
//
// The coordinator records the transaction (`_tx`, preparing), asks every participant to
// prepare its part, records the decision, tells every participant to finish, and then
// deletes its record. Each durable record is written before anything acts on it, so a
// crash at any point leaves enough to finish:
//
// - The coordinator's partition recovers its `_tx` records (`recover_transactions`): one
//   still preparing after the prepare timeout is aborted; a decided one is sent again.
// - A participant with a prepared record older than twice the timeout asks the
//   coordinator for the decision (`resolve_prepared`). No `_tx` record means aborted: a
//   transaction is begun before anything is prepared, and its record is only deleted once
//   every participant has finished.
//
// Participants are reached through `Participants`, so the protocol is tested in-process.
// Between hexes it's `LatticeParticipants`: signed lattice calls to each partition's
// Overseer (`POST /lattice/tx/prepare`, `/finish`, `/decision`), or this hex itself for its
// own partition. A background task (`spawn_transaction_recovery_task`) runs both kinds of
// recovery on every Overseer.

use super::{
    prepared::{record_document, record_of, PreparedItem, TX_PREPARED_TESSELLATION, TX_TESSELLATION},
    writes::{BatchItem, IdempotencyKey, IDEMPOTENCY_TESSELLATION},
    EngineError, HexDBEngine,
};
use crate::{document::Document, hex::DocKey, wal::WalOp};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use ulid::Ulid;

/// How a coordinator reaches each partition's Overseer, its own included.
#[async_trait]
pub(crate) trait Participants: Send + Sync {
    /// Prepare a part (see `HexDBEngine::prepare_local_with`): Ok(true) votes yes, Ok(false) no.
    async fn prepare(&self, partition: u32, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: Vec<(DocKey, u64)>, cascade: Option<Cascade>) -> Result<bool>;
    /// Apply (`commit`) or drop a part (see `HexDBEngine::finish_prepared`): the versions
    /// the documents written got.
    async fn finish(&self, partition: u32, tx: Ulid, commit: bool) -> Result<Vec<(DocKey, u64)>>;
    /// The latest committed state and version of documents in `partition`, from its Overseer.
    async fn read(&self, partition: u32, keys: Vec<DocKey>) -> Result<Vec<(Option<Document>, u64)>>;
    /// Up to `limit` documents of `tessellation` in `partition` matching `filter` (as a
    /// request sends it), with their versions.
    async fn matching(&self, partition: u32, tessellation: &str, filter: Value, limit: usize) -> Result<Vec<(Document, u64)>>;
    /// Ask the coordinator's partition for its decision (see `HexDBEngine::tx_decision`).
    async fn decision(&self, partition: u32, tx: Ulid) -> Result<Option<bool>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TxState {
    Preparing,
    Committed,
    Aborted,
}

/// The coordinator's record of a transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxRecord {
    pub tx: Ulid,
    pub participants: Vec<u32>,
    pub state: TxState,
    /// When it was begun (Unix milliseconds).
    pub created: i64,
    /// The request's Idempotency-Key: its record is written when the transaction closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency: Option<TxIdempotency>,
    /// When every participant had finished (Unix milliseconds); 0 while open. The record
    /// stays as the decision until recovery forgets it (see [`CLOSED_KEEP_MS`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub closed: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// How long a closed transaction's record stays before recovery forgets it. A cut takes
/// each partition's position at a slightly different moment (less than a hold's 2 s apart,
/// or the cut isn't recorded), so a partition restored to a cut can still hold a prepared
/// part whose coordinator, at its own position, had already closed the transaction. Asked,
/// the coordinator must still know the decision: "unknown" would abort a part the other
/// partitions committed. So the record outlives that window, and before it's deleted every
/// participant is told the decision again (a no-op unless it was restored to such a cut).
/// Not a document TTL: a restore can come days later, and the record must still be there.
pub(crate) const CLOSED_KEEP_MS: i64 = 10_000;

/// What a keyed transaction's idempotency record is built from once it has committed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxIdempotency {
    pub key: IdempotencyKey,
    /// The transaction's result, without the versions of the documents written.
    pub result: Value,
    /// (index in `results`, tessellation, ID) of each result whose document was written.
    pub written: Vec<(usize, String, Ulid)>,
}

/// One partition's part of a transaction: its batch, and the versions of what it read.
pub(crate) struct Part {
    pub items: Vec<BatchItem>,
    pub reads: Vec<(DocKey, u64)>,
    /// A linked delete's parents and the children this partition showed.
    pub cascade: Option<Cascade>,
}

/// What a partition checks and holds for a linked delete (see `deletes::commit_linked_delete`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Cascade {
    pub parents: Vec<DocKey>,
    pub seen: Vec<DocKey>,
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

impl HexDBEngine {
    /// Run a transaction across partitions, coordinated by this hex, the Overseer of
    /// partition `me`. Some(the version of each document written) once every partition has
    /// applied it; None if a version changed (nothing was written). An error if a
    /// participant refused the batch (its error), didn't answer in time, or the transaction
    /// was decided but not yet applied everywhere (recovery finishes it).
    pub(crate) async fn coordinate(&self, me: u32, parts: BTreeMap<u32, Part>, net: &dyn Participants, idempotency: Option<TxIdempotency>) -> Result<Option<HashMap<DocKey, u64>>> {
        self.ensure_system_tessellation(TX_TESSELLATION)?;
        if idempotency.is_some() {
            self.ensure_system_tessellation(IDEMPOTENCY_TESSELLATION)?;
        }
        let tx = Ulid::generate();
        let mut record = TxRecord { tx, participants: parts.keys().copied().collect(), state: TxState::Preparing, created: now_ms(), idempotency, closed: 0 };
        let key = DocKey::new(TX_TESSELLATION, tx);

        // Begin: durable before any participant is asked.
        let begin = BatchItem { key: key.clone(), op: WalOp::Put(record_document(TX_TESSELLATION, tx, &record)?), expected_seq: Some(0) };
        if !self.commit(vec![begin]).await? {
            return Err(anyhow!("transaction {} already exists", tx));
        }
        self.prepared.crash_point("begun")?;

        // Prepare, in parallel, within the timeout.
        let timeout = self.prepared.timeout();
        let votes = futures::future::join_all(parts.into_iter().map(|(partition, part)| async move {
            let vote = tokio::time::timeout(timeout, net.prepare(partition, tx, me, part.items, part.reads, part.cascade)).await;
            (partition, vote)
        }))
        .await;
        let mut commit = true;
        let mut refusal = None;
        for (partition, vote) in votes {
            match vote {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => commit = false,
                Ok(Err(e)) => {
                    commit = false;
                    refusal.get_or_insert(e);
                }
                Err(_) => {
                    commit = false;
                    refusal.get_or_insert(EngineError::Conflict(format!("transaction: partition {} didn't prepare within {} ms; nothing was written, try again.", partition, timeout.as_millis())).into());
                }
            }
        }
        self.prepared.crash_point("prepared")?;

        // Decide. Recovery may have aborted it meanwhile; then that stands.
        record.state = self.decide(&record, if commit { TxState::Committed } else { TxState::Aborted }).await?;
        if record.state == TxState::Aborted && commit {
            refusal = Some(EngineError::Conflict(format!("transaction: {} timed out before it was decided; nothing was written, try again.", tx)).into());
        }
        self.prepared.crash_point("decided")?;

        let versions = self.finish_everywhere(&record, net).await?;
        match (record.state, refusal) {
            (TxState::Committed, _) => Ok(Some(versions)),
            (_, Some(e)) => Err(e),
            _ => Ok(None),
        }
    }

    /// Record the decision for a transaction that's preparing; returns the decision that
    /// stands (another may have been recorded first).
    async fn decide(&self, record: &TxRecord, state: TxState) -> Result<TxState> {
        // Not while a cut holds decisions (see `engine::cuts`).
        let _deciding = self.cuts.deciding().await;
        let key = DocKey::new(TX_TESSELLATION, record.tx);
        let (doc, seq) = self.read_latest(&key).await?;
        let Some(doc) = doc else { return Ok(TxState::Aborted) };
        let stored: TxRecord = record_of(&doc)?;
        if stored.state != TxState::Preparing {
            return Ok(stored.state);
        }
        let decided = TxRecord { state, ..record.clone() };
        let item = BatchItem { key: key.clone(), op: WalOp::Put(record_document(TX_TESSELLATION, record.tx, &decided)?), expected_seq: Some(seq) };
        if self.commit(vec![item]).await? {
            return Ok(state);
        }
        let (doc, _) = self.read_latest(&key).await?;
        match doc {
            Some(doc) => Ok(record_of::<TxRecord>(&doc)?.state),
            None => Ok(TxState::Aborted),
        }
    }

    /// Tell every participant the decision, then close the record (see `close`); the
    /// versions the documents written got. An error, leaving the record for recovery, if any
    /// participant didn't confirm.
    async fn finish_everywhere(&self, record: &TxRecord, net: &dyn Participants) -> Result<HashMap<DocKey, u64>> {
        let commit = record.state == TxState::Committed;
        let results = futures::future::join_all(record.participants.iter().map(|p| async move { (*p, net.finish(*p, record.tx, commit).await) })).await;
        let mut versions = HashMap::new();
        let mut failed = Vec::new();
        for (p, result) in results {
            match result {
                Ok(applied) => versions.extend(applied),
                Err(e) => failed.push(format!("partition {}: {:#}", p, e)),
            }
        }
        if !failed.is_empty() {
            return Err(EngineError::ReplicationTimeout(format!(
                "transaction {} was {}, but not every partition has confirmed it yet ({}). It will be finished automatically.",
                record.tx,
                if commit { "committed" } else { "aborted" },
                failed.join("; ")
            ))
            .into());
        }
        self.close(record, &versions).await?;
        Ok(versions)
    }

    /// Once every participant has finished: delete the record and, for a committed keyed
    /// transaction, write its idempotency record in the same commit, so a retry replays it.
    /// Until then a retry finds the record (`pending_idempotent`) and is refused.
    async fn close(&self, record: &TxRecord, versions: &HashMap<DocKey, u64>) -> Result<()> {
        let key = DocKey::new(TX_TESSELLATION, record.tx);
        let (doc, seq) = self.read_latest(&key).await?;
        if doc.as_ref().is_none_or(|d| record_of::<TxRecord>(d).is_ok_and(|r| r.closed > 0)) {
            return Ok(());
        }
        let closed = record_document(TX_TESSELLATION, record.tx, &TxRecord { closed: now_ms(), idempotency: None, ..record.clone() })?;
        let mut items = vec![BatchItem { key, op: WalOp::Put(closed), expected_seq: Some(seq) }];
        if let (TxState::Committed, Some(idem)) = (record.state, &record.idempotency) {
            let mut result = idem.result.clone();
            for (index, tessellation, id) in &idem.written {
                // Recovery may not know a version (its participants had already applied).
                if let (Some(Value::Object(entry)), Some(version)) = (result.pointer_mut(&format!("/results/{}", index)), versions.get(&DocKey::new(tessellation, *id))) {
                    entry.insert("version".into(), serde_json::to_value(self.doc_version(tessellation, *id, *version))?);
                }
            }
            let idem_key = DocKey::new(IDEMPOTENCY_TESSELLATION, idem.key.doc_id());
            let (existing, idem_seq) = self.read_latest(&idem_key).await?;
            if existing.is_none() {
                items.push(self.idempotency_item(&idem.key, &result, idem_seq)?);
            }
        }
        // Fails harmlessly if recovery closed it first.
        self.commit(items).await?;
        Ok(())
    }

    /// Whether a transaction with this Idempotency-Key (as stored: scoped to its owner) is
    /// still being finished here.
    pub(crate) async fn pending_idempotent(&self, key: &str) -> Result<bool> {
        for doc in self.all_documents(TX_TESSELLATION).await? {
            let record: TxRecord = record_of(&doc)?;
            if record.closed == 0 && record.idempotency.as_ref().is_some_and(|i| i.key.key == key) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// On the coordinator's partition: finish what a crashed or failed coordinator left.
    /// Returns how many transactions were finished.
    pub(crate) async fn recover_transactions(&self, net: &dyn Participants) -> Result<usize> {
        let timeout = self.prepared.timeout().as_millis() as i64;
        let mut finished = 0;
        for doc in self.all_documents(TX_TESSELLATION).await? {
            let mut record: TxRecord = record_of(&doc)?;
            if record.closed > 0 {
                if now_ms() - record.closed < CLOSED_KEEP_MS {
                    continue;
                }
                // Tell every participant again, then forget it.
                match self.finish_everywhere(&record, net).await {
                    Ok(_) => {
                        let key = DocKey::new(TX_TESSELLATION, record.tx);
                        let (_, seq) = self.read_latest(&key).await?;
                        // Fails harmlessly if another pass forgot it first.
                        let _ = self.commit(vec![BatchItem { key, op: WalOp::Delete { tessellation: TX_TESSELLATION.into(), id: record.tx }, expected_seq: Some(seq) }]).await;
                    }
                    Err(e) => tracing::warn!("⚠️ Transaction {} can't be forgotten yet: {:#}", record.tx, e),
                }
                continue;
            }
            if record.state == TxState::Preparing {
                if now_ms() - record.created < timeout {
                    continue;
                }
                record.state = self.decide(&record, TxState::Aborted).await?;
            }
            // Act on a decision only once it's replicated: a successor without it would
            // find the transaction preparing, and abort it.
            let (_, seq) = self.read_latest(&DocKey::new(TX_TESSELLATION, record.tx)).await?;
            if seq > 0 {
                self.wait_for_acks(seq, &[TX_TESSELLATION]).await?;
            }
            match self.finish_everywhere(&record, net).await {
                Ok(_) => finished += 1,
                Err(e) => tracing::warn!("⚠️ Transaction {} isn't finished yet: {:#}", record.tx, e),
            }
        }
        Ok(finished)
    }

    /// The decision for `tx`, asked by a participant: Some(true) committed, Some(false)
    /// aborted or unknown (never begun, or long finished), None while it's being decided.
    pub(crate) async fn tx_decision(&self, tx: Ulid) -> Result<Option<bool>> {
        let (doc, seq) = self.read_latest(&DocKey::new(TX_TESSELLATION, tx)).await?;
        let Some(doc) = doc else { return Ok(Some(false)) };
        let record: TxRecord = record_of(&doc)?;
        match record.state {
            TxState::Preparing => Ok(None),
            state => {
                self.wait_for_acks(seq, &[TX_TESSELLATION]).await?;
                Ok(Some(state == TxState::Committed))
            }
        }
    }

    /// On a participant: ask the coordinator about prepared records older than twice the
    /// prepare timeout, and finish them as it decided. Returns how many were finished.
    pub(crate) async fn resolve_prepared(&self, net: &dyn Participants) -> Result<usize> {
        let age = 2 * self.prepared.timeout().as_millis() as i64;
        let mut finished = 0;
        for doc in self.all_documents(TX_PREPARED_TESSELLATION).await? {
            let record = super::prepared::PreparedRecord::from_document(&doc)?;
            if now_ms() - record.created < age {
                continue;
            }
            match net.decision(record.coordinator, record.tx).await {
                Ok(Some(commit)) => {
                    self.finish_prepared(record.tx, commit).await?;
                    finished += 1;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("⚠️ Partition {} can't be asked about transaction {}: {:#}", record.coordinator, record.tx, e),
            }
        }
        Ok(finished)
    }
}

// ---------------------------------------------------------------------------
// Between hexes
// ---------------------------------------------------------------------------

/// Documents as (tessellation, ID), as they travel.
type KeyList = Vec<(String, Ulid)>;

/// A lattice call about a transaction, to the Overseer of `partition`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TxCall {
    /// Refused by a hex that isn't in this partition (its map differs from the caller's).
    partition: u32,
    tx: Ulid,
    #[serde(default)]
    coordinator: u32,
    #[serde(default)]
    items: Vec<PreparedItem>,
    /// (tessellation, ID, version) of each document read.
    #[serde(default)]
    reads: Vec<(String, Ulid, u64)>,
    #[serde(default)]
    commit: bool,
    /// A read: the documents wanted.
    #[serde(default)]
    keys: Vec<(String, Ulid)>,
    /// A match: the tessellation, filter (as sent) and most documents wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    matching: Option<(String, Value, usize)>,
    /// A linked delete's prepare: (parents, children shown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cascade: Option<(KeyList, KeyList)>,
    /// A delete's history context (batch ID, kind, who), so every partition records the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<super::deletes::DeleteContext>,
    /// The coordinator holds the enforced parents in other partitions (see
    /// `deletes::foreign_parents`), so this partition doesn't refuse them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    parents_held: bool,
    /// A restore's prepare: documents go back as they were stored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    restoring: bool,
    /// A prepare as the files subsystem (a restore or purge of the trash).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    internal: bool,
    /// A question about the delete history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<super::deletes::HistoryCall>,
    /// A step of building a unique index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index: Option<super::unique::IndexCall>,
    /// A step of moving a slice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moves: Option<super::moves::MoveCall>,
    #[serde(default)]
    cut: Option<super::cuts::CutCall>,
}

/// The answer to a `TxCall`. Sent with 200 even for a refusal, so the refusal (a schema
/// violation, say) reaches the client as it is, under the lattice signature.
#[derive(Debug, Default, Serialize, Deserialize)]
struct TxAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vote: Option<bool>,
    /// A decision call: absent while the transaction is being decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decided: Option<bool>,
    /// A finish: (tessellation, ID, version) of each document written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    versions: Vec<(String, Ulid, u64)>,
    /// A read or a match: each document (None if it doesn't exist) and its version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    documents: Vec<(Option<Document>, u64)>,
    /// The answer to a question about the delete history or a unique index build step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    /// (kind, message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<(String, String)>,
}

/// An error as it travels between partitions: the kinds a client should see as they are.
fn error_to_wire(e: &anyhow::Error) -> (String, String) {
    let (kind, message) = match e.downcast_ref::<EngineError>() {
        Some(EngineError::Invalid(m)) => ("invalid", m.clone()),
        Some(EngineError::Conflict(m)) => ("conflict", m.clone()),
        Some(EngineError::NotFound(m)) => ("not_found", m.clone()),
        Some(EngineError::Unprocessable(m)) => ("unprocessable", m.clone()),
        Some(EngineError::Forbidden(m)) => ("forbidden", m.clone()),
        Some(EngineError::SchemaViolation(m)) => ("schema_violation", m.clone()),
        Some(EngineError::TriggerRejected(m)) => ("trigger_rejected", m.clone()),
        Some(EngineError::ParentMissing(m)) => ("parent_missing", m.clone()),
        Some(EngineError::TooLarge(m)) => ("too_large", m.clone()),
        Some(EngineError::Quarantined(m)) => ("quarantined", m.clone()),
        Some(EngineError::DiskFull(m)) => ("disk_full", m.clone()),
        Some(EngineError::ReplicationTimeout(m)) => ("replication_timeout", m.clone()),
        _ => ("error", format!("{:#}", e)),
    };
    (kind.into(), message)
}

fn error_from_wire(kind: &str, message: String) -> anyhow::Error {
    match kind {
        "invalid" => EngineError::Invalid(message).into(),
        "conflict" => EngineError::Conflict(message).into(),
        "not_found" => EngineError::NotFound(message).into(),
        "unprocessable" => EngineError::Unprocessable(message).into(),
        "forbidden" => EngineError::Forbidden(message).into(),
        "schema_violation" => EngineError::SchemaViolation(message).into(),
        "trigger_rejected" => EngineError::TriggerRejected(message).into(),
        "parent_missing" => EngineError::ParentMissing(message).into(),
        "too_large" => EngineError::TooLarge(message).into(),
        "quarantined" => EngineError::Quarantined(message).into(),
        "disk_full" => EngineError::DiskFull(message).into(),
        "replication_timeout" => EngineError::ReplicationTimeout(message).into(),
        _ => anyhow!(message),
    }
}

impl HexDBEngine {
    /// Answer a lattice call about a transaction (`path`: `/lattice/tx/prepare`, `/finish`,
    /// `/decision`, `/read`, `/match`, `/history` or `/index`), already authenticated as coming from a hex of this lattice and
    /// reaching an Overseer.
    pub async fn answer_tx_call(&self, path: &str, body: &[u8]) -> Value {
        let answer = match self.tx_call(path, body).await {
            Ok(answer) => answer,
            Err(e) => TxAnswer { error: Some(error_to_wire(&e)), ..Default::default() },
        };
        serde_json::to_value(answer).unwrap_or_default()
    }

    async fn tx_call(&self, path: &str, body: &[u8]) -> Result<TxAnswer> {
        let call: TxCall = serde_json::from_slice(body).map_err(|e| EngineError::Invalid(e.to_string()))?;
        let mine = self.my_partition().unwrap_or(0);
        if call.partition != mine {
            return Err(EngineError::Conflict(format!("This hex is in partition {}, not {}; the partition map changed.", mine, call.partition)).into());
        }
        match path.rsplit('/').next().unwrap_or_default() {
            "prepare" => {
                let items = call.items.iter().map(PreparedItem::to_batch).collect();
                let reads: Vec<(DocKey, u64)> = call.reads.into_iter().map(|(t, id, v)| (DocKey::new(&t, id), v)).collect();
                let keys = |list: Vec<(String, Ulid)>| list.into_iter().map(|(t, id)| DocKey::new(&t, id)).collect();
                let cascade = call.cascade.map(|(parents, seen)| Cascade { parents: keys(parents), seen: keys(seen) });
                let prepare = Box::pin(self.prepare_local_with(call.tx, call.coordinator, items, &reads, cascade.as_ref()));
                let prepare = async {
                    match call.context {
                        Some(context) => super::deletes::with_delete_context(context, prepare).await,
                        None => prepare.await,
                    }
                };
                let prepare = async {
                    if call.parents_held {
                        super::deletes::with_parents_held(prepare).await
                    } else {
                        prepare.await
                    }
                };
                let prepare = async {
                    if call.restoring {
                        super::deletes::with_restoring(prepare).await
                    } else {
                        prepare.await
                    }
                };
                let vote = if call.internal { crate::files::as_internal(prepare).await? } else { prepare.await? };
                Ok(TxAnswer { vote: Some(vote), ..Default::default() })
            }
            "finish" => {
                let versions = self.finish_prepared(call.tx, call.commit).await?;
                Ok(TxAnswer { versions: versions.into_iter().map(|(k, v)| (k.tessellation, k.id, v)).collect(), ..Default::default() })
            }
            "read" => {
                let mut documents = Vec::with_capacity(call.keys.len());
                for (tessellation, id) in &call.keys {
                    documents.push(self.read_latest(&DocKey::new(tessellation, *id)).await?);
                }
                Ok(TxAnswer { documents, ..Default::default() })
            }
            "match" => {
                let (tessellation, filter, limit) = call.matching.ok_or_else(|| EngineError::Invalid("A match names a tessellation and filter.".into()))?;
                let documents = self.local_matches(&tessellation, &filter, limit).await?.into_iter().map(|(d, s)| (Some(d), s)).collect();
                Ok(TxAnswer { documents, ..Default::default() })
            }
            "decision" => Ok(TxAnswer { decided: self.tx_decision(call.tx).await?, ..Default::default() }),
            "history" => {
                let question = call.history.ok_or_else(|| EngineError::Invalid("A history call names its question.".into()))?;
                Ok(TxAnswer { value: Some(Box::pin(self.answer_history(question)).await?), ..Default::default() })
            }
            "index" => {
                let step = call.index.ok_or_else(|| EngineError::Invalid("An index call names its step.".into()))?;
                Ok(TxAnswer { value: Some(Box::pin(self.answer_index(step)).await?), ..Default::default() })
            }
            "cut" => {
                let step = call.cut.ok_or_else(|| EngineError::Invalid("A cut call names its step.".into()))?;
                Ok(TxAnswer { value: Some(self.answer_cut(step).await?), ..Default::default() })
            }
            "move" => {
                let step = call.moves.ok_or_else(|| EngineError::Invalid("A move call names its step.".into()))?;
                Ok(TxAnswer { value: Some(Box::pin(self.answer_move(step)).await?), ..Default::default() })
            }
            other => Err(EngineError::NotFound(format!("No transaction call '{}'.", other)).into()),
        }
    }

    /// This partition's documents of `tessellation` matching `filter` (as a request sends
    /// it), at most `limit`, with their versions.
    pub(crate) async fn local_matches(&self, tessellation: &str, filter: &Value, limit: usize) -> Result<Vec<(Document, u64)>> {
        if !self.tessellation_exists(tessellation) {
            return Ok(Vec::new());
        }
        let filter = crate::filter::Filter::parse(filter).map_err(|e| EngineError::Invalid(e.to_string()))?;
        let mut out = Vec::new();
        for doc in self.matching_documents(tessellation, &filter).await?.into_iter().take(limit) {
            let (latest, seq) = self.read_latest(&DocKey::new(tessellation, doc.id)).await?;
            if let Some(latest) = latest.filter(|d| filter.matches(d)) {
                out.push((latest, seq));
            }
        }
        Ok(out)
    }

    /// On an Overseer: finish what failures left of transactions across partitions, as
    /// the coordinator's partition and as a participant.
    pub async fn recover_cross_partition(&self) {
        let net = LatticeParticipants(self);
        if let Err(e) = self.recover_transactions(&net).await {
            tracing::warn!("⚠️ Recovering transactions across partitions failed: {:#}", e);
        }
        if let Err(e) = self.resolve_prepared(&net).await {
            tracing::warn!("⚠️ Resolving prepared transactions failed: {:#}", e);
        }
    }
}

/// The partitions' Overseers, reached with signed lattice calls; this hex's own partition
/// directly.
pub(crate) struct LatticeParticipants<'a>(pub &'a HexDBEngine);

impl LatticeParticipants<'_> {
    fn is_mine(&self, partition: u32) -> bool {
        self.0.my_partition().unwrap_or(0) == partition && self.0.is_writable()
    }

    /// A signed call to the partition's Overseer; `timeout` if longer than a vote's.
    async fn call(&self, path: &str, call: &TxCall, timeout: Option<Duration>) -> Result<TxAnswer> {
        let engine = self.0;
        let overseer = {
            let map = engine.partition_map();
            let peers = engine.peers.lock().await;
            peers
                .iter()
                .find(|p| p.status == "active" && p.hex.role == crate::network::discovery::ROLE_OVERSEER && map.partition_of_hex(&p.hex.id) == Some(call.partition))
                .map(|p| p.hex.clone())
        };
        let overseer = overseer.ok_or_else(|| EngineError::PartitionUnavailable(format!("Partition {} has no Overseer reachable from this hex.", call.partition)))?;
        let timeout = timeout.unwrap_or(engine.prepared.timeout() + Duration::from_secs(5));
        let bytes = crate::replication::post_to_peer_for(engine, &overseer, path, &serde_json::to_value(call)?, timeout).await?;
        let answer: TxAnswer = serde_json::from_slice(&bytes)?;
        match answer.error {
            Some((kind, message)) => Err(error_from_wire(&kind, message)),
            None => Ok(answer),
        }
    }

    /// A question about the delete history to `partition` (see `HexDBEngine::answer_history`).
    pub(crate) async fn history(&self, partition: u32, question: super::deletes::HistoryCall) -> Result<Value> {
        if self.is_mine(partition) {
            return Box::pin(self.0.answer_history(question)).await;
        }
        let call = TxCall { history: Some(question), ..Self::base(partition, Ulid::nil()) };
        Ok(self.call("/lattice/tx/history", &call, None).await?.value.unwrap_or(Value::Null))
    }

    /// A step of building a unique index in `partition` (see `HexDBEngine::answer_index`).
    /// Reserving a large tessellation's values takes a while: up to an hour.
    pub(crate) async fn index(&self, partition: u32, step: super::unique::IndexCall) -> Result<Value> {
        if self.is_mine(partition) {
            return Box::pin(self.0.answer_index(step)).await;
        }
        let call = TxCall { index: Some(step), ..Self::base(partition, Ulid::nil()) };
        Ok(self.call("/lattice/tx/index", &call, Some(Duration::from_secs(3600))).await?.value.unwrap_or(Value::Null))
    }

    /// A step of taking a cut in `partition` (see `engine::cuts`).
    pub(crate) async fn cut(&self, partition: u32, step: super::cuts::CutCall) -> Result<Value> {
        if self.is_mine(partition) {
            return self.0.answer_cut(step).await;
        }
        let call = TxCall { cut: Some(step), ..Self::base(partition, Ulid::nil()) };
        Ok(self.call("/lattice/tx/cut", &call, Some(Duration::from_secs(3))).await?.value.unwrap_or(Value::Null))
    }

    /// A step of a slice move in `partition` (see `moves`). A page of a copy can take a while.
    pub(crate) async fn moves(&self, partition: u32, step: super::moves::MoveCall) -> Result<Value> {
        if self.is_mine(partition) {
            return Box::pin(self.0.answer_move(step)).await;
        }
        let call = TxCall { moves: Some(step), ..Self::base(partition, Ulid::nil()) };
        Ok(self.call("/lattice/tx/move", &call, Some(Duration::from_secs(60))).await?.value.unwrap_or(Value::Null))
    }

    fn base(partition: u32, tx: Ulid) -> TxCall {
        TxCall { partition, tx, coordinator: 0, items: Vec::new(), reads: Vec::new(), commit: false, keys: Vec::new(), matching: None, cascade: None, context: None, parents_held: false, restoring: false, internal: false, history: None, index: None, cut: None, moves: None }
    }
}

#[async_trait]
impl Participants for LatticeParticipants<'_> {
    async fn prepare(&self, partition: u32, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: Vec<(DocKey, u64)>, cascade: Option<Cascade>) -> Result<bool> {
        if self.is_mine(partition) {
            return self.0.prepare_local_with(tx, coordinator, items, &reads, cascade.as_ref()).await;
        }
        let pairs = |keys: Vec<DocKey>| keys.into_iter().map(|k| (k.tessellation, k.id)).collect();
        let call = TxCall {
            coordinator,
            items: items.iter().map(PreparedItem::from_batch).collect::<Result<_>>()?,
            reads: reads.into_iter().map(|(k, v)| (k.tessellation, k.id, v)).collect(),
            cascade: cascade.map(|c| (pairs(c.parents), pairs(c.seen))),
            context: Some(super::deletes::current_context()),
            parents_held: super::deletes::parents_held(),
            restoring: super::deletes::is_restoring(),
            internal: crate::files::is_internal(),
            ..Self::base(partition, tx)
        };
        self.call("/lattice/tx/prepare", &call, None).await?.vote.ok_or_else(|| anyhow!("partition {} answered a prepare without a vote", partition))
    }

    async fn finish(&self, partition: u32, tx: Ulid, commit: bool) -> Result<Vec<(DocKey, u64)>> {
        if self.is_mine(partition) {
            return self.0.finish_prepared(tx, commit).await;
        }
        let answer = self.call("/lattice/tx/finish", &TxCall { commit, ..Self::base(partition, tx) }, None).await?;
        Ok(answer.versions.into_iter().map(|(t, id, v)| (DocKey::new(&t, id), v)).collect())
    }

    async fn read(&self, partition: u32, keys: Vec<DocKey>) -> Result<Vec<(Option<Document>, u64)>> {
        if self.is_mine(partition) {
            let mut out = Vec::with_capacity(keys.len());
            for key in &keys {
                out.push(self.0.read_latest(key).await?);
            }
            return Ok(out);
        }
        let wanted = keys.len();
        let call = TxCall { keys: keys.into_iter().map(|k| (k.tessellation, k.id)).collect(), ..Self::base(partition, Ulid::nil()) };
        let documents = self.call("/lattice/tx/read", &call, None).await?.documents;
        if documents.len() != wanted {
            return Err(anyhow!("partition {} answered {} of {} documents", partition, documents.len(), wanted));
        }
        Ok(documents)
    }

    async fn matching(&self, partition: u32, tessellation: &str, filter: Value, limit: usize) -> Result<Vec<(Document, u64)>> {
        if self.is_mine(partition) {
            return self.0.local_matches(tessellation, &filter, limit).await;
        }
        let call = TxCall { matching: Some((tessellation.to_string(), filter, limit)), ..Self::base(partition, Ulid::nil()) };
        let documents = self.call("/lattice/tx/match", &call, None).await?.documents;
        documents.into_iter().map(|(d, s)| d.map(|d| (d, s)).ok_or_else(|| anyhow!("partition {} answered a match without its document", partition))).collect()
    }

    async fn decision(&self, partition: u32, tx: Ulid) -> Result<Option<bool>> {
        if self.is_mine(partition) {
            return self.0.tx_decision(tx).await;
        }
        Ok(self.call("/lattice/tx/decision", &Self::base(partition, tx), None).await?.decided)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Partitions as in-process engines, with injected failures: (call, partition, after),
    /// where `after` means the call ran but its reply was lost.
    struct Net {
        engines: Vec<Arc<HexDBEngine>>,
        faults: Mutex<Vec<(&'static str, u32, bool)>>,
    }

    impl Net {
        fn fault(&self, call: &'static str, partition: u32) -> Option<bool> {
            let mut faults = self.faults.lock().unwrap();
            let at = faults.iter().position(|(c, p, _)| *c == call && *p == partition)?;
            Some(faults.remove(at).2)
        }
    }

    #[async_trait]
    impl Participants for Net {
        async fn prepare(&self, partition: u32, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: Vec<(DocKey, u64)>, cascade: Option<Cascade>) -> Result<bool> {
            let fault = self.fault("prepare", partition);
            if fault == Some(false) {
                return Err(anyhow!("unreachable"));
            }
            let vote = self.engines[partition as usize].prepare_local_with(tx, coordinator, items, &reads, cascade.as_ref()).await;
            if fault == Some(true) {
                return Err(anyhow!("reply lost"));
            }
            vote
        }

        async fn finish(&self, partition: u32, tx: Ulid, commit: bool) -> Result<Vec<(DocKey, u64)>> {
            let fault = self.fault("finish", partition);
            if fault == Some(false) {
                return Err(anyhow!("unreachable"));
            }
            let versions = self.engines[partition as usize].finish_prepared(tx, commit).await?;
            if fault == Some(true) {
                return Err(anyhow!("reply lost"));
            }
            Ok(versions)
        }

        async fn read(&self, partition: u32, keys: Vec<DocKey>) -> Result<Vec<(Option<Document>, u64)>> {
            let mut out = Vec::new();
            for key in &keys {
                out.push(self.engines[partition as usize].read_latest(key).await?);
            }
            Ok(out)
        }

        async fn matching(&self, partition: u32, tessellation: &str, filter: Value, limit: usize) -> Result<Vec<(Document, u64)>> {
            self.engines[partition as usize].local_matches(tessellation, &filter, limit).await
        }

        async fn decision(&self, partition: u32, tx: Ulid) -> Result<Option<bool>> {
            self.engines[partition as usize].tx_decision(tx).await
        }
    }

    async fn two_partitions() -> (Net, Vec<std::path::PathBuf>) {
        let mut engines = Vec::new();
        let mut dirs = Vec::new();
        for _ in 0..2 {
            let (engine, dir) = crate::engine::test_engine().await;
            // Long enough that no slow machine times out a vote; recovery tests shorten it.
            engine.prepared.set_timeout(Duration::from_secs(30));
            engines.push(Arc::new(engine));
            dirs.push(dir);
        }
        (Net { engines, faults: Mutex::new(Vec::new()) }, dirs)
    }

    async fn balance(engine: &HexDBEngine, id: Ulid) -> (Value, u64) {
        let (doc, seq) = engine.read_latest(&DocKey::new("accounts", id)).await.unwrap();
        (doc.unwrap().data_json()["balance"].clone(), seq)
    }

    fn set_balance(id: Ulid, balance: i64, expected: u64) -> BatchItem {
        let doc = Document { id, tessellation: "accounts".into(), data: crate::document::infer_fields_from_json(&json!({ "balance": balance })), ttl: None };
        BatchItem { key: DocKey::new("accounts", id), op: WalOp::Put(doc), expected_seq: Some(expected) }
    }

    /// A transfer of 30 from an account in partition 0 to one in partition 1.
    async fn transfer(net: &Net, a: Ulid, b: Ulid) -> Result<Option<HashMap<DocKey, u64>>> {
        let (_, va) = balance(&net.engines[0], a).await;
        let (_, vb) = balance(&net.engines[1], b).await;
        let mut parts = BTreeMap::new();
        parts.insert(0, Part { items: vec![set_balance(a, 70, va)], reads: vec![], cascade: None });
        parts.insert(1, Part { items: vec![set_balance(b, 30, vb)], reads: vec![], cascade: None });
        net.engines[0].coordinate(0, parts, net, None).await
    }

    async fn leftovers(net: &Net) -> usize {
        let mut n = 0;
        for engine in &net.engines {
            n += engine.all_documents(TX_TESSELLATION).await.unwrap().iter().filter(|d| record_of::<TxRecord>(d).unwrap().closed == 0).count();
            n += engine.all_documents(TX_PREPARED_TESSELLATION).await.unwrap().len();
            n += engine.prepared.held_count();
        }
        n
    }

    #[tokio::test]
    async fn a_transaction_commits_in_both_partitions_or_neither() {
        let (net, dirs) = two_partitions().await;
        let a = net.engines[0].insert_json("accounts", json!({ "balance": 100 }), None).await.unwrap().id;
        let b = net.engines[1].insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
        let versions = transfer(&net, a, b).await.unwrap().unwrap();
        let ((ba, va), (bb, vb)) = (balance(&net.engines[0], a).await, balance(&net.engines[1], b).await);
        assert_eq!((ba, bb), (json!(70), json!(30)));
        assert_eq!((versions[&DocKey::new("accounts", a)], versions[&DocKey::new("accounts", b)]), (va, vb), "each document's version, as stored");
        assert_eq!(leftovers(&net).await, 0);

        // A version that changes before partition 1 prepares: it votes no, nothing is written.
        let (_, va) = balance(&net.engines[0], a).await;
        let (_, vb) = balance(&net.engines[1], b).await;
        net.engines[1].patch_documents("accounts", vec![(b.to_string(), json!({ "note": "moved" }))], None, None).await.unwrap();
        let mut parts = BTreeMap::new();
        parts.insert(0, Part { items: vec![set_balance(a, 0, va)], reads: vec![], cascade: None });
        parts.insert(1, Part { items: vec![set_balance(b, 100, vb)], reads: vec![], cascade: None });
        assert!(net.engines[0].coordinate(0, parts, &net, None).await.unwrap().is_none());
        assert_eq!((balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0), (json!(70), json!(30)));
        assert_eq!(leftovers(&net).await, 0);
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A partition restored to a cut can hold a prepared part of a transaction its
    /// coordinator had already closed: the closed record still answers the decision, and
    /// before recovery forgets it, it tells every participant again.
    #[tokio::test]
    async fn a_closed_transaction_still_answers_until_recovery_forgets_it() {
        let (net, dirs) = two_partitions().await;
        let a = net.engines[0].insert_json("accounts", json!({ "balance": 100 }), None).await.unwrap().id;
        let b = net.engines[1].insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
        transfer(&net, a, b).await.unwrap().unwrap();
        let records = net.engines[0].all_documents(TX_TESSELLATION).await.unwrap();
        let record: TxRecord = record_of(&records[0]).unwrap();
        assert!(record.closed > 0 && record.state == TxState::Committed);
        assert_eq!(net.engines[0].tx_decision(record.tx).await.unwrap(), Some(true), "closed, but still the decision");
        // A partition restored to a cut before it finished, while its coordinator's position
        // is after the close: its part is prepared, the coordinator's record closed.
        let tx = Ulid::generate();
        let (_, vb) = balance(&net.engines[1], b).await;
        assert!(net.engines[1].prepare_local(tx, 0, vec![set_balance(b, 31, vb)], &[]).await.unwrap());
        let write = |closed: i64| {
            let doc = record_document(TX_TESSELLATION, tx, &TxRecord { tx, participants: vec![1], state: TxState::Committed, created: 1, idempotency: None, closed }).unwrap();
            net.engines[0].commit(vec![BatchItem { key: DocKey::new(TX_TESSELLATION, tx), op: WalOp::Put(doc), expected_seq: None }])
        };
        write(now_ms()).await.unwrap();
        assert_eq!(net.engines[0].tx_decision(tx).await.unwrap(), Some(true), "closed, but still the decision");
        // Too recent to forget: left alone.
        net.engines[0].recover_transactions(&net).await.unwrap();
        assert_eq!(balance(&net.engines[1], b).await.0, json!(30));
        // Old enough (as after a restore): partition 1 is told again and commits, then it's forgotten.
        write(1).await.unwrap();
        net.engines[0].recover_transactions(&net).await.unwrap();
        assert_eq!(balance(&net.engines[1], b).await.0, json!(31));
        assert!(net.engines[0].all_documents(TX_TESSELLATION).await.unwrap().iter().all(|d| record_of::<TxRecord>(d).unwrap().tx != tx));
        assert_eq!(leftovers(&net).await, 0);
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A failure before and after each durable record, in the coordinator and in a
    /// participant: after recovery, the transfer is entirely applied or entirely absent,
    /// and nothing is left prepared.
    #[tokio::test]
    async fn every_failure_ends_all_or_nothing() {
        // (where, expected outcome after recovery: Some(applied) where it's determined)
        let cases: Vec<(&str, Option<bool>)> = vec![
            ("crash:begun", Some(false)),
            ("crash:prepared", Some(false)),
            ("crash:decided", Some(true)),
            ("prepare:1:before", Some(false)),
            ("prepare:1:after", Some(false)),
            ("prepare:0:after", Some(false)),
            ("finish:1:before", Some(true)),
            ("finish:1:after", Some(true)),
            ("finish:0:before", Some(true)),
        ];
        for (case, expected) in cases {
            let (net, dirs) = two_partitions().await;
            let a = net.engines[0].insert_json("accounts", json!({ "balance": 100 }), None).await.unwrap().id;
            let b = net.engines[1].insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
            let parts: Vec<&str> = case.split(':').collect();
            match parts.as_slice() {
                ["crash", step] => net.engines[0].prepared.crash_at(match *step {
                    "begun" => "begun",
                    "prepared" => "prepared",
                    _ => "decided",
                }),
                [call, p, when] => net.faults.lock().unwrap().push((if *call == "prepare" { "prepare" } else { "finish" }, p.parse().unwrap(), *when == "after")),
                _ => unreachable!(),
            }
            let first = transfer(&net, a, b).await;
            assert!(first.is_err(), "{}: the failure is reported, got {:?}", case, first);

            // Recovery, after the records are old enough.
            for engine in &net.engines {
                engine.prepared.set_timeout(Duration::from_millis(100));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            for engine in &net.engines {
                engine.resolve_prepared(&net).await.unwrap();
            }
            net.engines[0].recover_transactions(&net).await.unwrap();
            for engine in &net.engines {
                engine.resolve_prepared(&net).await.unwrap();
            }

            let (ba, bb) = (balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0);
            let applied = (ba.clone(), bb.clone()) == (json!(70), json!(30));
            assert!(applied || (ba.clone(), bb.clone()) == (json!(100), json!(0)), "{}: half applied: {} and {}", case, ba, bb);
            if let Some(expected) = expected {
                assert_eq!(applied, expected, "{}", case);
            }
            assert_eq!(leftovers(&net).await, 0, "{}: records or holds left", case);
            for dir in dirs {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// Two engines as the two partitions of one split lattice.
    fn split(net: &Net) -> crate::partitioning::PartitionMap {
        use crate::partitioning::{Partition, PartitionMap};
        let low: crate::slicing::SliceMask = (1u64 << 32) - 1;
        let map = PartitionMap {
            generations: Default::default(),
            epoch: 2,
            partitions: vec![
                Partition { id: 0, slices: low, hexes: vec![net.engines[0].id.to_string()] },
                Partition { id: 1, slices: !low, hexes: vec![net.engines[1].id.to_string()] },
            ],
        };
        for engine in &net.engines {
            engine.set_partition_map_for_test(map.clone());
        }
        map
    }

    fn op(kind: crate::engine::transactions::TxOpKind, tessellation: &str, id: Option<Ulid>, data: Option<Value>, if_match: Option<Value>) -> crate::engine::transactions::TxOperation {
        crate::engine::transactions::TxOperation {
            kind,
            tessellation: tessellation.into(),
            id,
            data,
            ttl: None,
            if_version: None,
            if_match: if_match.map(|f| crate::filter::Filter::parse(&f).unwrap()),
            filter: None,
            filter_source: None,
        }
    }

    /// A transaction on a split lattice, naming documents in both partitions: read from the
    /// other partition, committed in both, with each document's version in the results.
    #[tokio::test]
    async fn a_transaction_spans_partitions() {
        use crate::engine::transactions::TxOpKind::{Get, Insert, Patch};
        let (net, dirs) = two_partitions().await;
        let map = split(&net);
        let a = net.engines[0].insert_json("accounts", json!({ "balance": 100 }), None).await.unwrap().id;
        let b = net.engines[1].insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
        assert_eq!((map.partition_of("accounts", a), map.partition_of("accounts", b)), (0, 1));
        net.engines[1].ensure_tessellation("accounts").unwrap();
        net.engines[0].ensure_tessellation("accounts").unwrap();
        let ops = vec![
            op(Get, "accounts", Some(b), None, None),
            op(Patch, "accounts", Some(a), Some(json!({ "balance": 70 })), Some(json!({ "balance": { "$gte": 30 } }))),
            op(Patch, "accounts", Some(b), Some(json!({ "balance": 30 })), None),
            op(Insert, "accounts", None, Some(json!({ "balance": 0, "memo": "ledger" })), None),
        ];
        let result = net.engines[0].run_transaction(&ops, None, &net).await.unwrap().value;
        assert_eq!(result.results[0].document.as_ref().unwrap()["balance"], json!(0), "read from partition 1");
        let ((ba, va), (bb, vb)) = (balance(&net.engines[0], a).await, balance(&net.engines[1], b).await);
        assert_eq!((ba, bb), (json!(70), json!(30)));
        assert_eq!((result.results[1].version.map(|v| v.seq), result.results[2].version.map(|v| v.seq)), (Some(va), Some(vb)));
        assert_eq!(result.writes, 3);
        assert_eq!(leftovers(&net).await, 0);

        // A failed precondition in the other partition's document: nothing written anywhere.
        let ops = vec![
            op(Patch, "accounts", Some(a), Some(json!({ "balance": 0 })), None),
            op(Patch, "accounts", Some(b), Some(json!({ "balance": 100 })), Some(json!({ "balance": { "$gte": 1000 } }))),
        ];
        assert!(net.engines[0].run_transaction(&ops, None, &net).await.is_err());
        assert_eq!((balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0), (json!(70), json!(30)));

        // A document only read is held until the transaction finishes.
        let tx = Ulid::generate();
        let (_, vb) = balance(&net.engines[1], b).await;
        assert!(net.engines[1].prepare_local(tx, 0, vec![], &[(DocKey::new("accounts", b), vb)]).await.unwrap());
        net.engines[1].prepared.set_wait(Duration::from_millis(100));
        assert!(net.engines[1].patch_documents("accounts", vec![(b.to_string(), json!({ "balance": 5 }))], None, None).await.is_err());
        net.engines[1].finish_prepared(tx, false).await.unwrap();
        for engine in &net.engines {
            engine.set_partition_map_for_test(crate::partitioning::PartitionMap::default());
        }
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A unique value on a split lattice is reserved where its hash places it: a second
    /// document can't take it from either partition, and once its holder lets go, the
    /// stale reservation is taken over.
    #[tokio::test]
    async fn unique_values_hold_across_partitions() {
        use crate::engine::transactions::TxOperation;
        let (net, dirs) = two_partitions().await;
        for engine in &net.engines {
            engine.ensure_tessellation("people").unwrap();
            engine.create_index("people", crate::IndexDef { name: "email".into(), fields: vec!["email".into()], unique: true, ..Default::default() }).await.unwrap();
        }
        split(&net);
        let insert = |email: &str| TxOperation::from_json(&json!({ "op": "insert", "tessellation": "people", "data": { "email": email } }), 0).unwrap();
        let mut first = Vec::new();
        // From each partition, several values: some reservations land in the writer's
        // partition, some in the other.
        for (i, email) in ["a@x", "b@x", "c@x", "d@x", "e@x", "f@x"].iter().enumerate() {
            let done = net.engines[i % 2].run_transaction(&[insert(email)], None, &net).await.unwrap().value;
            first.push((i % 2, done.results[0].id.clone()));
            let again = net.engines[(i + 1) % 2].run_transaction(&[insert(email)], None, &net).await.unwrap_err();
            assert!(matches!(again.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))), "{}: {:#}", email, again);
        }
        let mut reservations = 0;
        for engine in &net.engines {
            if engine.tessellation_exists(crate::engine::unique::UNIQUE_TESSELLATION) {
                reservations += engine.list_documents(crate::engine::unique::UNIQUE_TESSELLATION, None, 100).await.unwrap().documents.len();
            }
        }
        assert_eq!(reservations, 6);
        // Deleting the holder leaves its reservation; the next writer takes it over.
        let (at, id) = first[0].clone();
        let delete = TxOperation::from_json(&json!({ "op": "delete", "tessellation": "people", "id": id }), 0).unwrap();
        net.engines[at].run_transaction(&[delete], None, &net).await.unwrap();
        net.engines[1 - at].run_transaction(&[insert("a@x")], None, &net).await.unwrap();
        assert_eq!(leftovers(&net).await, 0);
        for engine in &net.engines {
            engine.set_partition_map_for_test(crate::partitioning::PartitionMap::default());
        }
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// delete_where on a split lattice deletes the matches in every partition, together.
    #[tokio::test]
    async fn delete_where_spans_partitions() {
        let (net, dirs) = two_partitions().await;
        split(&net);
        for (i, engine) in net.engines.iter().enumerate() {
            for n in 0..3 {
                engine.insert_json("accounts", json!({ "closed": n < 2, "owner": i }), None).await.unwrap();
            }
        }
        let op = crate::engine::transactions::TxOperation::from_json(&json!({ "op": "delete_where", "tessellation": "accounts", "filter": { "closed": true } }), 0).unwrap();
        let result = net.engines[0].run_transaction(&[op], None, &net).await.unwrap().value;
        assert_eq!(result.results[0].document.as_ref().unwrap()["deleted"], json!(4));
        for engine in &net.engines {
            let left = engine.list_documents("accounts", None, 10).await.unwrap().documents;
            assert_eq!(left.len(), 1, "one open account left in each partition");
            assert_eq!(left[0].data_json()["closed"], json!(false));
        }
        assert_eq!(leftovers(&net).await, 0);
        for engine in &net.engines {
            engine.set_partition_map_for_test(crate::partitioning::PartitionMap::default());
        }
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A keyed transaction across partitions: a retry replays it, even after a crash left it
    /// to recovery (refused while it's being finished), and it's applied once.
    #[tokio::test]
    async fn a_keyed_transaction_across_partitions_is_applied_once() {
        use crate::engine::transactions::TxOpKind::Patch;
        let (net, dirs) = two_partitions().await;
        let map = split(&net);
        let a = net.engines[0].insert_json("accounts", json!({ "balance": 100 }), None).await.unwrap().id;
        let b = net.engines[1].insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
        // Keys whose home is partition 0, the coordinator here.
        let key = |n: &str| (0..).map(|i| IdempotencyKey::new(&format!("{}-{}", n, i), b"transfer").unwrap()).find(|k| k.home_partition(&map) == 0).unwrap();
        let ops = |amount: i64| {
            vec![
                op(Patch, "accounts", Some(a), Some(json!({ "balance": 100 - amount })), None),
                op(Patch, "accounts", Some(b), Some(json!({ "balance": amount })), None),
            ]
        };

        let first = net.engines[0].run_transaction(&ops(30), Some(key("t")), &net).await.unwrap();
        assert!(!first.replayed);
        let again = net.engines[0].run_transaction(&ops(30), Some(key("t")), &net).await.unwrap();
        assert!(again.replayed, "the retry replays the stored result");
        assert_eq!(again.value, first.value);
        assert_eq!((balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0), (json!(70), json!(30)));

        // The coordinator fails once the decision is recorded: the retry is refused until
        // recovery finishes the transaction, then replays it; it's applied once.
        net.engines[0].prepared.crash_at("decided");
        assert!(net.engines[0].run_transaction(&ops(50), Some(key("u")), &net).await.is_err());
        let refused = net.engines[0].run_transaction(&ops(50), Some(key("u")), &net).await.unwrap_err();
        assert!(format!("{:#}", refused).contains("still being finished"), "{:#}", refused);
        net.engines[0].recover_transactions(&net).await.unwrap();
        let replay = net.engines[0].run_transaction(&ops(50), Some(key("u")), &net).await.unwrap();
        assert!(replay.replayed);
        assert_eq!((balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0), (json!(50), json!(50)));
        assert_eq!(leftovers(&net).await, 0);

        // A key whose home is the other partition is refused here (the API routes it there).
        let theirs = (0..).map(|i| IdempotencyKey::new(&format!("v-{}", i), b"x").unwrap()).find(|k| k.home_partition(&map) == 1).unwrap();
        let refused = net.engines[0].run_transaction(&ops(10), Some(theirs), &net).await.unwrap_err();
        assert!(format!("{:#}", refused).contains("partition 1"), "{:#}", refused);
        for engine in &net.engines {
            engine.set_partition_map_for_test(crate::partitioning::PartitionMap::default());
        }
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A prepare that lands after its transaction was aborted and its record deleted: the
    /// participant asks, finds no record, and drops it.
    /// The lattice calls, answered by one engine: votes, decisions and refusals arrive as
    /// they were given.
    #[tokio::test]
    async fn lattice_calls_carry_votes_and_refusals() {
        let (net, dirs) = two_partitions().await;
        let engine = &net.engines[0];
        let b = engine.insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
        let (_, vb) = balance(engine, b).await;
        let tx = Ulid::generate();
        let call = |path: &'static str, call: TxCall| async move { serde_json::from_value::<TxAnswer>(engine.answer_tx_call(path, &serde_json::to_vec(&call).unwrap()).await).unwrap() };
        let item = PreparedItem::from_batch(&set_balance(b, 30, vb)).unwrap();
        let answer = call("/lattice/tx/prepare", TxCall { items: vec![item.clone()], ..LatticeParticipants::base(0, tx) }).await;
        assert_eq!(answer.vote, Some(true));
        // The same document again, for another transaction: refused, and the refusal survives the trip.
        let answer = call("/lattice/tx/prepare", TxCall { items: vec![item], ..LatticeParticipants::base(0, Ulid::generate()) }).await;
        let (kind, message) = answer.error.unwrap();
        assert!(matches!(error_from_wire(&kind, message).downcast_ref::<EngineError>(), Some(EngineError::Conflict(m)) if m.starts_with("prepared")));
        // Another partition's call is refused.
        assert!(call("/lattice/tx/finish", LatticeParticipants::base(1, tx)).await.error.is_some());
        // No `_tx` record here: the coordinator's answer is "aborted".
        assert_eq!(call("/lattice/tx/decision", LatticeParticipants::base(0, tx)).await.decided, Some(false));
        call("/lattice/tx/finish", TxCall { commit: true, ..LatticeParticipants::base(0, tx) }).await;
        assert_eq!(balance(engine, b).await.0, json!(30));
        assert_eq!(leftovers(&net).await, 0);
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_late_prepare_is_dropped() {
        let (net, dirs) = two_partitions().await;
        net.engines[1].prepared.set_timeout(Duration::from_millis(100));
        let b = net.engines[1].insert_json("accounts", json!({ "balance": 0 }), None).await.unwrap().id;
        let (_, vb) = balance(&net.engines[1], b).await;
        assert!(net.engines[1].prepare_local(Ulid::generate(), 0, vec![set_balance(b, 30, vb)], &[]).await.unwrap());
        assert_eq!(net.engines[1].resolve_prepared(&net).await.unwrap(), 0, "too young to ask about");
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(net.engines[1].resolve_prepared(&net).await.unwrap(), 1);
        assert_eq!(balance(&net.engines[1], b).await.0, json!(0));
        assert_eq!(leftovers(&net).await, 0);
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
