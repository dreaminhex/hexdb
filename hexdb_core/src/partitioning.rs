// HexDB Core Partitioning: the partition map
//
// Partitioned writes (design/partitioning.md) split the 64 slices into groups,
// each with its own Overseer. This is stage 1: the map, its epoch, and routing
// through it, with one partition holding every slice. Nothing behaves
// differently yet; later stages add partitions and move slices between them.
//
// The map says which partition owns each slice and which hexes form each
// partition's group. Every change gets a higher epoch. Versions are documents
// in the `_partitions` system tessellation (partition 0 holds every system
// tessellation), so they replicate to every hex and survive failover like any
// other system data. A lattice that never wrote one has the implicit map:
// partition 0, every slice, epoch 1. Upgrading from 2.x therefore writes nothing.
//
// With `partitioning.enabled`, a hex that forwards a request to a partition's
// Overseer sends the epoch of the map it routed by, covered by the lattice
// signature. An Overseer whose map has another epoch refuses the request before
// doing anything (421 `partition_epoch`), so the forwarding hex can reload its
// map and send it again without risk of running it twice. Hexes only send the
// epoch once every live hex runs a version that understands it; older ones
// would reject the signature.

use crate::engine::{DocumentQuery, HexDBEngine};
use crate::filter::Filter;
use crate::slicing::{SliceMask, ALL_SLICES, SLICES};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, RwLock};
use tracing::{info, warn};

/// System tessellation holding the versions of the partition map.
pub const PARTITIONS_TESSELLATION: &str = "_partitions";
/// Header carrying the epoch a forwarded request was routed by.
pub const PARTITION_EPOCH_HEADER: &str = "x-hexdb-partition-epoch";
/// Error code of a request routed by another epoch than the receiving Overseer's.
pub const EPOCH_MISMATCH_CODE: &str = "partition_epoch";
/// The first version that understands partition epochs on forwarded requests.
pub const FIRST_VERSION: &str = "2.6.0";
/// The first version with partition groups: a map with several partitions needs every hex on it.
pub const STAGE_2_VERSION: &str = "2.7.0";
/// Hexes administrators were told can form a partition (in the data folder of partition 0's Overseer).
const CANDIDATES_NOTIFIED: &str = "partition-candidates.json";

/// One partition: the slices it owns and the hexes of its group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partition {
    pub id: u32,
    /// The slices this partition owns, one bit each.
    pub slices: SliceMask,
    /// IDs of the hexes in this partition's group. Empty in the implicit map:
    /// every hex of the lattice.
    #[serde(default)]
    pub hexes: Vec<String>,
}

/// Which partition owns each slice, at an epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionMap {
    pub epoch: u64,
    pub partitions: Vec<Partition>,
    /// How many times each slice has moved between partitions (stage 4); slices that never
    /// moved aren't listed. Part of every document version in the slice (see [`DocVersion`]).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub generations: std::collections::BTreeMap<u32, u32>,
}

/// A document's version as clients see it: its sequence number in its partition's history,
/// and how many times its slice has moved. A move gives the slice's documents new sequence
/// numbers from another history, so a version from before a move must never match one after
/// it; the generation tells them apart. Written as a plain number while the slice never
/// moved (as before 3.0), and as "generation.sequence" after.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DocVersion {
    pub generation: u32,
    pub seq: u64,
}

impl DocVersion {
    /// From a request: a number, or a string "seq" or "generation.seq".
    pub fn parse(value: &serde_json::Value) -> Option<DocVersion> {
        if let Some(seq) = value.as_u64() {
            return Some(DocVersion { generation: 0, seq });
        }
        let text = value.as_str()?.trim().trim_matches('"');
        match text.split_once('.') {
            Some((g, s)) => Some(DocVersion { generation: g.parse().ok()?, seq: s.parse().ok()? }),
            None => Some(DocVersion { generation: 0, seq: text.parse().ok()? }),
        }
    }
}

impl std::fmt::Display for DocVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.generation == 0 {
            write!(f, "{}", self.seq)
        } else {
            write!(f, "{}.{}", self.generation, self.seq)
        }
    }
}

impl<'de> Deserialize<'de> for DocVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        DocVersion::parse(&value).ok_or_else(|| serde::de::Error::custom("a version is a number or \"generation.sequence\""))
    }
}

impl Serialize for DocVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if self.generation == 0 {
            serializer.serialize_u64(self.seq)
        } else {
            serializer.serialize_str(&self.to_string())
        }
    }
}

impl Default for PartitionMap {
    /// The implicit map of every lattice that hasn't partitioned: one partition, every slice.
    fn default() -> Self {
        PartitionMap { generations: Default::default(), epoch: 1, partitions: vec![Partition { id: 0, slices: ALL_SLICES, hexes: Vec::new() }] }
    }
}

impl PartitionMap {
    /// Checks that every slice belongs to exactly one partition, that partition 0
    /// exists (it holds the system tessellations), and that IDs and hexes are unique.
    pub fn validate(&self) -> Result<()> {
        if self.epoch == 0 {
            bail!("A partition map's epoch starts at 1.");
        }
        if !self.partitions.iter().any(|p| p.id == 0) {
            bail!("Partition 0 is missing; it holds the system tessellations.");
        }
        let mut seen_ids = std::collections::BTreeSet::new();
        let mut seen_hexes = std::collections::BTreeSet::new();
        let mut covered: SliceMask = 0;
        for p in &self.partitions {
            if !seen_ids.insert(p.id) {
                bail!("Partition {} is listed twice.", p.id);
            }
            // A partition formed from new hexes (stage 4) owns no slices until some move to it.
            if p.slices == 0 && (p.id == 0 || p.hexes.is_empty()) {
                bail!("Partition {} owns no slices.", p.id);
            }
            if covered & p.slices != 0 {
                bail!("Slices {:?} belong to more than one partition.", crate::slicing::list(covered & p.slices));
            }
            covered |= p.slices;
            for hex in &p.hexes {
                // One partition per hex (design decision 1).
                if !seen_hexes.insert(hex.as_str()) {
                    bail!("Hex {} is in more than one partition.", hex);
                }
            }
        }
        if covered != ALL_SLICES {
            bail!("Slices {:?} belong to no partition.", crate::slicing::list(!covered));
        }
        Ok(())
    }

