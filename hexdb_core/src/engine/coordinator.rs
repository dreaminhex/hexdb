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
// Participants are reached through `Participants`, so the protocol is tested in-process;
// the network calls between partitions implement it.
#![cfg_attr(not(test), allow(dead_code))] // The network calls (stage 3, step 3c) use it.

use super::{
    prepared::{record_document, record_of, TX_PREPARED_TESSELLATION, TX_TESSELLATION},
    writes::BatchItem,
    EngineError, HexDBEngine,
};
use crate::{hex::DocKey, wal::WalOp};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
