//! Moving one slice from partition A to partition B on a live lattice (partitioning stage 4;
//! design/partitioning-stages-4-5.md, "Moving slices").
//!
//! Partition 0's Overseer drives each move through the states stored in `_moves`:
//!
//! 1. **Copying:** B's Overseer copies the slice from A's Overseer: A's position, then a
//!    snapshot of the slice's documents (and unique reservations), then A's changes to the
//!    slice from that position. B writes them into its own history (so its replicas, its
//!    backups and point-in-time restore have them), as changes of origin [`MOVE_ORIGIN`].
//!    Until B owns the slice, reads on B leave those documents out (`readable_slices`).
//! 2. **Fenced:** once B is close behind, A records a fence in `_fences` (replicated to its
//!    replicas before it answers): writes to the slice are refused there from then on.
//!    A waits for transactions holding documents of the slice to finish and answers its
//!    last position. B applies up to it.
//! 3. **Flipped:** partition 0 commits the map with the slice on B (epoch + 1). Reads and
//!    writes of the slice go to B; A leaves its copy out of reads.
//! 4. **Done:** after a grace period A deletes its copy and the fence.
//!
//! Before the flip the slice is A's: a failure aborts the move (A drops the fence, B its
//! copy). After the flip it's B's, which has everything up to the fence. A copy that fails
//! on B (B's or A's Overseer changed) starts again from the beginning.

use super::coordinator::LatticeParticipants;
use super::writes::{BatchItem, CommitMode, IdempotencyKey, IDEMPOTENCY_TESSELLATION};
use crate::changes::ChangeKind;
use crate::document::Document;
use crate::engine::{EngineError, HexDBEngine};
use crate::hex::DocKey;
use crate::slicing::{self, SliceMask};
use crate::wal::WalOp;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ulid::Ulid;

/// The moves, on partition 0 (lattice-wide, like the partition map).
pub const MOVES_TESSELLATION: &str = "_moves";
/// Slices a partition has fenced for a move (kept per partition): writes to them are refused.
pub const FENCES_TESSELLATION: &str = "_fences";
/// The origin of the changes a move writes (copies on B, the release on A): triggers skip
/// them and client change feeds leave them out; they aren't new data.
pub const MOVE_ORIGIN: &str = "slice-move";
/// Documents per page of the copy, and per commit of the release.
const PAGE: usize = 500;
/// How long one release or discard call deletes before answering (the rest on the next call).
const RELEASE_BUDGET: Duration = Duration::from_secs(3);
/// Changes a copy may be behind A for the move to fence the slice.
const CLOSE_BEHIND: u64 = 200;
/// The longest a slice stays fenced: a move not ready to flip by then is aborted.
const FENCE_LIMIT_MS: i64 = 60_000;
/// How long A keeps its copy, unread, after the flip (requests already under way finish).
const RELEASE_GRACE_MS: i64 = 10_000;
/// How long a fence waits for transactions holding documents of the slice, and for A's
/// replicas to have the fence.
const FENCE_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MoveState {
    Copying,
    Fenced,
    Flipped,
    Done,
    /// Undoing a move that didn't flip: A drops the fence, B its copy.
    Aborting,
    Aborted,
}

impl MoveState {
    pub fn active(self) -> bool {
        !matches!(self, MoveState::Done | MoveState::Aborted)
    }

    /// Before the flip (or undoing): one move at a time is here. Flipped moves releasing
    /// their old copy don't hold up the next.
    pub fn in_progress(self) -> bool {
        matches!(self, MoveState::Copying | MoveState::Fenced | MoveState::Aborting)
    }
}

/// Rebalancing settings, in `_moves` (lattice-wide).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rebalancing {
    /// No new moves start (the one under way finishes).
    #[serde(default)]
    pub paused: bool,
    /// Partitions being removed: their slices move out, then they leave the map.
    #[serde(default)]
    pub draining: Vec<u32>,
    /// Set on a lattice restored to a cut: no move goes on at all (not even one under way)
    /// until an administrator resumes rebalancing, which clears it.
    #[serde(default)]
    pub halted: bool,
    /// A layout an administrator set (`PUT /status/partitions`): slice -> partition. While
    /// it's set, moves go toward it instead of an even spread; once reached it's cleared and
    /// rebalancing stays paused, so the layout holds.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub target: std::collections::BTreeMap<u32, u32>,
}

/// The ID of the rebalancing settings in `_moves` (moves have time-based IDs).
fn rebalancing_id() -> Ulid {
    Ulid::nil()
}

/// The next move: (slice, from, to). Toward `target` when one is set (the lowest slice not
/// where it should be); otherwise toward an even spread, draining partitions emptying first.
/// Only partitions with hexes take part; partition 0 is never drained.
pub fn plan_next(map: &crate::partitioning::PartitionMap, draining: &[u32], target: &std::collections::BTreeMap<u32, u32>, busy: SliceMask) -> Option<(u32, u32, u32)> {
    if !target.is_empty() {
        return target
            .iter()
            .filter(|(slice, _)| busy & (1u64 << **slice) == 0)
            .find(|(slice, to)| map.partition_of_slice(**slice) != **to)
            .map(|(slice, to)| (*slice, map.partition_of_slice(*slice), *to));
    }
    let staffed: Vec<&crate::partitioning::Partition> = map.partitions.iter().filter(|p| !p.hexes.is_empty() || map.is_single()).collect();
    let takers: Vec<&&crate::partitioning::Partition> = staffed.iter().filter(|p| !draining.contains(&p.id)).collect();
    let fewest = takers.iter().min_by_key(|p| (slicing::count(p.slices), p.id))?;
    let pick = |p: &crate::partitioning::Partition| slicing::list(p.slices & !busy).into_iter().max();
    for p in staffed.iter().filter(|p| draining.contains(&p.id) && p.id != 0) {
        if let Some(slice) = pick(p) {
            return Some((slice, p.id, fewest.id));
        }
    }
    let most = takers.iter().max_by_key(|p| (slicing::count(p.slices), p.id))?;
    if slicing::count(most.slices) > slicing::count(fewest.slices) + 1 {
        return pick(most).map(|slice| (slice, most.id, fewest.id));
    }
    None
}

