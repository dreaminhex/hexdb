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
    writes::BatchItem,
    EngineError, HexDBEngine,
};
use crate::{hex::DocKey, wal::WalOp};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;
use ulid::Ulid;

/// How a coordinator reaches each partition's Overseer, its own included.
#[async_trait]
pub(crate) trait Participants: Send + Sync {
    /// Prepare a part (see `HexDBEngine::prepare_local`): Ok(true) votes yes, Ok(false) no.
    async fn prepare(&self, partition: u32, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: Vec<(DocKey, u64)>) -> Result<bool>;
    /// Apply (`commit`) or drop a part (see `HexDBEngine::finish_prepared`).
    async fn finish(&self, partition: u32, tx: Ulid, commit: bool) -> Result<()>;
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
}

/// One partition's part of a transaction: its batch, and the versions of what it read.
#[cfg_attr(not(test), allow(dead_code))] // Transactions across partitions (stage 3, step 4) build it.
pub(crate) struct Part {
    pub items: Vec<BatchItem>,
    pub reads: Vec<(DocKey, u64)>,
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

impl HexDBEngine {
    /// Run a transaction across partitions, coordinated by this hex, the Overseer of
    /// partition `me`. Ok(true) once every partition has applied it; Ok(false) if a version
    /// changed (nothing was written). An error if a participant refused the batch (its
    /// error), didn't answer in time, or the transaction was decided but not yet applied
    /// everywhere (recovery finishes it).
    #[cfg_attr(not(test), allow(dead_code))] // Transactions across partitions (stage 3, step 4) call it.
    pub(crate) async fn coordinate(&self, me: u32, parts: BTreeMap<u32, Part>, net: &dyn Participants) -> Result<bool> {
        self.ensure_system_tessellation(TX_TESSELLATION)?;
        let tx = Ulid::generate();
        let mut record = TxRecord { tx, participants: parts.keys().copied().collect(), state: TxState::Preparing, created: now_ms() };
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
            let vote = tokio::time::timeout(timeout, net.prepare(partition, tx, me, part.items, part.reads)).await;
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

        self.finish_everywhere(&record, net).await?;
        match (record.state, refusal) {
            (TxState::Committed, _) => Ok(true),
            (_, Some(e)) => Err(e),
            _ => Ok(false),
        }
    }

    /// Record the decision for a transaction that's preparing; returns the decision that
    /// stands (another may have been recorded first).
    async fn decide(&self, record: &TxRecord, state: TxState) -> Result<TxState> {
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

    /// Tell every participant the decision, then delete the record. An error, leaving the
    /// record for recovery, if any participant didn't confirm.
    async fn finish_everywhere(&self, record: &TxRecord, net: &dyn Participants) -> Result<()> {
        let commit = record.state == TxState::Committed;
        let results = futures::future::join_all(record.participants.iter().map(|p| async move { (*p, net.finish(*p, record.tx, commit).await) })).await;
        let failed: Vec<String> = results.into_iter().filter_map(|(p, r)| r.err().map(|e| format!("partition {}: {:#}", p, e))).collect();
        if !failed.is_empty() {
            return Err(EngineError::ReplicationTimeout(format!(
                "transaction {} was {}, but not every partition has confirmed it yet ({}). It will be finished automatically.",
                record.tx,
                if commit { "committed" } else { "aborted" },
                failed.join("; ")
            ))
            .into());
        }
        let key = DocKey::new(TX_TESSELLATION, record.tx);
        let (doc, seq) = self.read_latest(&key).await?;
        if doc.is_some() {
            // Fails harmlessly if recovery deleted it first.
            self.commit(vec![BatchItem { key, op: WalOp::Delete { tessellation: TX_TESSELLATION.into(), id: record.tx }, expected_seq: Some(seq) }]).await?;
        }
        Ok(())
    }

    /// On the coordinator's partition: finish what a crashed or failed coordinator left.
    /// Returns how many transactions were finished.
    pub(crate) async fn recover_transactions(&self, net: &dyn Participants) -> Result<usize> {
        let timeout = self.prepared.timeout().as_millis() as i64;
        let mut finished = 0;
        for doc in self.all_documents(TX_TESSELLATION).await? {
            let mut record: TxRecord = record_of(&doc)?;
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
                Ok(()) => finished += 1,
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
    /// Answer a lattice call about a transaction (`path`: `/lattice/tx/prepare`, `/finish`
    /// or `/decision`), already authenticated as coming from a hex of this lattice and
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
                let vote = self.prepare_local(call.tx, call.coordinator, items, &reads).await?;
                Ok(TxAnswer { vote: Some(vote), ..Default::default() })
            }
            "finish" => {
                self.finish_prepared(call.tx, call.commit).await?;
                Ok(TxAnswer::default())
            }
            "decision" => Ok(TxAnswer { decided: self.tx_decision(call.tx).await?, ..Default::default() }),
            other => Err(EngineError::NotFound(format!("No transaction call '{}'.", other)).into()),
        }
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

    async fn call(&self, path: &str, call: &TxCall) -> Result<TxAnswer> {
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
        let timeout = engine.prepared.timeout() + Duration::from_secs(5);
        let bytes = crate::replication::post_to_peer_for(engine, &overseer, path, &serde_json::to_value(call)?, timeout).await?;
        let answer: TxAnswer = serde_json::from_slice(&bytes)?;
        match answer.error {
            Some((kind, message)) => Err(error_from_wire(&kind, message)),
            None => Ok(answer),
        }
    }

    fn base(partition: u32, tx: Ulid) -> TxCall {
        TxCall { partition, tx, coordinator: 0, items: Vec::new(), reads: Vec::new(), commit: false }
    }
}

#[async_trait]
impl Participants for LatticeParticipants<'_> {
    async fn prepare(&self, partition: u32, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: Vec<(DocKey, u64)>) -> Result<bool> {
        if self.is_mine(partition) {
            return self.0.prepare_local(tx, coordinator, items, &reads).await;
        }
        let call = TxCall {
            coordinator,
            items: items.iter().map(PreparedItem::from_batch).collect::<Result<_>>()?,
            reads: reads.into_iter().map(|(k, v)| (k.tessellation, k.id, v)).collect(),
            ..Self::base(partition, tx)
        };
        self.call("/lattice/tx/prepare", &call).await?.vote.ok_or_else(|| anyhow!("partition {} answered a prepare without a vote", partition))
    }

