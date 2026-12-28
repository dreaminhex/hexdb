// HexDB Core Engine: replica support
//
// The Overseer side serves consistent snapshots (documents with their
// versions), tracks how far each replica has applied its changes (a replica's
// poll for changes after N acknowledges everything up to N), and can hold a
// write until `replication.min_acks` replicas have it. The replica side
// applies the Overseer's writes, bypassing the write guard, together with its
// replication cursor in one atomic batch so a crash can never leave the data
// and the cursor out of step.

use super::{writes::BatchItem, EngineError, HexDBEngine};
use crate::{
    catalog::Catalog,
    document::{Document, FieldValue},
    hex::DocKey,
    wal::WalOp,
};
use anyhow::Result;
use std::collections::HashMap;
use ulid::Ulid;

/// System tessellation holding this hex's replication cursor. Never replicated.
pub const REPLICATION_TESSELLATION: &str = "_replication";

/// A replica's reported position.
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub applied_seq: u64,
    pub seen: std::time::Instant,
    /// How far the replica holds the content of the files it applied (see
    /// `files::content`); none from a replica that doesn't report it.
    pub content_seq: Option<u64>,
}

/// Replicas that haven't polled for this long don't count as acknowledging.
const PROGRESS_STALE: std::time::Duration = std::time::Duration::from_secs(30);

tokio::task_local! {
    /// Set while bootstrapping (default roles, the first admin): those writes
    /// happen before any replica can exist, so they don't wait for acks.
    pub static SKIP_ACKS: bool;
}

/// Writes to these tessellations never wait for replica acknowledgements
/// (bookkeeping that a request shouldn't stall on, and what never replicates).
const NO_ACK_TESSELLATIONS: &[&str] = &[
    crate::audit::AUDIT_TESSELLATION,
    crate::auth::THROTTLE_TESSELLATION,
    REPLICATION_TESSELLATION,
    crate::plugins::PLUGIN_CURSORS_TESSELLATION,
    super::files::QUARANTINE_TESSELLATION,
    // A lost cut only makes restores less precise.
    super::cuts::CUTS_TESSELLATION,
];

/// Tessellations that stay on the hex that wrote them and never replicate: the
/// replication cursor, and quarantined files (kept where they were scanned).
pub const LOCAL_ONLY_TESSELLATIONS: &[&str] = &[REPLICATION_TESSELLATION, super::files::QUARANTINE_TESSELLATION];

/// Whether `name` stays on its hex (see `LOCAL_ONLY_TESSELLATIONS`).
pub fn is_local_only(name: &str) -> bool {
    LOCAL_ONLY_TESSELLATIONS.contains(&name)
}

/// Fixed document ID of the cursor.
fn cursor_id() -> Ulid {
    Ulid::from(1u128)
}

/// Fixed document ID of the continuation (see `crate::replication::Continuation`).
fn continuation_id() -> Ulid {
    Ulid::from(2u128)
}

/// The cursor of the system stream from partition 0 (hexes outside it; see
/// `crate::system_follower`), kept apart from the main replication cursor.
fn system_cursor_id() -> Ulid {
    Ulid::from(3u128)
}

/// One write received from the Overseer.
#[derive(Debug, Clone)]
pub enum ReplicaWrite {
    Put(Document),
    Delete { tessellation: String, id: Ulid },
}

impl ReplicaWrite {
    fn key(&self) -> DocKey {
        match self {
            ReplicaWrite::Put(doc) => DocKey::new(&doc.tessellation, doc.id),
            ReplicaWrite::Delete { tessellation, id } => DocKey::new(tessellation, *id),
        }
    }
}

/// How far this replica has applied the Overseer's changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaCursor {
    /// The Overseer's hex ID (a new ID means a new Overseer or a restart: resync).
    pub source_id: String,
    /// Number of changes of leading history in this partition. Zero for legacy cursors.
    pub history_generation: u64,
    /// The Overseer sequence number applied up to.
    pub applied_seq: u64,
    /// The slices this hex keeps (see `crate::slicing`).
    pub held_slices: crate::slicing::SliceMask,
}

fn kind_for(name: &str) -> &'static str {
    if name.starts_with('_') {
        "system"
    } else {
        Catalog::default_kind(name)
    }
}

impl HexDBEngine {
    pub fn history_generation(&self) -> u64 {
        self.replication.lock().unwrap().history_generation
    }

    /// The ID of this data directory's change history (see `Catalog::history_id`).
    pub fn history_id(&self) -> String {
        self.history_id.clone()
    }