    /// The partition owning `slice`. A valid map always has one; partition 0 otherwise.
    pub fn partition_of_slice(&self, slice: u32) -> u32 {
        debug_assert!(slice < SLICES);
        self.partitions.iter().find(|p| crate::slicing::holds(p.slices, slice)).map_or(0, |p| p.id)
    }

    /// The partition a document of a user tessellation belongs to, by its slice. System
    /// tessellations aren't placed by hash: see [`HexDBEngine::placement`].
    pub fn partition_of(&self, tessellation: &str, id: ulid::Ulid) -> u32 {
        self.partition_of_slice(crate::slicing::slice_of(tessellation, id))
    }

    /// The partition a hex belongs to. In the implicit map (no hexes listed), every hex is in partition 0.
    pub fn partition_of_hex(&self, hex: &str) -> Option<u32> {
        if self.partitions.len() == 1 && self.partitions[0].hexes.is_empty() {
            return Some(self.partitions[0].id);
        }
        self.partitions.iter().find(|p| p.hexes.iter().any(|h| h == hex)).map(|p| p.id)
    }

    /// True while the whole lattice is one partition (every lattice until stage 2).
    pub fn is_single(&self) -> bool {
        self.partitions.len() == 1
    }

    /// The map as stored in `_partitions`: one document per epoch.
    pub fn to_document(&self) -> serde_json::Value {
        let mut doc = serde_json::json!({ "epoch": self.epoch, "partitions": self.partitions });
        if !self.generations.is_empty() {
            doc["generations"] = serde_json::json!(self.generations);
        }
        doc
    }

    /// How many times `slice` has moved.
    pub fn generation(&self, slice: u32) -> u32 {
        self.generations.get(&slice).copied().unwrap_or(0)
    }

    /// The newest valid map among stored versions; the implicit map if there are none.
    /// An invalid version is skipped (and named in the error list), never applied, and
    /// so is an epoch two different versions claim: no hex can know which one is meant.
    pub fn newest(versions: impl IntoIterator<Item = serde_json::Value>) -> (PartitionMap, Vec<String>) {
        let mut by_epoch: std::collections::BTreeMap<u64, Vec<PartitionMap>> = std::collections::BTreeMap::new();
        let mut errors = Vec::new();
        for doc in versions {
            match serde_json::from_value::<PartitionMap>(doc).map_err(anyhow::Error::from).and_then(|m| m.validate().map(|_| m)) {
                Ok(map) => by_epoch.entry(map.epoch).or_default().push(map),
                Err(e) => errors.push(format!("{:#}", e)),
            }
        }
        for (epoch, maps) in by_epoch.into_iter().rev() {
            if maps.iter().all(|m| *m == maps[0]) {
                return (maps.into_iter().next().unwrap_or_default(), errors);
            }
            errors.push(format!("epoch {} has {} different versions; none is applied", epoch, maps.len()));
        }
        (PartitionMap::default(), errors)
    }
}

/// The map this hex routes by, and what it last read.
#[derive(Default)]
pub struct PartitionState {
    map: RwLock<PartitionMap>,
    /// `_partitions`' generation when last read, so an unchanged map isn't read again.
    seen: Mutex<Option<u64>>,
    /// Set while a new map is being committed: user writes are refused meanwhile
    /// (checked under the commit lock), so none slips in between the emptiness check
    /// and the new map.
    pub(crate) changing: std::sync::atomic::AtomicBool,
    /// Held while a map change or a user unique index is committed: a unique index is
    /// checked on one partition only, so a lattice is never split while it has one.
    pub(crate) layout: tokio::sync::Mutex<()>,
    /// Stored versions that failed validation (never applied).
    rejected: Mutex<Vec<String>>,
    /// Hexes started with `partitioning.join_as`, as discovery last saw them (stage 4).
    waiting: RwLock<std::collections::HashSet<String>>,
    /// Slice moves: fences, and the copy this hex runs (stage 4).
    pub(crate) moves: crate::engine::moves::MoveRuntime,
}

/// System tessellations whose records are written in the same commit as a user
/// document (idempotency records, vault entries, the trash and delete history), or
/// that hold what runs per partition (plugin, trigger and stream source cursors).
/// Each record stays in the partition that wrote it, so a commit stays one commit in
/// one partition's WAL (design/partitioning-stage-2.md).
pub const PARTITION_LOCAL_TESSELLATIONS: &[&str] = &[
    crate::engine::writes::IDEMPOTENCY_TESSELLATION,
    crate::engine::prepared::TX_TESSELLATION,
    crate::engine::prepared::TX_PREPARED_TESSELLATION,
    crate::tokens::VAULT_TESSELLATION,
    crate::engine::deletes::TRASH_TESSELLATION,
    crate::engine::deletes::DELETES_TESSELLATION,
    crate::files::TRASH_TESSELLATION,
    crate::plugins::PLUGIN_CURSORS_TESSELLATION,
    crate::triggers::TRIGGER_CURSORS_TESSELLATION,
    crate::streams::STREAM_OFFSETS_TESSELLATION,
    // Integration delivery: captured with the writes of the partition, delivered from it.
    crate::integrations::OUTBOX_TESSELLATION,
    crate::integrations::DELIVERY_INTENTS_TESSELLATION,
    crate::integrations::DELIVERY_HISTORY_TESSELLATION,
    crate::integrations::DELIVERY_ATTEMPTS_TESSELLATION,
    crate::integrations::DELIVERY_CONTROL_TESSELLATION,
    crate::files::UPLOADS_TESSELLATION,
    crate::engine::moves::FENCES_TESSELLATION,
];

