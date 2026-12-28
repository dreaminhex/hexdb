//! Partitioning stage 5: cuts, consistent points across partitions (design/partitioning-stages-4-5.md).
//!
//! Partition 0's Overseer takes a cut every `partitioning.cut_interval_ms`: it asks every
//! partition's Overseer to hold its crossing steps and say how far its history is
//! (`CutCall::Hold`), then releases them all (`CutCall::Release`).
//!
//! A crossing step is one that depends on another partition's state, on either side:
//! preparing a part of a transaction, deciding it, applying or discarding a prepared part,
//! closing a transaction,
//! and in a slice move the copy's writes and deletions, the fence, the flip and the move's
//! record. Each passes through the gate ([`Cuts::crossing`]). Holding everywhere before
//! releasing anywhere makes the positions consistent: if a step at one partition depends on
//! a step at another, either that step was before the other partition's hold (so its
//! position has it), or it waited until every partition was released (so the dependent step
//! did too, and no position has it). Positions are taken at different moments, but no
//! crossing step happens between them.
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
/// Cuts are kept this long (their TTL) when shipping for point-in-time restore is off.
const KEEP_FOR_DAYS: i64 = 30;

/// A step of taking a cut, sent to each partition's Overseer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum CutCall {
    Hold(Ulid),
    Release(Ulid),
    /// Take this partition's part of backup `name` while the cut's hold is in place: answers
    /// once the part's position is fixed, and the copy goes on (`backup_at_cut`).
    Backup(Ulid, String),
    /// How this partition's part of backup `name` is going.
    BackupState(String),
    /// Remove this partition's part of backup `name` taken at the cut (now, or when it finishes).
    Discard(Ulid, String),
}

/// A part of a backup at a cut still copying, or failed (a finished part is its folder).
enum PartState {
    Running { discard: bool },
    Failed(String),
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
    /// This engine, for the backup parts that copy after their call is answered.
    me: std::sync::OnceLock<std::sync::Weak<HexDBEngine>>,
    parts: std::sync::Mutex<std::collections::HashMap<String, PartState>>,
}

impl Cuts {
    /// Held while a crossing step (see the module) is committed; a cut's hold waits for it,
    /// and new ones wait for the hold. Never held across a call to another partition, nor
    /// taken twice by one task (a waiting hold would make the second wait forever).
    pub(crate) async fn crossing(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.gate.read().await
    }

    /// When this hex last recorded a cut (epoch millis), if it has.
    pub(crate) fn last_ms(&self) -> Option<i64> {
        Some(self.last_ms.load(Ordering::Relaxed)).filter(|ms| *ms > 0)
    }

    fn holds(&self, cut: Ulid) -> bool {
        self.held.lock().unwrap().as_ref().is_some_and(|(id, _)| *id == cut)
    }
}

/// How many times a backup at a cut is tried when a hold ended before the parts were pinned.
const BACKUP_TRIES: usize = 3;
/// How long a part's state may go unanswered before the backup gives up on it.
const PART_SILENCE: Duration = Duration::from_secs(30);

/// Remove the backup folder `name` if its manifest names `cut`.
fn remove_part(root: &std::path::Path, name: &str, cut: Ulid) -> Result<()> {
    let folder = root.join(name);
    let manifest: Value = match std::fs::read(folder.join(super::backup::BACKUP_MANIFEST)) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(_) => return Ok(()),
    };
    if manifest["cut"]["id"] == cut.to_string() {
        std::fs::remove_dir_all(&folder)?;
    }
    Ok(())
}