    /// Note that replica `hex` has applied everything up to `applied_seq`.
    pub fn record_replica_progress(&self, hex: &str, applied_seq: u64) {
        if hex.is_empty() || hex.len() > 64 {
            return;
        }
        let mut progress = self.replica_progress.lock().unwrap();
        if progress.len() > 1000 && !progress.contains_key(hex) {
            progress.retain(|_, p| p.seen.elapsed() < PROGRESS_STALE);
        }
        let content_seq = progress.get(hex).and_then(|p| p.content_seq);
        progress.insert(hex.to_string(), Progress { applied_seq, seen: std::time::Instant::now(), content_seq });
        drop(progress);
        self.progress_notify.notify_waiters();
    }

    /// A replica's position, if it has polled recently.
    pub fn replica_applied(&self, hex: &str) -> Option<u64> {
        self.replica_progress.lock().unwrap().get(hex).filter(|p| p.seen.elapsed() < PROGRESS_STALE).map(|p| p.applied_seq)
    }

    /// Replicas that polled for changes within `within`: they follow this hex now,
    /// whether or not discovery has listed them yet.
    pub fn polling_replicas(&self, within: std::time::Duration) -> Vec<String> {
        self.replica_progress.lock().unwrap().iter().filter(|(_, p)| p.seen.elapsed() < within).map(|(id, _)| id.clone()).collect()
    }

    /// When the first change after `after` was committed: a replica at `after`
    /// is behind by that change's age. None when nothing is published after it.
    pub async fn change_time_after(&self, after: u64) -> Option<crate::clock::UtcTime> {
        if after >= self.changes.published_seq() {
            return None;
        }
        self.changes_after(after, 1).await.ok()?.first().map(|c| c.timestamp)
    }