/// System tessellations placed by their IDs' slices, like user documents: the
/// reservations of unique values (`engine::unique`), which every writer of a value must
/// find in one partition, and file submissions, whose IDs share their file's slice so a
/// submission commits with its file when approved (`engine::files::approvals`).
pub const KEY_PLACED_TESSELLATIONS: &[&str] = &[crate::engine::unique::UNIQUE_TESSELLATION, crate::files::APPROVALS_TESSELLATION];

/// System tessellations each hex writes for itself (its own
/// audit entries, sign-in failures and AI usage), rather than getting them from
/// partition 0: a hex outside partition 0 keeps its own.
pub const HEX_WRITTEN_TESSELLATIONS: &[&str] = &[crate::audit::AUDIT_TESSELLATION, crate::access_log::ACCESS_TESSELLATION, crate::auth::THROTTLE_TESSELLATION, crate::ai::AI_USAGE_TESSELLATION];

/// Where a record belongs in a partitioned lattice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// In this partition: a user document by its slice, or a lattice-wide system
    /// record (users, roles, keys, the configuration...) in partition 0.
    Partition(u32),
    /// In whichever partition wrote it: see [`PARTITION_LOCAL_TESSELLATIONS`].
    WithItsWrite,
}

impl HexDBEngine {
    #[cfg(test)]
    pub(crate) fn set_partition_map_for_test(&self, map: PartitionMap) {
        *self.partitions.map.write().unwrap() = map;
    }

    /// True on the Overseer of partition 0 (the Overseer, on a one-partition lattice): where
    /// what runs once per lattice runs (schedules, stream processing).
    pub fn leads_partition_zero(&self) -> bool {
        self.is_writable() && self.my_partition() == Some(0)
    }

    /// This hex's partition: Some(0) on a one-partition lattice, None for a hex a
    /// multi-partition map doesn't place (it holds nothing and is never elected), and None
    /// for a hex waiting to form a partition (see [`Self::waits_to_form`]).
    pub fn my_partition(&self) -> Option<u32> {
        let map = self.partitions.map.read().unwrap();
        let me = self.id.to_string();
        if self.waits_to_form(&map, &me) {
            return None;
        }
        map.partition_of_hex(&me)
    }

