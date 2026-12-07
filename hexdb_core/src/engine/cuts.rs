//! Partitioning stage 5: cuts, consistent points across partitions (design/partitioning-stages-4-5.md).
//!
//! Partition 0's Overseer takes a cut every `partitioning.cut_interval_ms`: it asks every
//! partition's Overseer to hold its commit decisions for transactions across partitions and
//! say how far its history is (`CutCall::Hold`), then releases them all (`CutCall::Release`).
//! Holding everywhere before releasing anywhere is what makes the positions consistent: a
//! decision is either before every partition's position or after all of them, so no
//! partition's position includes a part applied under a decision another position lacks.
//! The cut is recorded in `_cuts` (partition 0's system stream, shipped like the map) only if
//! every partition held until the release; a hold expires by itself after `HOLD_FOR`.

use super::coordinator::LatticeParticipants;
use super::HexDBEngine;
use super::writes::BatchItem;
use crate::engine::DocKey;
use crate::wal::WalOp;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, RwLock};
use ulid::Ulid;

pub const CUTS_TESSELLATION: &str = "_cuts";
/// A hold ends by itself after this long, so a lost release can't stop decisions for long.
const HOLD_FOR: Duration = Duration::from_secs(2);
/// How long a hold waits for decisions already being recorded.
const HOLD_WAIT: Duration = Duration::from_secs(1);
/// Cuts are kept this long (their TTL).
const KEEP_FOR_DAYS: i64 = 30;

/// A step of taking a cut, sent to each partition's Overseer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum CutCall {
    Hold(Ulid),
    Release(Ulid),
}

/// Where a partition's history was at a cut.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CutPosition {
    pub partition: u32,
    pub history: String,
    pub seq: u64,
}

/// This hex's part in cuts: the gate decisions pass through, the hold in place, and when
/// this hex last recorded one.
#[derive(Default)]
pub(crate) struct Cuts {
    gate: Arc<RwLock<()>>,
    held: std::sync::Mutex<Option<(Ulid, oneshot::Sender<()>)>>,
    last_ms: AtomicI64,
}

impl Cuts {
    /// Held while a commit decision is recorded; a cut's hold waits for it, and new
    /// decisions wait for the hold.
    pub(crate) async fn deciding(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.gate.read().await
    }

    /// When this hex last recorded a cut (epoch millis), if it has.
    pub(crate) fn last_ms(&self) -> Option<i64> {
        Some(self.last_ms.load(Ordering::Relaxed)).filter(|ms| *ms > 0)
    }
}

impl HexDBEngine {
    /// Answer a `CutCall` for this partition: hold decisions and say where its history is,
    /// or release the hold and say whether it was still in place.
    pub(crate) async fn answer_cut(&self, call: CutCall) -> Result<Value> {
        match call {
            CutCall::Hold(cut) => {
                let guard = tokio::time::timeout(HOLD_WAIT, self.cuts.gate.clone().write_owned())
                    .await
                    .map_err(|_| anyhow!("decisions in this partition took longer than {} ms to finish", HOLD_WAIT.as_millis()))?;
                let (release, released) = oneshot::channel::<()>();
                // Read under the hold: every decision recorded here is at or before it.
                let position = CutPosition { partition: self.my_partition().unwrap_or(0), history: self.history_id(), seq: self.changes.published_seq() };
                *self.cuts.held.lock().unwrap() = Some((cut, release));
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = tokio::time::timeout(HOLD_FOR, released).await;
                });
                Ok(serde_json::to_value(position)?)
            }
            CutCall::Release(cut) => {
                let held = self.cuts.held.lock().unwrap().take_if(|(id, _)| *id == cut);
                // The send fails if the hold already ended on its own.
                let whole = held.is_some_and(|(_, release)| release.send(()).is_ok());
                Ok(json!({ "whole": whole }))
            }
        }
    }

    /// When this hex last recorded a cut (epoch millis): partition 0's Overseer, which takes them.
    pub fn last_cut_ms(&self) -> Option<i64> {
        self.cuts.last_ms()
    }

    /// On partition 0's Overseer of a split lattice: take a cut and record it. Ok(false) when
    /// it's skipped (a partition didn't answer, or a hold ended before the release).
    pub(crate) async fn take_cut(&self) -> Result<bool> {
        let map = self.partition_map();
        if !self.config.partitioning.enabled || map.is_single() || self.my_partition() != Some(0) || !self.is_writable() {
            return Ok(false);
        }
        let cut = Ulid::generate();
        let net = LatticeParticipants(self);
        let holds = futures::future::join_all(map.partitions.iter().map(|p| net.cut(p.id, CutCall::Hold(cut)))).await;
        let releases = futures::future::join_all(map.partitions.iter().map(|p| net.cut(p.id, CutCall::Release(cut)))).await;
        let mut positions = Vec::with_capacity(holds.len());
        for hold in holds {
            match hold.and_then(|v| Ok(serde_json::from_value::<CutPosition>(v)?)) {
                Ok(position) => positions.push(position),
                Err(e) => {
                    tracing::debug!("âœ‚ï¸ Cut skipped: {:#}", e);
                    return Ok(false);
                }
            }
        }
        if !releases.iter().all(|r| r.as_ref().is_ok_and(|v| v["whole"] == true)) {
            tracing::debug!("âœ‚ï¸ Cut skipped: a partition's hold ended before the release.");
            return Ok(false);
        }
        let now = jiff::Timestamp::now().as_millisecond();
        let data = json!({ "time": now, "epoch": map.epoch, "positions": positions });
        let doc = crate::document::Document {
            id: cut,
            tessellation: CUTS_TESSELLATION.into(),
            data: crate::document::infer_fields_from_json(&data),
            ttl: Some(now + KEEP_FOR_DAYS * 86_400_000),
        };
        self.ensure_system_tessellation(CUTS_TESSELLATION)?;
        self.commit(vec![BatchItem { key: DocKey::new(CUTS_TESSELLATION, cut), op: WalOp::Put(doc), expected_seq: None }]).await?;
        self.cuts.last_ms.store(now, Ordering::Relaxed);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_hold_stops_decisions_until_released_or_expired() {
        let (engine, dir) = crate::engine::test_engine().await;
        let cut = Ulid::generate();
        let position: CutPosition = serde_json::from_value(engine.answer_cut(CutCall::Hold(cut)).await.unwrap()).unwrap();
        assert_eq!(position.seq, engine.changes.published_seq());
        assert!(tokio::time::timeout(Duration::from_millis(200), engine.cuts.deciding()).await.is_err(), "a decision waits for the hold");
        assert_eq!(engine.answer_cut(CutCall::Release(Ulid::generate())).await.unwrap()["whole"], false, "another cut's release");
        assert_eq!(engine.answer_cut(CutCall::Release(cut)).await.unwrap()["whole"], true);
        assert!(tokio::time::timeout(Duration::from_secs(1), engine.cuts.deciding()).await.is_ok(), "released");

        // A hold whose release never comes ends by itself, and the late release says so.
        let late = Ulid::generate();
        engine.answer_cut(CutCall::Hold(late)).await.unwrap();
        assert!(tokio::time::timeout(HOLD_FOR + Duration::from_secs(1), engine.cuts.deciding()).await.is_ok(), "expired");
        assert_eq!(engine.answer_cut(CutCall::Release(late)).await.unwrap()["whole"], false);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