/// One slice move, as stored in `_moves`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SliceMove {
    pub id: Ulid,
    pub slice: u32,
    pub from: u32,
    pub to: u32,
    pub state: MoveState,
    /// A's history and the hex that fenced, and A's position at the fence.
    #[serde(default)]
    pub source_history: String,
    #[serde(default)]
    pub fence_hex: String,
    #[serde(default)]
    pub fence_seq: u64,
    pub started_ms: i64,
    #[serde(default)]
    pub updated_ms: i64,
    #[serde(default)]
    pub fenced_ms: i64,
    #[serde(default)]
    pub flipped_ms: i64,
    /// Why the move was aborted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// An administrator asked to stop it (honoured before the flip).
    #[serde(default)]
    pub abort_requested: bool,
}

/// A step of a move, sent to A's or B's Overseer (`/lattice/tx/move`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MoveCall {
    /// A: its history and position, and the tessellations whose documents move.
    Position,
    /// A: a page of the slice's documents of a tessellation, with their versions.
    Page { tessellation: String, slice: u32, after: Option<Ulid> },
    /// A: its changes to the slice after a position.
    Changes { slice: u32, after: u64 },
    /// A: stop taking writes to the slice; answers the position B must reach.
    Fence { slice: u32, id: Ulid },
    /// A: take writes to the slice again (the move was aborted).
    Unfence { slice: u32 },
    /// A: whether the slice is fenced, and by which Overseer.
    FenceState { slice: u32 },
    /// A, after the flip: delete its copy (a page at a time; answers whether it's done).
    Release { slice: u32 },
    /// B: copy the slice (starts the copy, or answers that it's under way).
    Copy { mv: SliceMove },
    /// B: how the copy is going.
    Progress { id: Ulid },
    /// B: stop copying and delete the copy (a page at a time; answers whether it's done).
    Discard { slice: u32 },
    /// A partition being removed: how much integration delivery work it has left (captured
    /// events and unfinished deliveries stay in the partition that captured them).
    DeliveryWork,
}

/// How B's copy is going (`MoveCall::Progress`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CopyStatus {
    pub running: bool,
    /// A's history the copy follows, and A's position it has applied.
    pub history: String,
    pub applied: u64,
    /// A's newest position when last asked.
    pub published: u64,
    /// The snapshot is in; from here on the copy follows A's changes.
    pub snapshot_done: bool,
    /// Documents and changes written.
    pub copied: u64,
    /// B's replicas have everything the copy wrote.
    pub replicated: bool,
    pub error: Option<String>,
}

/// A copy B's Overseer runs (one at a time).
struct CopyTask {
    mv: SliceMove,
    status: Arc<Mutex<CopyStatus>>,
    cancel: Arc<AtomicBool>,
}

/// What a hex keeps about moves in memory.
#[derive(Default)]
pub(crate) struct MoveRuntime {
    /// Slices this partition has fenced (from `_fences`; kept by commits, under the commit lock).
    fenced: AtomicU64,
    /// The copy this hex runs or was asked to run (B's Overseer).
    copy: Mutex<Option<CopyTask>>,
    /// Wakes the move task (a copy was asked for).
    pub(crate) wake: tokio::sync::Notify,
    /// Held while a move record is read, changed and saved where an administrator's abort
    /// can race the move task (partition 0's Overseer), so neither save loses the other's.
    record: tokio::sync::Mutex<()>,
}