    /// Records which hexes discovery saw started with `partitioning.join_as`.
    pub fn note_waiting_hexes<'a>(&self, hexes: impl IntoIterator<Item = &'a crate::network::discovery::PeerHex>) {
        *self.partitions.waiting.write().unwrap() = hexes.into_iter().filter(|h| !h.join_as.is_empty()).map(|h| h.id.clone()).collect();
    }

    /// True for a hex started with `partitioning.join_as` on a one-partition lattice: it waits
    /// for an administrator to form a partition of it, so until then it's in no group, holds
    /// no user data and is never elected, like a hex a split lattice's map doesn't place.
    /// On a split lattice the map alone decides.
    fn waits_to_form(&self, map: &PartitionMap, hex: &str) -> bool {
        if !map.is_single() || !map.partitions[0].hexes.is_empty() {
            return false;
        }
        if hex == self.id.to_string() {
            self.config.partitioning.enabled && !self.config.partitioning.join_as.trim().is_empty()
        } else {
            self.partitions.waiting.read().unwrap().contains(hex)
        }
    }

    /// True if `hex_id` is in this hex's group: every hex on a one-partition lattice;
    /// otherwise the hexes the map puts in this hex's partition. Elections, quorum,
    /// replication and handovers happen within a group (design/partitioning-stage-2.md).
    pub fn in_my_group(&self, hex_id: &str) -> bool {
        let map = self.partitions.map.read().unwrap();
        let me = self.id.to_string();
        if self.waits_to_form(&map, &me) || self.waits_to_form(&map, hex_id) {
            return false;
        }
        if map.is_single() {
            return true;
        }
        match map.partition_of_hex(&me) {
            Some(mine) => map.partition_of_hex(hex_id) == Some(mine),
            None => false,
        }
    }

    /// The slices this hex's partition owns: every slice on a one-partition lattice
    /// (every lattice until stage 2), its partition's mask otherwise, and none for a hex
    /// the map doesn't place. "Holds all it should" means holding these, not all 64.
    pub fn owned_slices(&self) -> SliceMask {
        let map = self.partitions.map.read().unwrap();
        if self.waits_to_form(&map, &self.id.to_string()) {
            return 0;
        }
        if map.is_single() {
            return ALL_SLICES;
        }
        map.partition_of_hex(&self.id.to_string()).and_then(|id| map.partitions.iter().find(|p| p.id == id)).map_or(0, |p| p.slices)
    }

    /// The slices whose documents of `tessellation` reads here may show: this partition's,
    /// on a split lattice, for user documents. None when reads show everything (a
    /// one-partition lattice, or a system tessellation). A partition can hold documents of
    /// slices it doesn't own: B while it copies a slice that moves to it, A after the move
    /// until it releases them (stage 4); every read leaves those out.
    pub(crate) fn readable_slices(&self, tessellation: &str) -> Option<SliceMask> {
        if self.partitions.map.read().unwrap().is_single() || !self.is_sliced_tessellation(tessellation) {
            return None;
        }
        Some(self.owned_slices())
    }

    /// A document's version as clients see it (see [`DocVersion`]).
    pub fn doc_version(&self, tessellation: &str, id: ulid::Ulid, seq: u64) -> DocVersion {
        let generation = if self.is_sliced_tessellation(tessellation) { self.partitions.map.read().unwrap().generation(crate::slicing::slice_of(tessellation, id)) } else { 0 };
        DocVersion { generation, seq }
    }

    /// True if reads here leave this document out (see [`Self::readable_slices`]).
    pub(crate) fn hides(&self, tessellation: &str, id: ulid::Ulid) -> bool {
        self.readable_slices(tessellation).is_some_and(|mask| !crate::slicing::holds(mask, crate::slicing::slice_of(tessellation, id)))
    }

    /// Lattice-wide system tessellations every hex gets from partition 0's Overseer
    /// (users, roles, API keys, the configuration, the partition map...): system ones,
    /// but not those that travel with their write, aren't replicated at all, or that
    /// each hex writes for itself.
    pub fn in_system_scope(&self, tessellation: &str) -> bool {
        self.is_system_tessellation(tessellation)
            && !PARTITION_LOCAL_TESSELLATIONS.contains(&tessellation)
            && !KEY_PLACED_TESSELLATIONS.contains(&tessellation)
            && !HEX_WRITTEN_TESSELLATIONS.contains(&tessellation)
            && !crate::engine::is_local_only(tessellation)
    }

    /// True when this hex gets `tessellation` from partition 0's system stream instead of
    /// its own group: on a multi-partition lattice, outside partition 0. Its group's feed
    /// and snapshot leave it out, and a group full sync never drops or thins it out.
    pub fn from_system_stream(&self, tessellation: &str) -> bool {
        self.my_partition() != Some(0) && self.in_system_scope(tessellation)
    }

    /// Why a write can't be committed here, if one of its user documents belongs to a
    /// partition this hex isn't in. Always None on a one-partition lattice.
    pub(crate) fn misplaced_write(&self, items: &[crate::engine::writes::BatchItem]) -> Option<String> {
        let map = self.partitions.map.read().unwrap();
        if map.is_single() {
            return None;
        }
        let mine = map.partition_of_hex(&self.id.to_string());
        for item in items {
            let tess = &item.key.tessellation;
            // Lattice-wide system records are partition 0's: a hex outside it has them
            // only as copies (its system stream would remove one written here).
            if mine != Some(0) && self.in_system_scope(tess) {
                return Some(format!("'{}' is kept by partition 0, which this hex isn't in. Nothing was written; send it to a hex of partition 0.", tess));
            }
            if PARTITION_LOCAL_TESSELLATIONS.contains(&tess.as_str()) || (self.is_system_tessellation(tess) && !KEY_PLACED_TESSELLATIONS.contains(&tess.as_str())) {
                continue;
            }
            let owner = map.partition_of(tess, item.key.id);
            if mine != Some(owner) {
                return Some(format!("This document belongs to partition {}, which this hex isn't in, and no hex of it could take the write here. Nothing was written; try again.", owner));
            }
        }
        None
    }

    /// A new document ID for `tessellation`. On a partitioned lattice it's drawn until it
    /// falls in a slice this hex's partition owns, so an insert commits on the hex that
    /// received it (its group's Overseer) and never has to cross to another partition;
    /// placement stays by hash. Two partitions take about two draws.
    pub fn new_document_id(&self, tessellation: &str) -> ulid::Ulid {
        let owned = self.owned_slices();
        if owned == ALL_SLICES || owned == 0 || self.is_system_tessellation(tessellation) {
            return ulid::Ulid::generate();
        }
        loop {
            let id = ulid::Ulid::generate();
            if crate::slicing::holds(owned, crate::slicing::slice_of(tessellation, id)) {
                return id;
            }
        }
    }

    /// Where a record of `tessellation` with `id` belongs. System tessellations are
    /// recognized as the engine does (the `_` prefix, `users` and `roles`, or a catalog
    /// kind of `system`), never by hash.
    pub fn placement(&self, tessellation: &str, id: ulid::Ulid) -> Placement {
        if PARTITION_LOCAL_TESSELLATIONS.contains(&tessellation) {
            Placement::WithItsWrite
        } else if KEY_PLACED_TESSELLATIONS.contains(&tessellation) {
            Placement::Partition(self.partitions.map.read().unwrap().partition_of(tessellation, id))
        } else if self.is_system_tessellation(tessellation) {
            Placement::Partition(0)
        } else {
            Placement::Partition(self.partitions.map.read().unwrap().partition_of(tessellation, id))
        }
    }

    /// The partition map this hex routes by.
    pub fn partition_map(&self) -> PartitionMap {
        self.partitions.map.read().unwrap().clone()
    }

    /// Stored map versions that failed validation, for `GET /status/partitions`.
    pub fn rejected_partition_maps(&self) -> Vec<String> {
        self.partitions.rejected.lock().unwrap().clone()
    }

    /// True when this hex sends partition epochs on forwarded requests:
    /// `partitioning.enabled`, and every live hex understands them.
    pub async fn sends_partition_epochs(&self) -> bool {
        if !self.config.partitioning.enabled {
            return false;
        }
        let peers = self.peers.lock().await;
        // A hex on this hex's own version runs this code (before the version number reaches FIRST_VERSION, in development).
        all_understand_epochs(peers.iter().filter(|p| p.status == "active" && p.hex.version != self.version).map(|p| p.hex.version.as_str()))
    }

    /// Reads the newest map version if `_partitions` changed since the last look.
    /// Cheap when nothing changed; called at startup and by the configuration task.
    /// The epoch never goes back: a version older than the one in use is ignored.
    /// Commits a new partition map (epoch + 1), on the Overseer of partition 0. A map that
    /// keeps every slice with its partition (only hexes change, or a partition with no
    /// slices is added or removed) is always accepted. One that gives slices to other
    /// partitions only while the lattice holds no user documents: a slice that changed
    /// partitions would leave its documents behind (moves are stage 4's next step).
    /// Every hex must understand partitions first.
    pub async fn set_partition_map(&self, partitions: Vec<Partition>) -> Result<PartitionMap> {
        self.commit_partition_map(partitions, None).await
    }

    /// The flip of a slice move (see `engine::moves`): the next map gives `slice` to
    /// partition `to`; nothing else changes. Done already when the map has it there.
    pub(crate) async fn flip_slice(&self, slice: u32, from: u32, to: u32) -> Result<PartitionMap> {
        let current = self.partition_map();
        match current.partition_of_slice(slice) {
            owner if owner == to => return Ok(current),
            owner if owner != from => bail!("Slice {} is partition {}'s, not {}'s.", slice, owner, from),
            _ => {}
        }
        let mut partitions = current.partitions.clone();
        for p in &mut partitions {
            if p.id == from {
                p.slices &= !(1u64 << slice);
            } else if p.id == to {
                p.slices |= 1u64 << slice;
            }
        }
        self.commit_partition_map(partitions, Some((slice, from, to))).await
    }

    /// Commits the next map; `moving` is the one slice a move gives to another partition.
    async fn commit_partition_map(&self, partitions: Vec<Partition>, moving: Option<(u32, u32, u32)>) -> Result<PartitionMap> {
        use std::sync::atomic::Ordering;
        self.ensure_writable()?;
        if self.my_partition() != Some(0) {
            bail!(crate::engine::EngineError::Invalid("The partition map is changed on the Overseer of partition 0.".into()));
        }
        if !self.config.partitioning.enabled {
            bail!(crate::engine::EngineError::Invalid("Partitioning is off (partitioning.enabled on every hex turns it on).".into()));
        }
        if !self.all_understand_partitions().await {
            bail!(crate::engine::EngineError::Conflict(format!("Every hex must run HexDB {} or later before the partition map can change.", STAGE_2_VERSION)));
        }
        let _layout = self.partitions.layout.lock().await;
        // A flip is a crossing step: it follows the destination's copy (see `engine::cuts`).
        let _crossing = match moving {
            Some(_) => Some(self.cuts.crossing().await),
            None => None,
        };
        let current = self.partition_map();
        let mut generations = current.generations.clone();
        if let Some((slice, _, _)) = moving {
            *generations.entry(slice).or_default() += 1;
        }
        let next = PartitionMap { generations, epoch: current.epoch + 1, partitions };
        next.validate().map_err(|e| crate::engine::EngineError::Invalid(format!("{:#}", e)))?;
        if self.partitions.changing.swap(true, Ordering::AcqRel) {
            bail!(crate::engine::EngineError::Conflict("Another partition map change is in progress.".into()));
        }
        let result = async {
            // A barrier: a user write that passed the check before the flag was set has
            // finished (it held the lock); every later one is refused until the map is in.
            self.commit_barrier().await;
            // On a split lattice this hex counts only its own partition's documents, so the
            // empty check can't vouch for the others: only the groups' members may change.
            let moved_as_planned = moving.is_some_and(|(slice, from, to)| {
                (0..SLICES).all(|s| {
                    let (before, after) = (current.partition_of_slice(s), next.partition_of_slice(s));
                    if s == slice {
                        before == from && after == to
                    } else {
                        before == after
                    }
                })
            });
            if same_owners(&current, &next) || moved_as_planned {
                // Nothing moves but the slice a move copied and fenced.
            } else if !current.is_single() {
                bail!(crate::engine::EngineError::Conflict(
                    "This lattice is already split: its partitions keep their slices until slices can move between partitions; only their hexes can change, and partitions with no slices be added or removed.".into()
                ));
            } else if next.partitions.len() > 1 {
                for (name, _) in self.tessellation_details() {
                    if !self.is_system_tessellation(&name) && self.count_documents(&name).await? > 0 {
                        bail!(crate::engine::EngineError::Conflict(format!(
                            "The lattice holds documents (in '{}'): until partitions can move data (a later 2.x stage), a lattice is split only while it's empty.",
                            name
                        )));
                    }
                }
            }
            self.ensure_system_tessellation(PARTITIONS_TESSELLATION)?;
            self.put_system_document(PARTITIONS_TESSELLATION, ulid::Ulid::generate(), next.to_document(), None).await?;
            Ok(())
        }
        .await;
        // The new map is in use before writes are let through again.
        if result.is_ok() {
            self.refresh_partition_map().await;
        }
        self.partitions.changing.store(false, Ordering::Release);
        result?;
        Ok(self.partition_map())
    }

    /// Forms a new partition of waiting hexes (stage 4), on the Overseer of partition 0:
    /// the next map adds a partition with those hexes and no slices, which slices then move
    /// to. On a one-partition lattice the map first lists partition 0's hexes: every hex
    /// discovery knows that isn't waiting. Returns the new partition's ID and the map.
    pub async fn form_partition(&self, hexes: Vec<String>) -> Result<(u32, PartitionMap)> {
        let invalid = |m: String| anyhow::Error::new(crate::engine::EngineError::Invalid(m));
        if hexes.is_empty() {
            return Err(invalid("Pick the hexes to form the partition of.".into()));
        }
        let candidates = self.partition_candidates().await;
        for id in &hexes {
            let Some(hex) = candidates.iter().find(|h| &h.id == id) else {
                return Err(invalid(format!("Hex {} isn't waiting to form a partition: it's placed already, or not active.", id)));
            };
            // It must hold nothing: documents left from its time as a replica would be served
            // by its partition next to their owner's.
            if !hex.replication_source.is_empty() {
                return Err(invalid(format!("Hex '{}' holds data from an earlier time in the lattice; start it again with an empty data folder.", hex.name)));
            }
        }
        let current = self.partition_map();
        let mut partitions = current.partitions.clone();
        if current.is_single() && partitions[0].hexes.is_empty() {
            let me = self.id.to_string();
            let mut zero: Vec<String> = self.peers.lock().await.iter().map(|m| m.hex.id.clone()).filter(|id| !candidates.iter().any(|c| &c.id == id)).collect();
            if !candidates.iter().any(|c| c.id == me) {
                zero.push(me);
            }
            zero.sort();
            zero.dedup();
            partitions[0].hexes = zero;
        }
        let id = partitions.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        partitions.push(Partition { id, slices: 0, hexes });
        let map = self.set_partition_map(partitions).await?;
        Ok((id, map))
    }

    /// Hexes that could form a new partition (stage 4), sorted by label then name: on a split
    /// lattice, active hexes the map doesn't place (they hold nothing and aren't elected); on
    /// a one-partition lattice, hexes started with `partitioning.join_as` (replicas until then).
    pub async fn partition_candidates(&self) -> Vec<crate::network::discovery::PeerHex> {
        let map = self.partition_map();
        let mut hexes: Vec<crate::network::discovery::PeerHex> = self.peers.lock().await.iter().filter(|p| p.status == "active").map(|p| p.hex.clone()).collect();
        if let Some(me) = self.identity_cache.read().unwrap().clone() {
            if !hexes.iter().any(|h| h.id == me.id) {
                hexes.push(me);
            }
        }
        hexes.retain(|h| if map.is_single() { !h.join_as.is_empty() } else { map.partition_of_hex(&h.id).is_none() });
        hexes.sort_by(|a, b| (a.join_as.as_str(), a.name.as_str()).cmp(&(b.join_as.as_str(), b.name.as_str())));
        hexes
    }

    /// On partition 0's Overseer: tell administrators (email, and the audit trail the
    /// dashboard reads) about hexes that became candidates to form a partition. A hex is told
    /// about once, after it's been seen in two rounds in a row (`seen`: the previous round's),
    /// and remembered in this hex's data folder.
    pub async fn notice_partition_candidates(&self, seen: &mut std::collections::HashSet<String>) -> Result<()> {
        if !self.config.partitioning.enabled || !self.leads_partition_zero() {
            seen.clear();
            return Ok(());
        }
        let candidates = self.partition_candidates().await;
        let path = self.config.storage_dir().join(CANDIDATES_NOTIFIED);
        let mut told: std::collections::BTreeSet<String> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let new: Vec<_> = candidates.iter().filter(|h| seen.contains(&h.id) && !told.contains(&h.id)).collect();
        *seen = candidates.iter().map(|h| h.id.clone()).collect();
        if new.is_empty() {
            return Ok(());
        }
        let list = new.iter().map(|h| format!("- {} ({}{}), HexDB {}", h.name, if h.join_as.is_empty() { "no label".to_string() } else { format!("label \"{}\"", h.join_as) }, if h.region.is_empty() { String::new() } else { format!(", {}", h.region) }, h.version)).collect::<Vec<_>>().join("
");
        let text = format!(
            "{} hex(es) joined lattice {} and can form a new partition:
{}

They hold no data of their own until a partition is formed. To form one, open the Partitions page of the admin UI, pick the hexes (three, so the partition can fail over by itself) and press Form partition; slices then move to it while the lattice keeps running.",
            new.len(),
            self.config.network.lattice_name,
            list
        );
        info!("🧩 {} hex(es) can form a new partition; administrators are told.", new.len());
        self.audit("system", "partition.candidates", &self.name, serde_json::json!({ "hexes": new.iter().map(|h| serde_json::json!({ "id": h.id, "name": h.name, "join_as": h.join_as })).collect::<Vec<_>>() })).await;
        if let Err(e) = self.email_administrators("Hexes are waiting to form a partition", &text).await {
            warn!("⚠️ Couldn't email administrators about hexes waiting to form a partition: {:#}", e);
        }
        told.extend(new.iter().map(|h| h.id.clone()));
        std::fs::write(&path, serde_json::to_vec(&told)?)?;
        Ok(())
    }

    /// True when every active hex runs a version with partition groups (stage 2).
    async fn all_understand_partitions(&self) -> bool {
        let peers = self.peers.lock().await;
        // A hex on this hex's own version runs this code (before the version number reaches STAGE_2_VERSION, in development).
        peers.iter().filter(|p| p.status == "active" && p.hex.version != self.version).all(|p| !crate::updates::is_newer(STAGE_2_VERSION, &p.hex.version))
    }

    pub async fn refresh_partition_map(&self) {
        if !self.tessellation_exists(PARTITIONS_TESSELLATION) {
            return;
        }
        let generation = self.tessellation_generation(PARTITIONS_TESSELLATION);
        if *self.partitions.seen.lock().unwrap() == Some(generation) {
            return;
        }
        // Every version, page by page: the newest can be anywhere in ID order.
        let mut versions = Vec::new();
        let mut after = None;
        loop {
            let query = DocumentQuery { filter: Filter::all(), sort: Vec::new(), offset: 0, limit: 10_000, after, with_total: false };
            let page = match self.query_documents(PARTITIONS_TESSELLATION, &query).await {
                Ok(page) => page,
                Err(e) => {
                    warn!("⚠️ Couldn't read the partition map: {:#}", e);
                    return;
                }
            };
            versions.extend(page.documents.iter().map(|d| d.data_json()));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        *self.partitions.seen.lock().unwrap() = Some(generation);
        let (newest, errors) = PartitionMap::newest(versions);
        for e in &errors {
            warn!("⚠️ Ignoring an invalid partition map version: {}", e);
        }
        *self.partitions.rejected.lock().unwrap() = errors;
        let mut map = self.partitions.map.write().unwrap();
        if newest.epoch > map.epoch {
            info!("🗺️ Partition map epoch {} ({} partition{}).", newest.epoch, newest.partitions.len(), if newest.partitions.len() == 1 { "" } else { "s" });
            let moved = !same_owners(&map, &newest);
            *map = newest;
            drop(map);
            // Slices changed partitions: counts and statistics cover what reads show now.
            if moved {
                self.forget_counts();
            }
        }
    }
}

/// True when every given hex version understands partition epochs, so it's safe to send them.
pub fn all_understand_epochs<'a>(versions: impl IntoIterator<Item = &'a str>) -> bool {
    versions.into_iter().all(|v| !crate::updates::is_newer(FIRST_VERSION, v))
}