impl HexDBEngine {
    /// Answer a `CutCall` for this partition: hold decisions and say where its history is,
    /// or release the hold and say whether it was still in place.
    pub(crate) async fn answer_cut(&self, call: CutCall) -> Result<Value> {
        match call {
            CutCall::Hold(cut) => {
                // Only the hex taking its partition's writes can hold them: a replica (say, an
                // Overseer that just stepped down) would answer a position the real one passes.
                if !self.is_writable() || crate::updates::stepping_down() {
                    return Err(anyhow!("this hex isn't its partition's Overseer"));
                }
                let guard = tokio::time::timeout(HOLD_WAIT, self.cuts.gate.clone().write_owned())
                    .await
                    .map_err(|_| anyhow!("decisions in this partition took longer than {} ms to finish", HOLD_WAIT.as_millis()))?;
                // An Overseer still collecting slices after a failover doesn't have its partition's
                // data yet: restored to that position, it would wait for them forever. The role
                // is read on both sides, as it may change while this looks: a hex marks itself as
                // collecting before it becomes the Overseer, and forgets it as it stops being one.
                let collecting = if self.is_writable() { self.rebuilding() } else { None };
                if let Some(note) = collecting {
                    return Err(anyhow!("{}", note));
                }
                if !self.is_writable() {
                    return Err(anyhow!("this hex isn't its partition's Overseer"));
                }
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
            CutCall::Backup(cut, name) => {
                if !super::backup::valid_name(&name) {
                    return Err(anyhow!("'{}' isn't a backup name", name));
                }
                if !self.cuts.holds(cut) {
                    return Err(anyhow!("this partition isn't holding cut {}", cut));
                }
                let me = self.cuts.me.get().and_then(std::sync::Weak::upgrade).ok_or_else(|| anyhow!("this hex can't take backups at a cut yet"))?;
                let (pinned, sequence) = oneshot::channel();
                self.cuts.parts.lock().unwrap().insert(name.clone(), PartState::Running { discard: false });
                tokio::spawn(async move {
                    let mut slot = Some(pinned);
                    let part = super::backup::PartOfCut { cut, pinned: &mut slot };
                    let result = me.backup_with(Some(&name), super::BackupScope::Partition, Some(part)).await;
                    if let (Some(pinned), Err(e)) = (slot.take(), &result) {
                        let _ = pinned.send(Err(format!("{:#}", e)));
                    }
                    let discard = matches!(me.cuts.parts.lock().unwrap().get(&name), Some(PartState::Running { discard: true }));
                    let event = crate::audit::AuditEvent::new("system", "maintenance.backup", &me.name);
                    let event = match &result {
                        Ok(info) => event.details(json!({ "name": info.name, "scope": info.scope, "sequence": info.sequence, "cut": cut.to_string(), "discarded": discard })),
                        Err(e) => event.outcome("failed").details(json!({ "name": name, "scope": "partition", "cut": cut.to_string(), "error": format!("{:#}", e) })),
                    };
                    me.record_audit(event).await;
                    if discard && result.is_ok() {
                        if let Err(e) = remove_part(&me.backup_dir(), &name, cut) {
                            tracing::warn!("⚠️ Couldn't remove backup {}, taken at a cut that didn't hold: {:#}", name, e);
                        }
                    }
                    let mut parts = me.cuts.parts.lock().unwrap();
                    match result {
                        Ok(_) => parts.remove(&name),
                        Err(e) => parts.insert(name, PartState::Failed(format!("{:#}", e))),
                    };
                });
                match tokio::time::timeout(HOLD_FOR, sequence).await {
                    Ok(Ok(Ok(seq))) => Ok(json!({ "seq": seq, "hex": self.id.to_string() })),
                    Ok(Ok(Err(e))) => Err(anyhow!("{}", e)),
                    Ok(Err(_)) => Err(anyhow!("the part stopped before fixing its position")),
                    Err(_) => Err(anyhow!("the part took longer than the hold to fix its position")),
                }
            }
            CutCall::BackupState(name) => {
                if !super::backup::valid_name(&name) {
                    return Err(anyhow!("'{}' isn't a backup name", name));
                }
                match self.cuts.parts.lock().unwrap().get(&name) {
                    Some(PartState::Running { .. }) => return Ok(json!({ "state": "running" })),
                    Some(PartState::Failed(e)) => return Ok(json!({ "state": "failed", "error": e })),
                    None => {}
                }
                match std::fs::read(self.backup_dir().join(&name).join(super::backup::BACKUP_MANIFEST)) {
                    Ok(bytes) => Ok(json!({ "state": "done", "manifest": serde_json::from_slice::<Value>(&bytes)? })),
                    Err(_) => Ok(json!({ "state": "missing" })),
                }
            }
            CutCall::Discard(cut, name) => {
                if !super::backup::valid_name(&name) {
                    return Err(anyhow!("'{}' isn't a backup name", name));
                }
                if let Some(PartState::Running { discard }) = self.cuts.parts.lock().unwrap().get_mut(&name) {
                    *discard = true;
                    return Ok(json!({ "discarded": "when_done" }));
                }
                remove_part(&self.backup_dir(), &name, cut)?;
                Ok(json!({ "discarded": "now" }))
            }
        }
    }

    /// For partition 0's part of a backup at a cut (its manifest): what's wrong with the other
    /// partitions' parts, asked of each partition's Overseer. Empty for any other backup.
    pub(crate) async fn missing_cut_parts(&self, manifest: &Value) -> Vec<String> {
        let cut = &manifest["cut"];
        let (Some(id), Some(0), Some(partitions), Some(name)) = (cut["id"].as_str(), cut["partition"].as_u64(), cut["partitions"].as_u64(), manifest["name"].as_str()) else {
            return Vec::new();
        };
        let net = LatticeParticipants(self);
        let mut missing = Vec::new();
        for p in 1..partitions as u32 {
            match net.cut(p, CutCall::BackupState(name.to_string())).await {
                Ok(v) if v["state"] == "done" && v["manifest"]["cut"]["id"] == id && v["manifest"]["complete"] == true => {}
                Ok(v) if v["state"] == "done" => missing.push(format!("partition {}: its backup {} isn't the part taken at cut {}", p, name, id)),
                Ok(v) => missing.push(format!("partition {}: no part named {} on its Overseer ({})", p, name, v["state"].as_str().unwrap_or_default())),
                Err(e) => missing.push(format!("partition {}: couldn't ask its Overseer: {:#}", p, e)),
            }
        }
        missing
    }

    /// Remember this engine, for the parts of backups at a cut that copy after their call
    /// is answered (set once the engine is shared).
    pub fn set_shared(self: &Arc<Self>) {
        let _ = self.cuts.me.set(Arc::downgrade(self));
    }

    /// On partition 0's Overseer of a split lattice: a lattice backup at a cut. Every
    /// partition holds its decisions (as for a cut), then each partition's Overseer fixes its
    /// part's position while every hold is in place, so the parts' positions are a cut too:
    /// a decision is before all of them or after all of them. Each part is a backup folder
    /// named `name` on its partition's Overseer, its `backup.json` naming the cut. If a hold
    /// ended before the release, or a part failed, every part is removed (and a lost hold is
    /// tried again).
    pub(crate) async fn backup_at_cut(&self, name: Option<&str>) -> Result<super::backup::BackupInfo> {
        if self.my_partition() != Some(0) || !self.is_writable() {
            return Err(super::EngineError::Unavailable("A split lattice's backup is taken by partition 0's Overseer: send it there.".into()).into());
        }
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) if super::backup::valid_name(n) => n.to_string(),
            Some(_) => return Err(super::backup::invalid("A backup name may only contain letters, digits, '-' and '_' (up to 100).".into())),
            None => format!("hexdb-{}-cut", crate::clock::format(jiff::Timestamp::now(), "%Y%m%d-%H%M%S")),
        };
        for attempt in 1..=BACKUP_TRIES {
            match self.try_backup_at_cut(&name).await? {
                Some(info) => return Ok(info),
                None => tracing::info!("📦 Backup {} at a cut: a partition's hold ended before every part was fixed (try {} of {}).", name, attempt, BACKUP_TRIES),
            }
        }
        Err(super::EngineError::Unavailable(format!("Backup {}: the partitions couldn't all fix their parts within one hold in {} tries. Try again shortly.", name, BACKUP_TRIES)).into())
    }

    /// One try of `backup_at_cut`: Ok(None) when a hold ended before every part was fixed.
    async fn try_backup_at_cut(&self, name: &str) -> Result<Option<super::backup::BackupInfo>> {
        let map = self.partition_map();
        let others: Vec<u32> = map.partitions.iter().map(|p| p.id).filter(|p| *p != 0).collect();
        let cut = Ulid::generate();
        let net = &LatticeParticipants(self);
        let release_all = || futures::future::join_all(map.partitions.iter().map(|p| net.cut(p.id, CutCall::Release(cut))));
        let holds = futures::future::join_all(map.partitions.iter().map(|p| net.cut(p.id, CutCall::Hold(cut)))).await;
        let mut positions = Vec::with_capacity(holds.len());
        for hold in holds {
            match hold.and_then(|v| Ok(serde_json::from_value::<CutPosition>(v)?)) {
                Ok(position) => positions.push(position),
                Err(e) => {
                    release_all().await;
                    return Err(e.context("a partition couldn't hold its decisions for the backup"));
                }
            }
        }

        // Partition 0's part copies here, beside the coordination of the others.
        let (pinned, local_sequence) = oneshot::channel();
        let local = async move {
            let mut slot = Some(pinned);
            let result = self.backup_with(Some(name), super::BackupScope::Partition, Some(super::backup::PartOfCut { cut, pinned: &mut slot })).await;
            drop(slot);
            result
        };
        let others_ref = &others;
        let coordinate = async move {
            let (local_pin, remote_pins) = tokio::join!(local_sequence, futures::future::join_all(others_ref.iter().map(|p| net.cut(*p, CutCall::Backup(cut, name.to_string())))));
            let whole = release_all().await.iter().all(|r| r.as_ref().is_ok_and(|v| v["whole"] == true));
            let mut failures = Vec::new();
            let mut sequences: Vec<(u32, Option<(u64, String)>)> = vec![(0, None)];
            match local_pin {
                Ok(Ok(seq)) => sequences[0].1 = Some((seq, self.id.to_string())),
                Ok(Err(e)) => failures.push(format!("partition 0: {}", e)),
                Err(_) => failures.push("partition 0: the part stopped before fixing its position".into()),
            }
            for (p, pin) in others_ref.iter().zip(remote_pins) {
                match pin.and_then(|v| Ok((v["seq"].as_u64().ok_or_else(|| anyhow!("no position in the answer"))?, v["hex"].as_str().unwrap_or_default().to_string()))) {
                    Ok(part) => sequences.push((*p, Some(part))),
                    Err(e) => failures.push(format!("partition {}: {:#}", p, e)),
                }
            }
            // Wait for the others' copies (partition 0's is the `local` future).
            for (p, _) in sequences.iter().filter(|(p, s)| *p != 0 && s.is_some()) {
                let mut silent_since = std::time::Instant::now();
                loop {
                    match net.cut(*p, CutCall::BackupState(name.to_string())).await {
                        Ok(v) if v["state"] == "running" => silent_since = std::time::Instant::now(),
                        Ok(v) if v["state"] == "done" && v["manifest"]["cut"]["id"] == cut.to_string() => break,
                        Ok(v) if v["state"] == "failed" => {
                            failures.push(format!("partition {}: {}", p, v["error"].as_str().unwrap_or_default()));
                            break;
                        }
                        Ok(v) => {
                            failures.push(format!("partition {}: its part isn't there ({})", p, v["state"]));
                            break;
                        }
                        Err(e) if silent_since.elapsed() > PART_SILENCE => {
                            failures.push(format!("partition {}: no answer about its part: {:#}", p, e));
                            break;
                        }
                        Err(_) => {}
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            (whole, sequences, failures)
        };
        let (local_result, (whole, sequences, mut failures)) = tokio::join!(local, coordinate);
        if let Err(e) = &local_result {
            if !failures.iter().any(|f| f.starts_with("partition 0:")) {
                failures.push(format!("partition 0: {:#}", e));
            }
        }
        if whole && failures.is_empty() {
            let mut info = local_result?;
            if let Some(c) = info.cut.as_mut() {
                c.parts = sequences
                    .iter()
                    .filter_map(|(p, s)| s.as_ref().map(|(sequence, hex)| super::backup::BackupPart { partition: *p, hex: hex.clone(), sequence: *sequence }))
                    .collect();
                // Partition 0's part names every part, for `hexdb restore-map`.
                let path = std::path::Path::new(&info.path).join(super::backup::BACKUP_MANIFEST);
                let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                manifest["cut"]["parts"] = serde_json::to_value(&c.parts)?;
                let tmp = path.with_extension("json.tmp");
                std::fs::write(&tmp, serde_json::to_vec_pretty(&manifest)?)?;
                std::fs::rename(&tmp, &path)?;
            }
            tracing::info!("📦 Backup {} taken at cut {} across {} partitions.", name, cut, map.partitions.len());
            return Ok(Some(info));
        }
        // Not one consistent point: remove every part.
        if local_result.is_ok() {
            remove_part(&self.backup_dir(), name, cut)?;
        }
        for (p, _) in sequences.iter().filter(|(p, s)| *p != 0 && s.is_some()) {
            if let Err(e) = net.cut(*p, CutCall::Discard(cut, name.to_string())).await {
                tracing::warn!("⚠️ Couldn't remove partition {}'s part of backup {}: {:#}. Remove it from that partition's Overseer by hand.", p, name, e);
            }
        }
        if failures.is_empty() {
            return Ok(None);
        }
        Err(anyhow!("Backup {} at a cut failed, and its parts were removed: {}", name, failures.join("; ")))
    }

    /// How long a cut is kept: as long as a point-in-time restore can reach back (the retention
    /// window, plus the base before it that retention keeps), and a day to spare.
    fn keep_cuts_ms(&self) -> i64 {
        match self.continuous_config() {
            Some(c) => (c.retention_days as i64 + 1) * 86_400_000 + c.base_hours as i64 * 3_600_000,
            None => KEEP_FOR_DAYS * 86_400_000,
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
                    tracing::debug!("✂️ Cut skipped: {:#}", e);
                    return Ok(false);
                }
            }
        }
        if !releases.iter().all(|r| r.as_ref().is_ok_and(|v| v["whole"] == true)) {
            tracing::debug!("✂️ Cut skipped: a partition's hold ended before the release.");
            return Ok(false);
        }
        let now = jiff::Timestamp::now().as_millisecond();
        let data = json!({ "time": now, "epoch": map.epoch, "positions": positions });
        let doc = crate::document::Document {
            id: cut,
            tessellation: CUTS_TESSELLATION.into(),
            data: crate::document::infer_fields_from_json(&data),
            ttl: Some(now + self.keep_cuts_ms()),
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

    /// A cut at an Overseer that doesn't have all its slices yet would restore a partition
    /// that never answers.
    #[tokio::test]
    async fn no_cut_while_the_overseer_is_collecting_slices() {
        let (engine, dir) = crate::engine::test_engine().await;
        engine.replication.lock().unwrap().rebuilding = Some("collecting slices".into());
        let refused = engine.answer_cut(CutCall::Hold(Ulid::generate())).await.unwrap_err();
        assert!(refused.to_string().contains("collecting slices"), "{:#}", refused);
        assert!(tokio::time::timeout(Duration::from_secs(1), engine.cuts.crossing()).await.is_ok(), "a refused hold holds nothing");

        engine.replication.lock().unwrap().rebuilding = None;
        let cut = Ulid::generate();
        engine.answer_cut(CutCall::Hold(cut)).await.unwrap();
        assert_eq!(engine.answer_cut(CutCall::Release(cut)).await.unwrap()["whole"], true);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_hold_stops_decisions_until_released_or_expired() {
        let (engine, dir) = crate::engine::test_engine().await;
        let cut = Ulid::generate();
        let position: CutPosition = serde_json::from_value(engine.answer_cut(CutCall::Hold(cut)).await.unwrap()).unwrap();
        assert_eq!(position.seq, engine.changes.published_seq());
        assert!(tokio::time::timeout(Duration::from_millis(200), engine.cuts.crossing()).await.is_err(), "a decision waits for the hold");
        assert_eq!(engine.answer_cut(CutCall::Release(Ulid::generate())).await.unwrap()["whole"], false, "another cut's release");
        assert_eq!(engine.answer_cut(CutCall::Release(cut)).await.unwrap()["whole"], true);
        assert!(tokio::time::timeout(Duration::from_secs(1), engine.cuts.crossing()).await.is_ok(), "released");

        // A hold whose release never comes ends by itself, and the late release says so.
        let late = Ulid::generate();
        engine.answer_cut(CutCall::Hold(late)).await.unwrap();
        assert!(tokio::time::timeout(HOLD_FOR + Duration::from_secs(1), engine.cuts.crossing()).await.is_ok(), "expired");
        assert_eq!(engine.answer_cut(CutCall::Release(late)).await.unwrap()["whole"], false);
        engine.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