    async fn finish(&self, partition: u32, tx: Ulid, commit: bool) -> Result<()> {
        if self.is_mine(partition) {
            return self.0.finish_prepared(tx, commit).await;
        }
        self.call("/lattice/tx/finish", &TxCall { commit, ..Self::base(partition, tx) }).await.map(|_| ())
    }

    async fn decision(&self, partition: u32, tx: Ulid) -> Result<Option<bool>> {
        if self.is_mine(partition) {
            return self.0.tx_decision(tx).await;
        }
        Ok(self.call("/lattice/tx/decision", &Self::base(partition, tx)).await?.decided)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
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
        async fn prepare(&self, partition: u32, tx: Ulid, coordinator: u32, items: Vec<BatchItem>, reads: Vec<(DocKey, u64)>) -> Result<bool> {
            let fault = self.fault("prepare", partition);
            if fault == Some(false) {
                return Err(anyhow!("unreachable"));
            }
            let vote = self.engines[partition as usize].prepare_local(tx, coordinator, items, &reads).await;
            if fault == Some(true) {
                return Err(anyhow!("reply lost"));
            }
            vote
        }

        async fn finish(&self, partition: u32, tx: Ulid, commit: bool) -> Result<()> {
            let fault = self.fault("finish", partition);
            if fault == Some(false) {
                return Err(anyhow!("unreachable"));
            }
            self.engines[partition as usize].finish_prepared(tx, commit).await?;
            if fault == Some(true) {
                return Err(anyhow!("reply lost"));
            }
            Ok(())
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
            engine.prepared.set_timeout(Duration::from_millis(100));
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
    async fn transfer(net: &Net, a: Ulid, b: Ulid) -> Result<bool> {
        // A vote timeout no slow machine reaches, so the outcome is the injected fault's.
        net.engines[0].prepared.set_timeout(Duration::from_secs(30));
        let (_, va) = balance(&net.engines[0], a).await;
        let (_, vb) = balance(&net.engines[1], b).await;
        let mut parts = BTreeMap::new();
        parts.insert(0, Part { items: vec![set_balance(a, 70, va)], reads: vec![] });
        parts.insert(1, Part { items: vec![set_balance(b, 30, vb)], reads: vec![] });
        net.engines[0].coordinate(0, parts, net).await
    }

    async fn leftovers(net: &Net) -> usize {
        let mut n = 0;
        for engine in &net.engines {
            n += engine.all_documents(TX_TESSELLATION).await.unwrap().len();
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
        assert!(transfer(&net, a, b).await.unwrap());
        assert_eq!((balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0), (json!(70), json!(30)));
        assert_eq!(leftovers(&net).await, 0);

        // A version that changes before partition 1 prepares: it votes no, nothing is written.
        let (_, va) = balance(&net.engines[0], a).await;
        let (_, vb) = balance(&net.engines[1], b).await;
        net.engines[1].patch_documents("accounts", vec![(b.to_string(), json!({ "note": "moved" }))], None, None).await.unwrap();
        let mut parts = BTreeMap::new();
        parts.insert(0, Part { items: vec![set_balance(a, 0, va)], reads: vec![] });
        parts.insert(1, Part { items: vec![set_balance(b, 100, vb)], reads: vec![] });
        assert!(!net.engines[0].coordinate(0, parts, &net).await.unwrap());
        assert_eq!((balance(&net.engines[0], a).await.0, balance(&net.engines[1], b).await.0), (json!(70), json!(30)));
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