/// The fence record of a slice: one per slice, so its ID tells the slice.
fn fence_id(slice: u32) -> Ulid {
    Ulid::from(slice as u128)
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

impl HexDBEngine {
    /// Tessellations whose documents a move carries: user ones, unique reservations and
    /// idempotency records (by the slice each record names, see [`Self::doc_in_slice`]).
    fn moves_with_slice(&self, tessellation: &str) -> bool {
        self.is_sliced_tessellation(tessellation) || crate::partitioning::KEY_PLACED_TESSELLATIONS.contains(&tessellation) || tessellation == IDEMPOTENCY_TESSELLATION
    }

    /// The slice a written document moves with, if any: an idempotency record's is the one
    /// it names (the document's, for a write to one document), so a retry finds it where
    /// it's sent.
    fn moving_slice(&self, tessellation: &str, id: Ulid, doc: Option<&Document>) -> Option<u32> {
        if tessellation == IDEMPOTENCY_TESSELLATION {
            return doc.map(IdempotencyKey::record_slice);
        }
        self.moves_with_slice(tessellation).then(|| slicing::slice_of(tessellation, id))
    }

    /// A document of `slice` by its ID (idempotency records aren't placed by ID: they stay
    /// behind when a slice is released or discarded, until their TTL).
    fn in_slice(&self, tessellation: &str, id: Ulid, slice: u32) -> bool {
        tessellation != IDEMPOTENCY_TESSELLATION && self.moves_with_slice(tessellation) && slicing::slice_of(tessellation, id) == slice
    }

    /// Slices this partition has fenced.
    pub(crate) fn fenced_slices(&self) -> SliceMask {
        self.partitions.moves.fenced.load(Ordering::Acquire)
    }

    /// Under the commit lock: why a local write can't be committed, if it writes a document
    /// of a fenced slice (or prepares a transaction that does).
    pub(crate) fn fenced_write(&self, items: &[BatchItem]) -> Option<String> {
        let fenced = self.fenced_slices();
        if fenced == 0 {
            return None;
        }
        let hit = |tess: &str, id: Ulid| self.moving_slice(tess, id, None).is_some_and(|s| slicing::holds(fenced, s));
        let refused = |slice: u32| Some(format!("Slice {} is moving to another partition; nothing was written. Try again in a few seconds.", slice));
        for item in items {
            if item.key.tessellation == super::prepared::TX_PREPARED_TESSELLATION {
                if let WalOp::Put(doc) = &item.op {
                    if let Ok(record) = super::prepared::PreparedRecord::from_document(doc) {
                        if let Some(k) = record.keys().find(|k| hit(&k.tessellation, k.id)) {
                            return refused(slicing::slice_of(&k.tessellation, k.id));
                        }
                    }
                }
                continue;
            }
            let doc = match &item.op {
                WalOp::Put(doc) => Some(doc),
                _ => None,
            };
            if let Some(slice) = self.moving_slice(&item.key.tessellation, item.key.id, doc).filter(|s| slicing::holds(fenced, *s)) {
                return refused(slice);
            }
        }
        None
    }

    /// Under the commit lock, once a batch is applied: its `_fences` writes update the mask.
    /// Runs for replicated batches too, so a replica that becomes the Overseer has it.
    pub(crate) fn note_fences(&self, changes: &[crate::changes::Change]) {
        for change in changes.iter().filter(|c| c.tessellation == FENCES_TESSELLATION) {
            let Some(slice) = change.id.map(|id| u128::from(id) as u32).filter(|s| *s < slicing::SLICES) else { continue };
            match change.kind {
                ChangeKind::Put => self.partitions.moves.fenced.fetch_or(1u64 << slice, Ordering::AcqRel),
                ChangeKind::Delete => self.partitions.moves.fenced.fetch_and(!(1u64 << slice), Ordering::AcqRel),
                _ => 0,
            };
        }
    }

    /// The fences from storage (at startup, and when this hex becomes the Overseer).
    pub(crate) async fn load_fences(&self) -> Result<SliceMask> {
        let mut mask = 0;
        if self.tessellation_exists(FENCES_TESSELLATION) {
            for id in self.visible_ids(FENCES_TESSELLATION).await {
                let slice = u128::from(id) as u32;
                if slice < slicing::SLICES {
                    mask |= 1u64 << slice;
                }
            }
        }
        Ok(mask)
    }

    pub(crate) fn set_fences(&self, mask: SliceMask) {
        self.partitions.moves.fenced.store(mask, Ordering::Release);
    }

    /// Commit documents a move writes (copies on B, deletions on A) as they are: no
    /// pipeline, placement or fence checks; replicated and acknowledged like any write.
    async fn commit_moved(&self, items: Vec<BatchItem>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        for item in &items {
            let tess = &item.key.tessellation;
            if !self.tessellation_exists(tess) {
                if tess.starts_with('_') {
                    self.ensure_system_tessellation(tess)?;
                } else {
                    bail!("Tessellation '{}' isn't known on this hex yet.", tess);
                }
            }
        }
        // A crossing step: copies follow the source, deletions follow the map (see `engine::cuts`).
        let _crossing = self.cuts.crossing().await;
        crate::access::as_trigger(MOVE_ORIGIN.to_string(), self.commit_inner(items, &[], None, CommitMode::Moved)).await.map(|_| ())
    }

    /// True when every active replica of this hex's group has applied `seq`.
    async fn replicas_hold(&self, seq: u64) -> bool {
        let me = self.id.to_string();
        let replicas: Vec<String> = self
            .peers
            .lock()
            .await
            .iter()
            .filter(|p| p.status == "active" && p.hex.id != me && p.hex.role != crate::network::discovery::ROLE_ORACLE && self.in_my_group(&p.hex.id))
            .map(|p| p.hex.id.clone())
            .collect();
        replicas.iter().all(|r| self.replica_applied(r).is_some_and(|applied| applied >= seq))
    }

    /// Deletes this hex's documents of `slice`, which its partition must not own (B's copy of
    /// an aborted move, A's after the flip), a page per commit, for up to a few seconds from
    /// one scan. True when none are left.
    async fn delete_slice_page(&self, slice: u32) -> Result<bool> {
        if slicing::holds(self.owned_slices(), slice) {
            bail!(EngineError::Conflict(format!("Slice {} belongs to this partition; its documents stay.", slice)));
        }
        let deadline = tokio::time::Instant::now() + RELEASE_BUDGET;
        let mut items = Vec::new();
        for (tess, _) in self.tessellation_details() {
            if tess == IDEMPOTENCY_TESSELLATION || !self.moves_with_slice(&tess) {
                continue;
            }
            for id in self.visible_ids(&tess).await {
                if self.in_slice(&tess, id, slice) {
                    items.push(BatchItem { key: DocKey::new(&tess, id), op: WalOp::Delete { tessellation: tess.clone(), id }, expected_seq: None });
                }
            }
        }
        let mut items = items.into_iter().peekable();
        while items.peek().is_some() {
            if tokio::time::Instant::now() > deadline {
                return Ok(false);
            }
            self.commit_moved(items.by_ref().take(PAGE).collect()).await?;
        }
        Ok(true)
    }

    /// Answer a step of a move (see [`MoveCall`]), on an Overseer.
    pub(crate) async fn answer_move(&self, call: MoveCall) -> Result<Value> {
        self.ensure_writable()?;
        match call {
            MoveCall::Position => {
                let tessellations: Vec<String> = self.tessellation_details().into_iter().map(|(n, _)| n).filter(|n| self.moves_with_slice(n)).collect();
                Ok(json!({ "history": self.history_id(), "seq": self.changes.published_seq(), "tessellations": tessellations }))
            }
            MoveCall::Page { tessellation, slice, after } => {
                if !self.tessellation_exists(&tessellation) {
                    return Ok(json!({ "documents": [], "next": null }));
                }
                let (documents, next) = self.snapshot_page(&tessellation, after, PAGE, 1u64 << slice).await?;
                let documents: Vec<(Document, u64)> = documents.into_iter().filter(|(d, _)| self.moving_slice(&tessellation, d.id, Some(d)) == Some(slice)).collect();
                Ok(json!({ "documents": documents, "next": next }))
            }
            MoveCall::Changes { slice, after } => {
                let taken = if after < self.changes.available_after() {
                    self.changes_after(after, 1000).await
                } else {
                    self.changes.since(after, 1000)
                }
                .map_err(|e| EngineError::Conflict(format!("history_expired: changes after {} are no longer kept", e.available_after)))?;
                let last = taken.last().map_or(after, |c| c.seq);
                let changes: Vec<crate::changes::Change> = taken.iter().filter(|c| c.id.is_some_and(|id| self.moving_slice(&c.tessellation, id, c.document.as_ref()) == Some(slice))).map(|c| (**c).clone()).collect();
                Ok(json!({ "history": self.history_id(), "changes": changes, "last": last, "published": self.changes.published_seq() }))
            }
            MoveCall::Fence { slice, id } => self.fence(slice, id).await,
            MoveCall::Unfence { slice } => {
                if self.get_system_document(FENCES_TESSELLATION, fence_id(slice)).await?.is_some() {
                    let _crossing = self.cuts.crossing().await;
                    self.delete_system_document(FENCES_TESSELLATION, fence_id(slice)).await?;
                    tracing::info!("🚚 Slice {} takes writes again here (its move was undone).", slice);
                }
                Ok(json!({ "ok": true }))
            }
            MoveCall::FenceState { slice } => Ok(json!({ "fenced": slicing::holds(self.fenced_slices(), slice), "hex": self.id.to_string(), "history": self.history_id() })),
            MoveCall::Release { slice } => {
                let done = self.delete_slice_page(slice).await?;
                if done && self.get_system_document(FENCES_TESSELLATION, fence_id(slice)).await?.is_some() {
                    let _crossing = self.cuts.crossing().await;
                    self.delete_system_document(FENCES_TESSELLATION, fence_id(slice)).await?;
                    tracing::info!("🚚 Slice {} moved away; this partition's copy is deleted.", slice);
                }
                Ok(json!({ "done": done }))
            }
            MoveCall::Copy { mv } => {
                if self.my_partition() != Some(mv.to) {
                    bail!(EngineError::Invalid(format!("This hex isn't in partition {}.", mv.to)));
                }
                let mut copy = self.partitions.moves.copy.lock().unwrap();
                let same = copy.as_ref().is_some_and(|t| t.mv.id == mv.id && t.status.lock().unwrap().running);
                if !same {
                    if let Some(old) = copy.take() {
                        old.cancel.store(true, Ordering::Release);
                    }
                    let status = CopyStatus { running: true, ..Default::default() };
                    *copy = Some(CopyTask { mv, status: Arc::new(Mutex::new(status)), cancel: Arc::new(AtomicBool::new(false)) });
                    self.partitions.moves.wake.notify_one();
                }
                Ok(json!({ "ok": true }))
            }
            MoveCall::Progress { id } => {
                let copy = self.partitions.moves.copy.lock().unwrap();
                let status = copy.as_ref().filter(|t| t.mv.id == id).map(|t| t.status.lock().unwrap().clone()).unwrap_or_default();
                Ok(serde_json::to_value(status)?)
            }
            MoveCall::Discard { slice } => {
                if let Some(task) = self.partitions.moves.copy.lock().unwrap().take_if(|t| t.mv.slice == slice) {
                    task.cancel.store(true, Ordering::Release);
                }
                Ok(json!({ "done": self.delete_slice_page(slice).await? }))
            }
            MoveCall::DeliveryWork => Ok(json!({ "left": self.integration_work_left().await? })),
        }
    }

    /// A's side of the fence: record it (replicated before answering), wait for transactions
    /// holding documents of the slice, and answer the position B must reach.
    async fn fence(&self, slice: u32, id: Ulid) -> Result<Value> {
        if !slicing::holds(self.owned_slices(), slice) {
            bail!(EngineError::Invalid(format!("Slice {} isn't this partition's.", slice)));
        }
        {
            let _crossing = self.cuts.crossing().await;
            self.put_system_document(FENCES_TESSELLATION, fence_id(slice), json!({ "slice": slice, "move": id.to_string(), "at": now_ms() }), None).await?;
        }
        let fence_seq = self.changes.published_seq();
        let deadline = tokio::time::Instant::now() + FENCE_WAIT;
        let undo = |why: String| async move {
            let _crossing = self.cuts.crossing().await;
            let _ = self.delete_system_document(FENCES_TESSELLATION, fence_id(slice)).await;
            Err::<Value, anyhow::Error>(EngineError::Conflict(why).into())
        };
        // Transactions that held documents of the slice before the fence finish (their commit
        // isn't refused); nothing new can take one.
        while self.prepared_holds_in(|tess, doc| self.in_slice(tess, doc, slice)) {
            if tokio::time::Instant::now() > deadline {
                return undo(format!("Transactions held documents of slice {} for more than {} s; the move tries again later.", slice, FENCE_WAIT.as_secs())).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Every commit so far is published, so the position covers them.
        self.commit_barrier().await;
        let last = self.state.lock().await.next_seq.saturating_sub(1);
        while self.changes.published_seq() < last {
            if tokio::time::Instant::now() > deadline {
                return undo("This hex's changes weren't published in time.".into()).await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A new Overseer of this partition must have the fence too, or it would take writes
        // B never sees.
        while !self.replicas_hold(fence_seq).await {
            if tokio::time::Instant::now() > deadline {
                return undo(format!("This partition's replicas didn't confirm the fence of slice {} within {} s.", slice, FENCE_WAIT.as_secs())).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tracing::info!("🚧 Slice {} is fenced here at position {}: its writes wait for the move.", slice, last);
        Ok(json!({ "hex": self.id.to_string(), "history": self.history_id(), "seq": last }))
    }

    /// B's Overseer: run the copy it was asked for, if any (from the move task).
    pub(crate) async fn run_requested_copy(&self) {
        let task = {
            let copy = self.partitions.moves.copy.lock().unwrap();
            copy.as_ref().filter(|t| t.status.lock().unwrap().running && !t.cancel.load(Ordering::Acquire)).map(|t| (t.mv.clone(), t.status.clone(), t.cancel.clone()))
        };
        let Some((mv, status, cancel)) = task else { return };
        let result = self.copy_slice(&mv, &status, &cancel).await;
        let mut s = status.lock().unwrap();
        s.running = false;
        if let Err(e) = result {
            tracing::warn!("⚠️ Copying slice {} from partition {} failed: {:#}", mv.slice, mv.from, e);
            s.error = Some(format!("{:#}", e));
        }
    }

    async fn copy_slice(&self, mv: &SliceMove, status: &Mutex<CopyStatus>, cancel: &AtomicBool) -> Result<()> {
        let net = LatticeParticipants(self);
        let slice = mv.slice;
        let owned = || slicing::holds(self.owned_slices(), slice);
        if owned() {
            return Ok(());
        }
        // What an earlier try left.
        while !self.delete_slice_page(slice).await? {}
        let position = net.moves(mv.from, MoveCall::Position).await?;
        let history = position["history"].as_str().unwrap_or_default().to_string();
        let start = position["seq"].as_u64().unwrap_or(0);
        status.lock().unwrap().history = history.clone();
        tracing::info!("🚚 Copying slice {} from partition {} (from its position {}).", slice, mv.from, start);
        // The snapshot: each document with its version, so changes it already has are skipped.
        let mut versions: HashMap<DocKey, u64> = HashMap::new();
        let names: Vec<String> = serde_json::from_value(position["tessellations"].clone()).unwrap_or_default();
        for tess in names {
            let mut after: Option<Ulid> = None;
            loop {
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                let page = net.moves(mv.from, MoveCall::Page { tessellation: tess.clone(), slice, after }).await?;
                let documents: Vec<(Document, u64)> = serde_json::from_value(page["documents"].clone())?;
                let mut items = Vec::with_capacity(documents.len());
                for (doc, seq) in documents {
                    let key = DocKey::new(&tess, doc.id);
                    if seq > start {
                        versions.insert(key.clone(), seq);
                    }
                    items.push(BatchItem { key, op: WalOp::Put(doc), expected_seq: None });
                }
                let n = items.len() as u64;
                self.copy_vault_entries(mv.from, &items).await?;
                self.commit_moved(items).await?;
                status.lock().unwrap().copied += n;
                match page["next"].as_str().and_then(|s| Ulid::from_string(s).ok()) {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        {
            let mut s = status.lock().unwrap();
            s.applied = start;
            s.snapshot_done = true;
        }
        // Then A's changes, until the slice is this partition's (the flip waits for the fence).
        let mut applied = start;
        let mut written = self.changes.published_seq();
        loop {
            if cancel.load(Ordering::Acquire) || owned() {
                return Ok(());
            }
            let batch = net.moves(mv.from, MoveCall::Changes { slice, after: applied }).await?;
            if batch["history"].as_str() != Some(history.as_str()) {
                bail!("partition {}'s Overseer changed; the copy starts again", mv.from);
            }
            let changes: Vec<crate::changes::Change> = serde_json::from_value(batch["changes"].clone())?;
            let last = batch["last"].as_u64().unwrap_or(applied);
            let published = batch["published"].as_u64().unwrap_or(last);
            // The newest change of each document (one commit can't write a document twice).
            let mut newest: HashMap<DocKey, BatchItem> = HashMap::new();
            for change in changes {
                let Some(id) = change.id else { continue };
                let key = DocKey::new(&change.tessellation, id);
                if versions.get(&key).is_some_and(|v| *v >= change.seq) {
                    continue;
                }
                let op = match (change.kind, change.document) {
                    (ChangeKind::Put, Some(doc)) => WalOp::Put(doc),
                    _ => WalOp::Delete { tessellation: change.tessellation.clone(), id },
                };
                newest.insert(key.clone(), BatchItem { key, op, expected_seq: None });
            }
            let items: Vec<BatchItem> = newest.into_values().collect();
            let n = items.len() as u64;
            if n > 0 {
                self.copy_vault_entries(mv.from, &items).await?;
                self.commit_moved(items).await?;
                written = self.changes.published_seq();
            }
            applied = last;
            let replicated = self.replicas_hold(written).await;
            {
                let mut s = status.lock().unwrap();
                s.applied = applied;
                s.published = published;
                s.copied += n;
                s.replicated = replicated;
            }
            if n == 0 && applied >= published {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    _ = self.partitions.moves.wake.notified() => {}
                }
            }
        }
    }

    /// The vault entries (of vault tokens) the documents being copied refer to, from A.
    async fn copy_vault_entries(&self, from: u32, items: &[BatchItem]) -> Result<()> {
        let mut keys = Vec::new();
        for item in items {
            let WalOp::Put(doc) = &item.op else { continue };
            if !self.is_sliced_tessellation(&doc.tessellation) {
                continue;
            }
            let mut tokens = Vec::new();
            collect_tokens(&doc.data_json(), &mut tokens);
            for token in tokens {
                let key = DocKey::new(crate::tokens::VAULT_TESSELLATION, crate::tokens::vault_id(&doc.tessellation, &token));
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        if keys.is_empty() {
            return Ok(());
        }
        let found = super::coordinator::Participants::read(&LatticeParticipants(self), from, keys.clone()).await?;
        let items: Vec<BatchItem> = keys.into_iter().zip(found).filter_map(|(key, (doc, _))| doc.map(|d| BatchItem { key, op: WalOp::Put(d), expected_seq: None })).collect();
        self.commit_moved(items).await
    }

    // -----------------------------------------------------------------------
    // Partition 0: starting moves and driving them
    // -----------------------------------------------------------------------

    /// Every move recorded, newest first.
    pub async fn slice_moves(&self) -> Result<Vec<SliceMove>> {
        let mut moves: Vec<SliceMove> = self.all_documents(MOVES_TESSELLATION).await?.iter().filter_map(|d| serde_json::from_value(d.data_json()).ok()).collect();
        moves.sort_by_key(|m| std::cmp::Reverse(m.id));
        Ok(moves)
    }

    /// A move's record as stored now.
    async fn stored_move(&self, id: Ulid) -> Result<Option<SliceMove>> {
        Ok(self.get_system_document(MOVES_TESSELLATION, id).await?.and_then(|d| serde_json::from_value(d.data_json()).ok()))
    }

    async fn save_move(&self, mv: &mut SliceMove) -> Result<()> {
        mv.updated_ms = now_ms();
        // A crossing step: the record follows what the partitions did (see `engine::cuts`).
        let _crossing = self.cuts.crossing().await;
        self.put_system_document(MOVES_TESSELLATION, mv.id, serde_json::to_value(&*mv)?, None).await
    }

    /// Start moving `slice` to partition `to` (administrators, on partition 0's Overseer).
    pub async fn start_move(&self, slice: u32, to: u32) -> Result<SliceMove> {
        let invalid = |m: String| anyhow::Error::new(EngineError::Invalid(m));
        if !self.config.partitioning.enabled {
            return Err(invalid("Partitioning is off (partitioning.enabled).".into()));
        }
        if !self.leads_partition_zero() {
            return Err(invalid("Slices are moved by the Overseer of partition 0.".into()));
        }
        if slice >= slicing::SLICES {
            return Err(invalid(format!("Slice {} doesn't exist: slices are 0 to {}.", slice, slicing::SLICES - 1)));
        }
        let map = self.partition_map();
        if !map.partitions.iter().any(|p| p.id == to && !p.hexes.is_empty()) {
            return Err(invalid(format!("Partition {} isn't on the map.", to)));
        }
        let from = map.partition_of_slice(slice);
        if from == to {
            return Err(invalid(format!("Slice {} is partition {}'s already.", slice, to)));
        }
        if from == 0 && slicing::count(map.partitions.iter().find(|p| p.id == 0).map_or(0, |p| p.slices)) == 1 {
            return Err(invalid("Partition 0 keeps at least one slice.".into()));
        }
        let moves = self.slice_moves().await?;
        if let Some(active) = moves.iter().find(|m| m.state.in_progress()) {
            bail!(EngineError::Conflict(format!("Slice {} is moving now; one slice moves at a time.", active.slice)));
        }
        if moves.iter().any(|m| m.state.active() && m.slice == slice) {
            bail!(EngineError::Conflict(format!("Slice {} just moved; its old copy is still being deleted. Try again in a moment.", slice)));
        }
        let mut mv = SliceMove {
            id: Ulid::generate(),
            slice,
            from,
            to,
            state: MoveState::Copying,
            source_history: String::new(),
            fence_hex: String::new(),
            fence_seq: 0,
            started_ms: now_ms(),
            updated_ms: 0,
            fenced_ms: 0,
            flipped_ms: 0,
            error: None,
            abort_requested: false,
        };
        self.save_move(&mut mv).await?;
        tracing::info!("🚚 Moving slice {} from partition {} to partition {}.", slice, from, to);
        Ok(mv)
    }

    /// Ask the move under way to stop (before its flip; after it, it finishes).
    pub async fn abort_move(&self) -> Result<SliceMove> {
        let _record = self.partitions.moves.record.lock().await;
        let Some(mut mv) = self.slice_moves().await?.into_iter().find(|m| m.state.in_progress()) else {
            bail!(EngineError::NotFound("No slice is moving.".into()));
        };
        if !matches!(mv.state, MoveState::Copying | MoveState::Fenced) {
            bail!(EngineError::Conflict(format!("Slice {} has already moved; move it back to undo.", mv.slice)));
        }
        mv.abort_requested = true;
        self.save_move(&mut mv).await?;
        Ok(mv)
    }

    /// The rebalancing settings.
    pub async fn rebalancing(&self) -> Result<Rebalancing> {
        Ok(self.get_system_document(MOVES_TESSELLATION, rebalancing_id()).await?.and_then(|d| serde_json::from_value(d.data_json()).ok()).unwrap_or_default())
    }

    pub(crate) async fn save_rebalancing(&self, settings: &Rebalancing) -> Result<()> {
        self.put_system_document(MOVES_TESSELLATION, rebalancing_id(), serde_json::to_value(settings)?, None).await
    }

    /// Pause or resume automatic rebalancing (partition 0's Overseer).
    pub async fn pause_rebalancing(&self, paused: bool) -> Result<Rebalancing> {
        if !self.leads_partition_zero() {
            bail!(EngineError::Invalid("Rebalancing is set on the Overseer of partition 0.".into()));
        }
        let mut settings = self.rebalancing().await?;
        settings.paused = paused;
        if !paused {
            settings.halted = false;
        }
        self.save_rebalancing(&settings).await?;
        tracing::info!("🚚 Rebalancing {}.", if paused { "paused" } else { "resumed" });
        Ok(settings)
    }

    /// `PUT /status/partitions`: set the partitions, their hexes and which slices each owns.
    /// An empty one-partition lattice, or a change of hexes only, takes it at once. Otherwise
    /// the hexes take effect now (partitions new to the map start with no slices; partitions
    /// left out are drained and removed) and the slices move to the layout one at a time,
    /// as any slice move: the lattice keeps running, and `GET /status/partitions` shows them.
    pub async fn apply_partition_layout(&self, wanted: Vec<crate::partitioning::Partition>) -> Result<crate::partitioning::PartitionMap> {
        let current = self.partition_map();
        let layout = crate::partitioning::PartitionMap { generations: current.generations.clone(), epoch: current.epoch + 1, partitions: wanted.clone() };
        layout.validate().map_err(|e| EngineError::Invalid(format!("{:#}", e)))?;
        if crate::partitioning::same_owners(&current, &layout) || (current.is_single() && !self.holds_user_documents().await?) {
            return self.set_partition_map(wanted).await;
        }
        if !self.leads_partition_zero() {
            bail!(EngineError::Invalid("The partition map is changed on the Overseer of partition 0.".into()));
        }
        if let Some(p) = wanted.iter().find(|p| p.hexes.is_empty() && p.slices != 0) {
            bail!(EngineError::Invalid(format!("Partition {} has no hexes: the lattice holds documents, so slices only move to a partition with hexes to copy them.", p.id)));
        }
        // Now: the hexes as asked, every slice where it is.
        let mut now: Vec<crate::partitioning::Partition> = wanted
            .iter()
            .map(|p| crate::partitioning::Partition { id: p.id, slices: current.partitions.iter().find(|c| c.id == p.id).map_or(0, |c| c.slices), hexes: p.hexes.clone() })
            .collect();
        let mut settings = self.rebalancing().await?;
        for p in current.partitions.iter().filter(|c| !wanted.iter().any(|w| w.id == c.id)) {
            if p.slices != 0 {
                now.push(p.clone());
                if !settings.draining.contains(&p.id) {
                    settings.draining.push(p.id);
                }
            }
        }
        let map = self.set_partition_map(now).await?;
        settings.target = (0..slicing::SLICES).map(|s| (s, layout.partition_of_slice(s))).collect();
        // Moves start now even if rebalancing was paused; once the layout is reached it pauses.
        settings.halted = false;
        settings.paused = false;
        self.save_rebalancing(&settings).await?;
        let moving = (0..slicing::SLICES).filter(|s| map.partition_of_slice(*s) != layout.partition_of_slice(*s)).count();
        tracing::info!("🚚 New partition layout: {} slice(s) move to it, one at a time.", moving);
        Ok(map)
    }

    /// True if any user tessellation holds a document (on a one-partition lattice, all of them).
    async fn holds_user_documents(&self) -> Result<bool> {
        for (name, _) in self.tessellation_details() {
            if !self.is_system_tessellation(&name) && self.count_documents(&name).await? > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Start removing a partition: its slices move to the others, then it leaves the map and
    /// its hexes wait to form a partition again.
    pub async fn remove_partition(&self, partition: u32) -> Result<Rebalancing> {
        if !self.leads_partition_zero() {
            bail!(EngineError::Invalid("Partitions are removed on the Overseer of partition 0.".into()));
        }
        if partition == 0 {
            bail!(EngineError::Invalid("Partition 0 holds the lattice-wide records; it stays.".into()));
        }
        let map = self.partition_map();
        if !map.partitions.iter().any(|p| p.id == partition) {
            bail!(EngineError::NotFound(format!("Partition {} isn't on the map.", partition)));
        }
        let mut settings = self.rebalancing().await?;
        if !settings.draining.contains(&partition) {
            settings.draining.push(partition);
        }
        if map.partitions.iter().filter(|p| !settings.draining.contains(&p.id) && (p.id == 0 || !p.hexes.is_empty())).count() == 0 {
            bail!(EngineError::Invalid("No partition would be left to take the slices.".into()));
        }
        self.save_rebalancing(&settings).await?;
        tracing::info!("🚚 Removing partition {}: its slices move to the others.", partition);
        Ok(settings)
    }

    /// Undo a finished move: pause rebalancing (it would move the slice again) and move the
    /// slice back.
    pub async fn undo_move(&self, id: Ulid) -> Result<SliceMove> {
        let Some(mv) = self.slice_moves().await?.into_iter().find(|m| m.id == id) else {
            bail!(EngineError::NotFound(format!("No move {}.", id)));
        };
        if mv.state != MoveState::Done {
            bail!(EngineError::Conflict("Only a finished move is undone this way; stop one under way instead.".into()));
        }
        self.pause_rebalancing(true).await?;
        self.start_move(mv.slice, mv.from).await
    }

    /// One round (partition 0's Overseer, from the move task): every move under way and
    /// releasing, then, with none under way and rebalancing not paused, the next move.
    pub(crate) async fn drive_move(&self) -> Result<()> {
        if !self.config.partitioning.enabled || !self.leads_partition_zero() {
            return Ok(());
        }
        if self.tessellation_exists(MOVES_TESSELLATION) && self.rebalancing().await?.halted {
            return Ok(());
        }
        let moves = if self.tessellation_exists(MOVES_TESSELLATION) { self.slice_moves().await? } else { Vec::new() };
        let mut driven = false;
        for mv in moves.into_iter().filter(|m| m.state.active()) {
            driven = true;
            if let Err(e) = self.drive_one(mv).await {
                tracing::debug!("🚚 A round of a slice move failed: {:#}", e);
            }
        }
        // As the moves stand now: one that just flipped lets the next start this round.
        let moves = if driven { self.slice_moves().await? } else { Vec::new() };
        let busy: SliceMask = moves.iter().filter(|m| m.state.active()).fold(0, |mask, m| mask | (1u64 << m.slice));
        if moves.iter().any(|m| m.state.in_progress()) {
            return Ok(());
        }
        let mut settings = self.rebalancing().await?;
        let map = self.partition_map();
        // A drained partition with nothing left (and nothing releasing) leaves the map.
        if let Some(gone) = settings.draining.iter().copied().find(|d| map.partitions.iter().find(|p| p.id == *d).is_none_or(|p| p.slices == 0)) {
            if let Some(partition) = map.partitions.iter().find(|p| p.id == gone) {
                if busy != 0 {
                    return Ok(());
                }
                // Its integration deliveries finish first: they can't move with the slices.
                if !partition.hexes.is_empty() {
                    let left = LatticeParticipants(self).moves(gone, MoveCall::DeliveryWork).await
                        .map_err(|e| anyhow::anyhow!("Partition {} can't say whether its integration deliveries are finished: {:#}", gone, e))?;
                    let left = left["left"].as_u64().unwrap_or(u64::MAX);
                    if left > 0 {
                        tracing::info!("🚚 Partition {} waits to leave until its {} integration event(s) and deliveries are finished or discarded.", gone, left);
                        return Ok(());
                    }
                }
                let mut left: Vec<crate::partitioning::Partition> = map.partitions.iter().filter(|p| p.id != gone).cloned().collect();
                // Back to one partition: the implicit map (every hex; labelled ones wait).
                if left.len() == 1 {
                    left[0].hexes.clear();
                }
                self.set_partition_map(left).await?;
                tracing::info!("🚚 Partition {} is removed; its hexes wait to form a partition again.", gone);
            }
            settings.draining.retain(|d| *d != gone);
            self.save_rebalancing(&settings).await?;
            return Ok(());
        }
        // Draining goes on while paused: an administrator asked for it.
        if settings.paused && settings.draining.is_empty() {
            return Ok(());
        }
        let next = plan_next(&map, &settings.draining, &settings.target, busy);
        // The layout an administrator set is reached: it holds (rebalancing stays paused).
        if next.is_none() && !settings.target.is_empty() && busy == 0 {
            settings.target.clear();
            settings.paused = true;
            self.save_rebalancing(&settings).await?;
            tracing::info!("🚚 The partition layout set by an administrator is in place; rebalancing stays paused so it holds.");
            return Ok(());
        }
        if let Some((slice, from, to)) = next {
            // Only once both ends have an Overseer (this hex, for partition 0): the destination
            // copies from the source.
            let map = &map;
            let led = |partition: u32| async move {
                self.my_partition() == Some(partition)
                    || self.peers.lock().await.iter().any(|p| p.status == "active" && p.hex.role == crate::network::discovery::ROLE_OVERSEER && map.partition_of_hex(&p.hex.id) == Some(partition))
            };
            if led(from).await && led(to).await {
                let mv = self.start_move(slice, to).await?;
                // Its copy starts this round.
                self.drive_one(mv).await?;
            }
        }
        Ok(())
    }

    async fn drive_one(&self, mut mv: SliceMove) -> Result<()> {
        let net = LatticeParticipants(self);
        let flipped = self.partition_map().partition_of_slice(mv.slice) == mv.to;
        match mv.state {
            MoveState::Copying | MoveState::Fenced if flipped => {
                // The map went in, the record didn't (partition 0's Overseer changed in between).
                mv.state = MoveState::Flipped;
                mv.flipped_ms = now_ms();
                self.save_move(&mut mv).await?;
            }
            MoveState::Copying | MoveState::Fenced if mv.abort_requested => self.begin_abort(&mut mv, "An administrator stopped the move.").await?,
            MoveState::Copying => {
                let progress: CopyStatus = serde_json::from_value(net.moves(mv.to, MoveCall::Progress { id: mv.id }).await?)?;
                if !progress.running {
                    if let Some(e) = progress.error {
                        tracing::info!("🚚 Copying slice {} failed ({}); it starts again.", mv.slice, e);
                    }
                    net.moves(mv.to, MoveCall::Copy { mv: mv.clone() }).await?;
                    return Ok(());
                }
                if progress.snapshot_done && progress.published.saturating_sub(progress.applied) <= CLOSE_BEHIND {
                    match net.moves(mv.from, MoveCall::Fence { slice: mv.slice, id: mv.id }).await {
                        Ok(fence) => {
                            // An abort asked for while the source fenced is kept: the next
                            // round undoes the move (unfencing the slice) instead of flipping.
                            let _record = self.partitions.moves.record.lock().await;
                            mv.abort_requested |= self.stored_move(mv.id).await?.is_some_and(|m| m.abort_requested);
                            mv.state = MoveState::Fenced;
                            mv.fence_hex = fence["hex"].as_str().unwrap_or_default().to_string();
                            mv.source_history = fence["history"].as_str().unwrap_or_default().to_string();
                            mv.fence_seq = fence["seq"].as_u64().unwrap_or(u64::MAX);
                            mv.fenced_ms = now_ms();
                            self.save_move(&mut mv).await?;
                        }
                        Err(e) => tracing::info!("🚚 Fencing slice {} wasn't possible yet: {:#}", mv.slice, e),
                    }
                }
            }
            MoveState::Fenced => {
                if now_ms() - mv.fenced_ms > FENCE_LIMIT_MS {
                    return self.begin_abort(&mut mv, "The copy didn't reach the fence in time.").await;
                }
                let fence = net.moves(mv.from, MoveCall::FenceState { slice: mv.slice }).await?;
                if fence["fenced"] != true || fence["hex"].as_str() != Some(mv.fence_hex.as_str()) || fence["history"].as_str() != Some(mv.source_history.as_str()) {
                    return self.begin_abort(&mut mv, "The source partition's Overseer changed during the fence.").await;
                }
                let progress: CopyStatus = serde_json::from_value(net.moves(mv.to, MoveCall::Progress { id: mv.id }).await?)?;
                if !progress.running {
                    net.moves(mv.to, MoveCall::Copy { mv: mv.clone() }).await?;
                    return Ok(());
                }
                if progress.history == mv.source_history && progress.applied >= mv.fence_seq && progress.replicated {
                    // No abort can come in between this check and the flip.
                    let _record = self.partitions.moves.record.lock().await;
                    if self.stored_move(mv.id).await?.is_some_and(|m| m.abort_requested) {
                        mv.abort_requested = true;
                        return self.begin_abort(&mut mv, "An administrator stopped the move.").await;
                    }
                    self.flip_slice(mv.slice, mv.from, mv.to).await?;
                    mv.state = MoveState::Flipped;
                    mv.flipped_ms = now_ms();
                    self.save_move(&mut mv).await?;
                    tracing::info!("🚚 Slice {} is partition {}'s now.", mv.slice, mv.to);
                }
            }
            MoveState::Flipped => {
                if now_ms() - mv.flipped_ms < RELEASE_GRACE_MS {
                    return Ok(());
                }
                let released = net.moves(mv.from, MoveCall::Release { slice: mv.slice }).await?;
                if released["done"] == true {
                    mv.state = MoveState::Done;
                    self.save_move(&mut mv).await?;
                    tracing::info!("✅ Slice {} moved from partition {} to partition {}.", mv.slice, mv.from, mv.to);
                }
            }
            MoveState::Aborting => {
                net.moves(mv.from, MoveCall::Unfence { slice: mv.slice }).await?;
                let discarded = net.moves(mv.to, MoveCall::Discard { slice: mv.slice }).await?;
                if discarded["done"] == true {
                    mv.state = MoveState::Aborted;
                    self.save_move(&mut mv).await?;
                    tracing::info!("🚚 The move of slice {} was undone: {}", mv.slice, mv.error.clone().unwrap_or_default());
                }
            }
            MoveState::Done | MoveState::Aborted => {}
        }
        Ok(())
    }

    async fn begin_abort(&self, mv: &mut SliceMove, why: &str) -> Result<()> {
        tracing::warn!("⚠️ Undoing the move of slice {}: {}", mv.slice, why);
        mv.state = MoveState::Aborting;
        mv.error = Some(why.to_string());
        self.save_move(mv).await
    }
}

/// Strings in a document that look like tokens.
fn collect_tokens(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) if crate::tokens::is_token(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| collect_tokens(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_tokens(v, out)),
        _ => {}
    }
}

/// The move task, on every hex: B's Overseer runs a copy it was asked for; partition 0's
/// Overseer drives the move under way.
pub fn spawn_move_task(engine: Arc<HexDBEngine>, shutdown_rx: tokio::sync::watch::Receiver<()>) {
    if !engine.config.partitioning.enabled {
        return;
    }
    let (copier, copier_rx) = (engine.clone(), shutdown_rx.clone());
    crate::tasks::supervise_background("slice copies", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (copier.clone(), copier_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = engine.partitions.moves.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                if engine.is_writable() {
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        _ = engine.run_requested_copy() => {}
                    }
                }
            }
        }
    });
    crate::tasks::supervise_background("slice moves", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                if let Err(e) = engine.drive_move().await {
                    tracing::debug!("🚚 A round of the slice move failed: {:#}", e);
                }
            }
        }
    });
}