    /// Replicas (polled recently) that have applied `seq`, and with `content`,
    /// hold the content of the files it brought too (see `files::content`).
    fn acks_for(&self, seq: u64, content: bool) -> usize {
        self.replica_progress
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.seen.elapsed() < PROGRESS_STALE && p.applied_seq >= seq && (!content || p.content_seq.is_none_or(|c| c >= seq)))
            .count()
    }

    /// With `replication.min_acks`, wait until that many replicas have applied
    /// `seq`. The write is already committed either way.
    pub(crate) async fn wait_for_acks(&self, seq: u64, tessellations: &[&str]) -> anyhow::Result<()> {
        let live = self.live();
        let wanted = live.min_acks;
        if wanted == 0 || tessellations.iter().all(|t| NO_ACK_TESSELLATIONS.contains(t)) || SKIP_ACKS.try_with(|skip| *skip).unwrap_or(false) {
            return Ok(());
        }
        // A write to a files tessellation counts a replica once it has the files' content too.
        let content = tessellations.iter().any(|t| self.holds_files(t));
        let timeout = std::time::Duration::from_millis(live.ack_timeout_ms.max(1));
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register before checking so a report in between isn't missed.
            let notified = self.progress_notify.notified();
            let acks = self.acks_for(seq, content);
            if acks >= wanted {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let acks = self.acks_for(seq, content);
                if acks >= wanted {
                    return Ok(());
                }
                return Err(EngineError::ReplicationTimeout(format!(
                    "The write was saved on the Overseer, but only {} of the {} required replica(s) confirmed it within {} ms. It will still replicate; retrying with the same Idempotency-Key is safe.",
                    acks,
                    wanted,
                    timeout.as_millis()
                ))
                .into());
            }
        }
    }

    /// With `replication.quorum`, fail unless this hex sees enough of the
    /// lattice (itself included) to be sure it isn't cut off from a majority.
    pub(crate) fn check_quorum(&self) -> anyhow::Result<()> {
        let quorum = self.config.replication.quorum;
        if quorum <= 1 {
            return Ok(());
        }
        // The peer list as it is now, or, while another task holds it, as last
        // counted (zero before any count): a busy list is never taken as a quorum.
        let active = match self.peers.try_lock() {
            Ok(peers) => {
                // Within this hex's partition group: each group keeps its own quorum.
                let active = peers.iter().filter(|p| p.status == "active" && self.in_my_group(&p.hex.id)).count();
                self.active_peers_seen.store(active, std::sync::atomic::Ordering::Relaxed);
                active
            }
            Err(_) => self.active_peers_seen.load(std::sync::atomic::Ordering::Relaxed),
        };
        let visible = 1 + active;
        if visible < quorum {
            return Err(EngineError::NoQuorum(format!(
                "This hex sees {} of the {} hexes needed to accept writes (replication.quorum). It may be cut off from the rest of the lattice.",
                visible, quorum
            ))
            .into());
        }
        Ok(())
    }

    /// Documents of a tessellation with their versions, in ID order, for
    /// replication snapshots. Includes system tessellations.
    pub async fn snapshot_page(&self, tess: &str, after: Option<Ulid>, limit: usize, slices: crate::slicing::SliceMask) -> Result<(Vec<(Document, u64)>, Option<Ulid>)> {
        let filtered = slices != crate::slicing::ALL_SLICES && self.is_sliced_tessellation(tess);
        let mut ids: Vec<Ulid> = self
            .versions(tess)
            .await
            .into_iter()
            .filter(|(id, v)| v.visible() && after.is_none_or(|a| *id > a))
            .filter(|(id, _)| !filtered || crate::slicing::holds(slices, crate::slicing::slice_of(tess, *id)))
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        let mut out = Vec::new();
        let mut next = None;
        for id in ids {
            if out.len() == limit {
                next = out.last().map(|(d, _): &(Document, u64)| d.id);
                break;
            }
            let (doc, seq) = self.read_latest(&DocKey::new(tess, id)).await?;
            if let Some(doc) = doc {
                out.push((doc, seq));
            }
        }
        Ok((out, next))
    }

    /// IDs of the visible documents in a tessellation.
    pub(crate) async fn visible_ids(&self, tess: &str) -> Vec<Ulid> {
        self.versions(tess).await.into_iter().filter(|(_, v)| v.visible()).map(|(id, _)| id).collect()
    }

    /// Make sure a tessellation exists locally (replication may create user
    /// and system tessellations alike).
    pub(crate) fn ensure_replicated_tessellation(&self, name: &str) -> Result<()> {
        if self.tessellation_exists(name) {
            return Ok(());
        }
        match kind_for(name) {
            "system" if name.starts_with('_') => self.ensure_system_tessellation(name),
            kind => self.create_tessellation_unchecked(name, kind).map(|_| ()),
        }
    }

    /// Apply writes from partition 0's system stream atomically, with its own cursor.
    /// Unlike [`Self::apply_replicated`], it leaves this hex's replication position,
    /// continuation and content tracking alone: those follow its own group's Overseer.
    pub(crate) async fn apply_system_replicated(&self, writes: Vec<ReplicaWrite>, cursor: Option<&ReplicaCursor>) -> Result<()> {
        let mut last: HashMap<DocKey, usize> = HashMap::new();
        for (i, w) in writes.iter().enumerate() {
            last.insert(w.key(), i);
        }
        let mut items = Vec::with_capacity(last.len() + 1);
        for (i, w) in writes.into_iter().enumerate() {
            let key = w.key();
            if last.get(&key) != Some(&i) {
                continue;
            }
            self.ensure_replicated_tessellation(&key.tessellation)?;
            let op = match w {
                ReplicaWrite::Put(doc) => WalOp::Put(doc),
                ReplicaWrite::Delete { tessellation, id } => WalOp::Delete { tessellation, id },
            };
            items.push(BatchItem { key, op, expected_seq: None });
        }
        if let Some(cursor) = cursor {
            self.ensure_system_tessellation(REPLICATION_TESSELLATION)?;
            let mut data = crate::document::CompactFields::new();
            data.insert("source_id".into(), FieldValue::String(cursor.source_id.clone()));
            data.insert("applied_seq".into(), FieldValue::Integer(cursor.applied_seq as i64));
            data.insert("held_slices".into(), FieldValue::Integer(0));
            let doc = Document { id: system_cursor_id(), tessellation: REPLICATION_TESSELLATION.into(), data, ttl: None };
            items.push(BatchItem { key: DocKey::new(REPLICATION_TESSELLATION, doc.id), op: WalOp::Put(doc), expected_seq: None });
        }
        self.commit_replicated(items).await?;
        Ok(())
    }

    /// The saved cursor of the system stream from partition 0, if any.
    pub(crate) async fn load_system_cursor(&self) -> Option<ReplicaCursor> {
        if !self.tessellation_exists(REPLICATION_TESSELLATION) {
            return None;
        }
        let (doc, _) = self.read_latest(&DocKey::new(REPLICATION_TESSELLATION, system_cursor_id())).await.ok()?;
        let data = doc?.data_json();
        Some(ReplicaCursor { source_id: data.get("source_id")?.as_str()?.to_string(), history_generation: 0, applied_seq: data.get("applied_seq")?.as_u64()?, held_slices: 0 })
    }

    /// Apply writes from the Overseer atomically, with the new cursor.
    pub(crate) async fn apply_replicated(&self, writes: Vec<ReplicaWrite>, cursor: Option<&ReplicaCursor>) -> Result<()> {
        // A document changed several times in one batch: keep its last write.
        let mut last: HashMap<DocKey, usize> = HashMap::new();
        for (i, w) in writes.iter().enumerate() {
            last.insert(w.key(), i);
        }
        let mut items = Vec::with_capacity(last.len() + 1);
        let mut manifests = Vec::new();
        let mut thumbnails = Vec::new();
        for (i, w) in writes.into_iter().enumerate() {
            let key = w.key();
            if last.get(&key) != Some(&i) {
                continue;
            }
            self.ensure_replicated_tessellation(&key.tessellation)?;
            let op = match w {
                ReplicaWrite::Put(doc) => {
                    if self.holds_files(&doc.tessellation) {
                        manifests.extend(super::files::manifests_of_doc(&doc));
                        thumbnails.extend(super::files::thumbnail_of_doc(&doc));
                    }
                    WalOp::Put(doc)
                }
                ReplicaWrite::Delete { tessellation, id } => WalOp::Delete { tessellation, id },
            };
            items.push(BatchItem { key, op, expected_seq: None });
        }
        if let Some(cursor) = cursor {
            self.ensure_system_tessellation(REPLICATION_TESSELLATION)?;
            let mut data = crate::document::CompactFields::new();
            data.insert("source_id".into(), FieldValue::String(cursor.source_id.clone()));
            data.insert("applied_seq".into(), FieldValue::Integer(cursor.applied_seq as i64));
            data.insert("held_slices".into(), FieldValue::Integer(cursor.held_slices as i64));
            data.insert("history_generation".into(), FieldValue::Integer(cursor.history_generation as i64));
            let doc = Document { id: cursor_id(), tessellation: REPLICATION_TESSELLATION.into(), data, ttl: None };
            items.push(BatchItem { key: DocKey::new(REPLICATION_TESSELLATION, doc.id), op: WalOp::Put(doc), expected_seq: None });
        }
        self.commit_replicated(items).await?;
        if let Some(cursor) = cursor {
            // Taken right after the commit, so the pair always matches the data.
            let mut position = self.replica_position.lock().unwrap();
            let whole = cursor.held_slices & self.owned_slices() == self.owned_slices();
            *position = Some(crate::replication::Continuation::advanced(
                position.take(),
                &cursor.source_id,
                cursor.applied_seq,
                self.changes.published_seq(),
                whole,
            ));
        }
        // Fetch the content of the files that arrived; until it's here, the
        // content position stays before this batch.
        if let Some(cursor) = cursor {
            // A voter must advertise the generation of the data it actually applied,
            // never one it merely saw in discovery or on an unfinished snapshot.
            if !self.is_writable() {
                let mut status = self.replication.lock().unwrap();
                status.history = Some(cursor.source_id.clone());
                status.history_generation = cursor.history_generation;
                status.applied_seq = cursor.applied_seq;
                status.slices_held = cursor.held_slices;
            }
            self.track_content(&cursor.source_id, cursor.applied_seq, &manifests);
        }
        for manifest in manifests {
            self.queue_chunk_sync(manifest);
        }
        // Thumbnails too, though the content position doesn't wait for them (they can be made
        // again): left to be fetched when viewed, they'd be lost with the hex that made them.
        for chunk in thumbnails {
            self.queue_thumbnail_sync(chunk);
        }
        Ok(())
    }

    /// At startup: what the saved cursor says about this hex's data (its
    /// slices, history and position), for discovery and the status. A hex
    /// that starts as the Overseer with only some slices marks itself as
    /// rebuilding (see `crate::replication`).
    pub async fn restore_replication_state(&self) {
        *self.continuation.write().unwrap() = self.load_continuation().await;
        let own = self.history_id();
        let cursor = self.load_replica_cursor().await;
        // A hex that led its own history (the Overseer since the start, or one
        // promoted since its last cursor) has every write of it: it reports its
        // last one and every slice, so a restart doesn't make it look behind.
        let led = match &cursor {
            Some(c) => c.source_id == own,
            None => self.changes.published_seq() > 0,
        };
        if led {
            let mut status = self.replication.lock().unwrap();
            status.history_generation = cursor.as_ref().map_or(0, |c| c.history_generation);
            status.slices_held = self.owned_slices();
            status.history = Some(own);
            status.applied_seq = self.changes.published_seq();
            return;
        }
        let Some(cursor) = cursor else { return };
        *self.replica_position.lock().unwrap() =
            Some(crate::replication::Continuation::advanced(None, &cursor.source_id, cursor.applied_seq, self.changes.published_seq(), false));
        let writable = self.is_writable();
        let owned = self.owned_slices();
        let mut status = self.replication.lock().unwrap();
        status.slices_held = cursor.held_slices;
        status.history = Some(cursor.source_id.clone());
        status.history_generation = cursor.history_generation;
        status.applied_seq = cursor.applied_seq;
        if writable && cursor.held_slices & owned != owned {
            status.rebuilding = Some("This hex started as the Overseer with only some of the lattice's slices and is collecting the rest; try again shortly.".into());
        }
    }

    /// Record that this hex, promoted to Overseer, continues another history.
    pub(crate) async fn record_continuation(&self, continuation: crate::replication::Continuation) -> Result<()> {
        self.ensure_system_tessellation(REPLICATION_TESSELLATION)?;
        let mut data = crate::document::CompactFields::new();
        data.insert("source_id".into(), FieldValue::String(continuation.source_id.clone()));
        data.insert("seq".into(), FieldValue::Integer(continuation.seq as i64));
        data.insert("local_seq".into(), FieldValue::Integer(continuation.local_seq as i64));
        if !continuation.earlier.is_empty() {
            data.insert("earlier".into(), FieldValue::String(serde_json::to_string(&continuation.earlier)?));
        }
        let doc = Document { id: continuation_id(), tessellation: REPLICATION_TESSELLATION.into(), data, ttl: None };
        self.commit_replicated(vec![BatchItem { key: DocKey::new(REPLICATION_TESSELLATION, doc.id), op: WalOp::Put(doc), expected_seq: None }]).await?;
        *self.continuation.write().unwrap() = Some(continuation);
        Ok(())
    }

    async fn load_continuation(&self) -> Option<crate::replication::Continuation> {
        if !self.tessellation_exists(REPLICATION_TESSELLATION) {
            return None;
        }
        let (doc, _) = self.read_latest(&DocKey::new(REPLICATION_TESSELLATION, continuation_id())).await.ok()?;
        let data = doc?.data_json();
        Some(crate::replication::Continuation {
            source_id: data.get("source_id")?.as_str()?.to_string(),
            seq: data.get("seq")?.as_u64()?,
            local_seq: data.get("local_seq")?.as_u64()?,
            earlier: data.get("earlier").and_then(|e| serde_json::from_str(e.as_str()?).ok()).unwrap_or_default(),
        })
    }

    /// The saved replication cursor, if this hex has been a replica.
    pub(crate) async fn load_replica_cursor(&self) -> Option<ReplicaCursor> {
        if !self.tessellation_exists(REPLICATION_TESSELLATION) {
            return None;
        }
        let (doc, _) = self.read_latest(&DocKey::new(REPLICATION_TESSELLATION, cursor_id())).await.ok()?;
        let data = doc?.data_json();
        Some(ReplicaCursor {
            source_id: data.get("source_id")?.as_str()?.to_string(),
            history_generation: data.get("history_generation").and_then(|v| v.as_u64()).unwrap_or_default(),
            applied_seq: data.get("applied_seq")?.as_u64()?,
            // Saved by 2.1 and later; before that every hex kept everything.
            // 2.1.0 saved it as held_shards.
            held_slices: data.get("held_slices").or_else(|| data.get("held_shards")).and_then(|v| v.as_i64()).map_or(crate::slicing::ALL_SLICES, |v| v as u64),
        })
    }

    /// Drop a tessellation because the Overseer did (or doesn't have it).
    pub(crate) async fn drop_replicated_tessellation(&self, name: &str) -> Result<()> {
        self.delete_tessellation_unchecked(name).await.map(|_| ())
    }

    /// Make this tessellation's indexes match the Overseer's definitions.
    pub(crate) async fn reconcile_indexes(&self, tess: &str, wanted: &[crate::index::IndexDef]) -> Result<()> {
        let have: Vec<crate::index::IndexDef> = self.list_indexes(tess).into_iter().map(|i| i.def).collect();
        for def in have.iter().filter(|d| !wanted.contains(d)) {
            self.drop_index_unchecked(tess, &def.name)?;
        }
        for def in wanted.iter().filter(|d| !have.contains(d)) {
            let created = if self.is_system_tessellation(tess) {
                self.ensure_internal_index(tess, def.clone()).await
            } else {
                self.create_index_unchecked(tess, def.clone()).await.map(|_| ())
            };
            if let Err(e) = created {
                tracing::warn!("⚠️ Couldn't replicate index '{}' on '{}': {:#}", def.name, tess, e);
            }
        }
        Ok(())
    }
}