/// True when every slice has the same owner in both maps (hexes, and partitions with no
/// slices, may differ).
pub(crate) fn same_owners(a: &PartitionMap, b: &PartitionMap) -> bool {
    (0..SLICES).all(|s| a.partition_of_slice(s) == b.partition_of_slice(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_unique_index_that_cant_reach_a_partition_is_left_nowhere() {
        let (engine, _dir) = crate::engine::test_engine().await;
        engine.create_tessellation("orders", "user").unwrap();
        let unique = |name: &str| crate::IndexDef { name: name.into(), fields: vec![name.into()], unique: true, ..Default::default() };
        engine.create_index("orders", unique("n")).await.unwrap();
        let low: SliceMask = (1u64 << 32) - 1;
        engine.set_partition_map_for_test(PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: low, hexes: vec![] }, Partition { id: 1, slices: !low, hexes: vec!["b".into()] }] });
        // Partition 1 has no Overseer here: the build is refused and nothing stays behind.
        let err = engine.create_index("orders", unique("m")).await.unwrap_err();
        assert!(matches!(err.downcast_ref::<crate::engine::EngineError>(), Some(crate::engine::EngineError::PartitionUnavailable(_))), "{:#}", err);
        assert!(!engine.list_indexes("orders").iter().any(|i| i.def.name == "m"));
        engine.create_index("orders", crate::IndexDef { name: "k".into(), fields: vec!["k".into()], ..Default::default() }).await.unwrap();
    }

    /// Stage 4: documents of slices another partition owns (a slice being copied here, or
    /// moved away and not yet released) are left out of every read, count included.
    #[tokio::test]
    async fn reads_leave_out_documents_of_slices_another_partition_owns() {
        let (engine, _dir) = crate::engine::test_engine().await;
        let mut ids = Vec::new();
        for n in 0..40 {
            ids.push(engine.insert_json("orders", json!({ "n": n }), None).await.unwrap().id);
        }
        assert_eq!(engine.count_documents("orders").await.unwrap(), 40);
        let low: SliceMask = (1u64 << 32) - 1;
        engine.set_partition_map_for_test(PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: low, hexes: vec![engine.id.to_string()] }, Partition { id: 1, slices: !low, hexes: vec!["b".into()] }] });
        engine.forget_counts();
        let (mine, theirs): (Vec<ulid::Ulid>, Vec<ulid::Ulid>) = ids.iter().partition(|id| crate::slicing::slice_of("orders", **id) < 32);
        assert!(!mine.is_empty() && !theirs.is_empty());
        assert_eq!(engine.count_documents("orders").await.unwrap(), mine.len());
        assert!(engine.get_document("orders", &theirs[0].to_string()).await.unwrap().is_none());
        assert!(engine.get_document("orders", &mine[0].to_string()).await.unwrap().is_some());
        let listed = engine.list_documents("orders", None, 100).await.unwrap();
        assert_eq!(listed.documents.len(), mine.len());
        let query = crate::engine::DocumentQuery { filter: crate::filter::Filter::parse(&json!({ "n": { "$gte": 0 } })).unwrap(), limit: 100, with_total: true, ..Default::default() };
        let page = engine.query_documents("orders", &query).await.unwrap();
        assert_eq!((page.documents.len(), page.total), (mine.len(), Some(mine.len())));
        // Replicas still copy everything this hex holds.
        assert_eq!(engine.visible_ids("orders").await.len(), 40);
    }

    #[test]
    fn a_split_lattice_keeps_each_slices_owner() {
        let low: SliceMask = (1u64 << 32) - 1;
        let map = |parts: &[(u32, SliceMask, &str)]| PartitionMap { generations: Default::default(), epoch: 1, partitions: parts.iter().map(|(id, s, h)| Partition { id: *id, slices: *s, hexes: vec![h.to_string()] }).collect() };
        let split = map(&[(0, low, "a"), (1, !low, "b")]);
        assert!(same_owners(&split, &map(&[(1, !low, "c"), (0, low, "a")])), "new members, same slices, any order");
        assert!(!same_owners(&split, &map(&[(0, !low, "a"), (1, low, "b")])), "slices swapped");
        assert!(!same_owners(&split, &map(&[(0, ALL_SLICES, "a")])), "merged back");
        let half: SliceMask = (1u64 << 16) - 1;
        assert!(!same_owners(&split, &map(&[(0, half, "a"), (1, !low, "b"), (2, low & !half, "c")])), "a new partition takes slices");
        // Stage 4: a partition formed with no slices moves nothing (but needs hexes).
        let formed = map(&[(0, low, "a"), (1, !low, "b"), (2, 0, "c")]);
        assert!(same_owners(&split, &formed) && formed.validate().is_ok());
        assert!(PartitionMap { generations: Default::default(), epoch: 1, partitions: vec![Partition { id: 0, slices: ALL_SLICES, hexes: vec![] }, Partition { id: 1, slices: 0, hexes: vec![] }] }.validate().is_err());
    }

    #[tokio::test]
    async fn system_tessellations_are_never_placed_by_hash() {
        let (engine, _dir) = crate::engine::test_engine().await;
        let low: SliceMask = (1u64 << 32) - 1;
        *engine.partitions.map.write().unwrap() = PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: low, hexes: vec![] }, Partition { id: 1, slices: !low, hexes: vec!["b".into()] }] };
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let id = ulid::Ulid::generate();
            // users and roles have no '_' prefix, but they're lattice-wide system tessellations.
            for system in ["users", "roles", "_api_keys", "_config", "_partitions"] {
                assert_eq!(engine.placement(system, id), Placement::Partition(0), "{}", system);
            }
            for local in PARTITION_LOCAL_TESSELLATIONS {
                assert_eq!(engine.placement(local, id), Placement::WithItsWrite, "{}", local);
            }
            if let Placement::Partition(p) = engine.placement("orders", id) {
                seen.insert(p);
            }
        }
        assert_eq!(seen.len(), 2, "user documents spread over both partitions");
        // This hex isn't in the map: it owns nothing. Placed in partition 1, it owns that mask.
        assert_eq!(engine.owned_slices(), 0);
        engine.partitions.map.write().unwrap().partitions[1].hexes.push(engine.id.to_string());
        assert_eq!(engine.owned_slices(), !low);
        *engine.partitions.map.write().unwrap() = PartitionMap::default();
        assert_eq!(engine.owned_slices(), ALL_SLICES);
    }

    #[test]
    fn the_implicit_map_puts_everything_in_partition_zero() {
        let map = PartitionMap::default();
        map.validate().unwrap();
        assert!(map.is_single());
        assert_eq!(map.epoch, 1);
        for _ in 0..100 {
            assert_eq!(map.partition_of("orders", ulid::Ulid::generate()), 0);
        }
        assert_eq!(map.partition_of_hex("any-hex"), Some(0));
    }

    #[test]
    fn routing_follows_the_slice() {
        let low: SliceMask = (1u64 << 32) - 1;
        let map = PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: low, hexes: vec!["a".into()] }, Partition { id: 1, slices: !low, hexes: vec!["b".into()] }] };
        map.validate().unwrap();
        for _ in 0..200 {
            let id = ulid::Ulid::generate();
            let slice = crate::slicing::slice_of("orders", id);
            assert_eq!(map.partition_of("orders", id), u32::from(slice >= 32));
        }
        assert_eq!(map.partition_of_hex("b"), Some(1));
        assert_eq!(map.partition_of_hex("c"), None);
    }

    #[test]
    fn invalid_maps_are_refused() {
        let half: SliceMask = (1u64 << 32) - 1;
        let gap = PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: half, hexes: vec![] }] };
        assert!(gap.validate().unwrap_err().to_string().contains("belong to no partition"));
        let overlap = PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: ALL_SLICES, hexes: vec![] }, Partition { id: 1, slices: 1, hexes: vec![] }] };
        assert!(overlap.validate().unwrap_err().to_string().contains("more than one partition"));
        let no_zero = PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 1, slices: ALL_SLICES, hexes: vec![] }] };
        assert!(no_zero.validate().is_err());
        let shared_hex = PartitionMap { generations: Default::default(), epoch: 2, partitions: vec![Partition { id: 0, slices: half, hexes: vec!["a".into()] }, Partition { id: 1, slices: !half, hexes: vec!["a".into()] }] };
        assert!(shared_hex.validate().unwrap_err().to_string().contains("more than one partition"));
        assert!(PartitionMap { generations: Default::default(), epoch: 0, ..PartitionMap::default() }.validate().is_err());
    }

    #[test]
    fn the_newest_valid_version_wins() {
        let (map, errors) = PartitionMap::newest(Vec::new());
        assert_eq!(map, PartitionMap::default());
        assert!(errors.is_empty());
        let v2 = json!({ "epoch": 2, "partitions": [{ "id": 0, "slices": u64::MAX }] });
        let broken = json!({ "epoch": 9, "partitions": [{ "id": 0, "slices": 1 }] });
        let (map, errors) = PartitionMap::newest(vec![PartitionMap::default().to_document(), broken, v2.clone()]);
        assert_eq!(map.epoch, 2);
        assert_eq!(errors.len(), 1);

        // Two different versions at one epoch: that epoch is refused, the one below applies.
        let v3a = json!({ "epoch": 3, "partitions": [{ "id": 0, "slices": u64::MAX }] });
        let v3b = json!({ "epoch": 3, "partitions": [{ "id": 0, "slices": u64::MAX, "hexes": ["h1"] }] });
        let (map, errors) = PartitionMap::newest(vec![v2.clone(), v3a.clone(), v3b]);
        assert_eq!(map.epoch, 2);
        assert!(errors.iter().any(|e| e.contains("epoch 3")), "{:?}", errors);
        // The same version stored twice is no conflict.
        let (map, errors) = PartitionMap::newest(vec![v2, v3a.clone(), v3a]);
        assert_eq!((map.epoch, errors.len()), (3, 0));
    }

    #[test]
    fn epochs_are_sent_only_when_every_hex_understands_them() {
        assert!(all_understand_epochs(["2.6.0", "2.6.1", "3.0.0"]));
        assert!(!all_understand_epochs(["2.6.0", "2.5.9"]));
        assert!(all_understand_epochs(std::iter::empty()));
    }
}
