// HexDB Core Engine: continuous shipping for point-in-time restore
//
// See design/point-in-time-restore.md. The shipping hex (the Overseer, or each
// partition's Overseer) ships, to an S3-compatible store under
// `<prefix>/history/<history id>/`:
//
//   base/<sequence>/<n>   a backup without its file content, every
//                         `backup.continuous.base_hours`, under opaque names,
//                         then `index.hxe` (sealed): each file's path, object,
//                         length and SHA-256, and when its catalog was taken;
//   packs/vertex-<n>/<p>  each sealed pack file once, and of the open one the
//                         bytes appended since the last pass (`<p>.<offset>`);
//   catalog/<t>-<n>.hxe   the catalog after each change (the catalog journal):
//                         indexes, schemas, kinds and drops aren't in the WAL;
//   wal/<first>.<previous first>.<bytes>.wal
//                         each closed WAL segment, chained to the one before;
//   state.hxe             what has been shipped (sealed with the storage key).
//
// A pass fixes one boundary first: it rotates the WAL (or sees the open segment
// is empty), so every commit up to that moment is in a closed segment. Then it
// ships packs (a chunk is durable before the commit that refers to it, so the
// snapshot taken after the boundary holds every chunk those commits use), the
// catalog journal, the closed segments, and a base if one is due. Only then is
// the boundary the state's `proven_until`: a restore can prove everything up
// to it. Until a segment is in the store it isn't pruned (`keep_unshipped`), and
// packs aren't swept on the shipping hex before they're shipped.

use super::{backup::BackupScope, HexDBEngine};
use crate::catalog::Catalog;
use crate::objstore::{ObjectInfo, ObjectStore, StoreConfig};
use crate::wal;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Associated data of the sealed state, so another object can't stand in for it.
pub const STATE_AAD: &[u8] = b"hexdb-continuous-state";
/// Associated data of a base's sealed index.
pub const BASE_INDEX_AAD: &[u8] = b"hexdb-continuous-base-index";
const STATE_FILE: &str = "state.hxe";
/// A base's sealed index, uploaded last: the base is usable once it's there.
pub const BASE_INDEX: &str = "index.hxe";
/// The local catalog journal, in the data folder, while this hex ships.
pub const JOURNAL_DIR: &str = "catalog-journal";
/// The layout 2.7.1 ships: sealed base indexes, chained segments, the catalog journal.
pub const FORMAT: u32 = 2;
/// How often shipped objects past the retention window are looked for (and after each base).
const PRUNE_EVERY: Duration = Duration::from_secs(15 * 60);

/// Shipping settings from the lattice configuration; None when it's off or incomplete.
#[derive(Debug, Clone)]
pub struct ContinuousConfig {
    pub store: StoreConfig,
    pub prefix: String,
    pub retention_days: u64,
    pub base_hours: u64,
    pub max_lag: Duration,
}

impl ContinuousConfig {
    /// Where it ships: shipping progress belongs to a destination, not just a history.
    fn destination(&self) -> String {
        format!("{}|{}|{}", self.store.endpoint.trim_end_matches('/'), self.store.bucket, self.prefix)
    }
}

/// What a history has shipped (kept in the store, sealed).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ShipState {
    pub history: String,
    /// The layout: 0 for 2.7.0 (plain base names, unchained segments, no catalog journal), `FORMAT` since.
    #[serde(default)]
    pub format: u32,
    /// Segments whose first sequence number is at most this are shipped (or not needed by any base).
    pub segments_through: u64,
    /// The first sequence number of the newest chained segment shipped (0: none yet).
    #[serde(default)]
    pub wal_head: u64,
    /// Every commit up to this moment (epoch milliseconds) is shipped, with its file content and
    /// catalog changes: the latest moment a restore of this history can prove (0: none yet).
    #[serde(default)]
    pub proven_until: i64,
    /// "vertex-<n>/<file>" -> bytes shipped, and whether the pack was sealed when shipped whole.
    pub packs: BTreeMap<String, PackShipped>,
    /// Packs the lattice has since deleted, with when it noticed (epoch milliseconds).
    pub deleted: BTreeMap<String, i64>,
    /// Bases shipped, oldest first.
    pub bases: Vec<Base>,
    /// When a pass last finished (epoch milliseconds).
    pub last_pass: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PackShipped {
    pub len: u64,
    pub sealed: bool,
    /// Offsets of the pieces shipped while the pack was open (their objects are `<file>.<offset>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Base {
    pub sequence: u64,
    pub created: i64,
    /// When the base took its catalog: catalog journal entries from then on apply on top.
    #[serde(default)]
    pub catalog_at: i64,
    /// Shipped with a sealed index (2.7.1); false for a 2.7.0 base (plain names, `backup.json` last).
    #[serde(default)]
    pub indexed: bool,
}

/// A base's sealed index: every file, under an opaque object name.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BaseIndex {
    pub sequence: u64,
    pub created: i64,
    pub catalog_at: i64,
    pub files: Vec<BaseFile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BaseFile {
    /// Where it goes in the restored folder ('/' separators).
    pub path: String,
    /// The object, relative to the base's folder in the store.
    pub object: String,
    pub len: u64,
    /// SHA-256 of the object's bytes, hex.
    pub sha256: String,
}

/// Shipping's state on this hex.
pub struct Runtime {
    /// The destination this state was last shipped to, and the state.
    state: Mutex<Option<(String, ShipState)>>,
    last_rotation: Mutex<Option<Instant>>,
    /// The boundary of the last rotation: every commit up to it is in a closed segment.
    boundary: Mutex<Option<i64>>,
    last_prune: Mutex<Option<Instant>>,
    last_error: Mutex<Option<(i64, String)>>,
    /// Why this hex doesn't ship right now, while shipping is configured.
    waiting: Mutex<Option<String>>,
    /// The first sequence number of the oldest segment not yet in the store (0 until a pass knows).
    unshipped_from: AtomicU64,
    /// Since when passes have been failing, and whether the alert for it went out.
    failing_since: Mutex<Option<i64>>,
    alerted: std::sync::atomic::AtomicBool,
    /// Tie-breaker for catalog journal entries written in the same millisecond.
    journal_counter: AtomicU64,
    /// Set by each pass: this hex ships, so catalog saves are journaled. A flag rather than
    /// a check, since catalog saves run under the catalog's lock. On from the start, so a
    /// change right after a restart isn't missed; the first pass turns it off on a replica.
    journaling: std::sync::atomic::AtomicBool,
    /// Held while a journal entry is written and while journaling stops (which removes the
    /// folder), so an entry is never written into a folder being removed: TODO 7a's 500.
    journal_lock: std::sync::Mutex<()>,
    /// Journaling was off for a while: catalog changes then are only in a new base.
    journal_gap: std::sync::atomic::AtomicBool,
    /// The pass running now: when it started and its step. A first pass with a large base
    /// takes minutes, and the status would otherwise show nothing until it's done.
    pass: Mutex<Option<(i64, &'static str)>>,
}

impl Default for Runtime {
    fn default() -> Self {
        Runtime {
            state: Default::default(),
            last_rotation: Default::default(),
            boundary: Default::default(),
            last_prune: Default::default(),
            last_error: Default::default(),
            waiting: Default::default(),
            unshipped_from: Default::default(),
            failing_since: Default::default(),
            pass: Default::default(),
            alerted: Default::default(),
            journal_counter: Default::default(),
            journaling: std::sync::atomic::AtomicBool::new(true),
            journal_lock: Default::default(),
            journal_gap: Default::default(),
        }
    }
}

/// How long shipping may fail before administrators are alerted.
const ALERT_AFTER_MS: i64 = 10 * 60 * 1000;

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// A shipped segment's object name: its first sequence number, the previous shipped
/// segment's (0: the first of the chain) and its length, so a restore can tell a gap.
pub fn chained_segment_name(first: u64, previous: u64, len: u64) -> String {
    format!("{:020}.{:020}.{}.wal", first, previous, len)
}

/// A shipped segment's (first sequence number, previous first, length) from its object's
/// file name; the previous and length are None for a 2.7.0 name (`<first>.wal`).
pub fn parse_segment_name(file: &str) -> Option<(u64, Option<(u64, u64)>)> {
    let stem = file.strip_suffix(".wal")?;
    let mut parts = stem.split('.');
    let first = parts.next()?.parse().ok()?;
    match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => Some((first, None)),
        (Some(previous), Some(len), None) => Some((first, Some((previous.parse().ok()?, len.parse().ok()?)))),
        _ => None,
    }
}

/// A catalog journal entry's name: when the change was saved, then a counter.
fn journal_name(at: i64, n: u64) -> String {
    format!("{:013}-{:010}.hxe", at.max(0), n % 10_000_000_000)
}

/// When a catalog journal entry was saved, from its name.
pub fn parse_journal_name(name: &str) -> Option<i64> {
    let (at, rest) = name.strip_suffix(".hxe")?.split_once('-')?;
    (at.len() == 13 && rest.len() == 10 && rest.bytes().all(|b| b.is_ascii_digit())).then(|| at.parse().ok()).flatten()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

impl HexDBEngine {
    /// The shipping settings, if shipping is on and complete.
    pub fn continuous_config(&self) -> Option<ContinuousConfig> {
        if self.config_value("backup.continuous.enabled").as_bool() != Some(true) {
            return None;
        }
        let text = |key: &str| self.config_value(key).as_str().map(str::trim).unwrap_or_default().to_string();
        let number = |key: &str, default: u64| self.config_value(key).as_u64().unwrap_or(default);
        let (endpoint, bucket) = (text("backup.continuous.endpoint"), text("backup.continuous.bucket"));
        // No access key: the hex's own AWS identity (an IAM role) signs instead.
        let access_key_id = text("backup.continuous.access_key_id");
        let secret = self.config_secret("backup.continuous.secret_access_key").map(|s| s.expose().to_string()).unwrap_or_default();
        if endpoint.is_empty() || bucket.is_empty() || (!access_key_id.is_empty() && secret.is_empty()) {
            return None;
        }
        let region = Some(text("backup.continuous.region")).filter(|r| !r.is_empty()).unwrap_or_else(|| "us-east-1".into());
        let prefix = Some(text("backup.continuous.prefix")).filter(|p| !p.is_empty()).unwrap_or_else(|| self.config.network.lattice_name.clone());
        Some(ContinuousConfig {
            store: StoreConfig { endpoint, bucket, region, access_key_id, secret_access_key: secret },
            // Each partition of a partitioned lattice ships under its own folder, so a restore
            // never mixes partitions (`hexdb restore --prefix <prefix>/partition-N`).
            prefix: match (self.partition_map().is_single(), self.my_partition()) {
                (true, _) | (false, None) => prefix.trim_matches('/').to_string(),
                (false, Some(p)) => format!("{}/partition-{}", prefix.trim_matches('/'), p),
            },
            retention_days: number("backup.continuous.retention_days", 7).max(1),
            base_hours: number("backup.continuous.base_hours", 24).max(1),
            max_lag: Duration::from_secs(number("backup.continuous.max_lag_seconds", 60).max(10)),
        })
    }

    /// Why this hex can't ship right now (None: it can). Only the hex that takes the writes
    /// ships: the Overseer of an unsplit lattice holding all of it, or each partition's Overseer.
    fn shipping_blocked(&self) -> Option<String> {
        if !self.is_writable() {
            return Some(format!("This hex is {}: the Overseer ships.", crate::network::discovery::a_role(&self.role())));
        }
        if let Some(note) = self.rebuilding() {
            return Some(note);
        }
        if self.partition_map().is_single() {
            if !self.backup_coverage().1 {
                return Some("This hex doesn't hold the whole lattice right now.".into());
            }
        } else if self.my_partition().is_none() {
            return Some("This hex isn't in a partition's group: each partition's Overseer ships its partition.".into());
        }
        None
    }

    /// True while this hex is the one shipping (configured, and able to).
    fn ships(&self) -> bool {
        self.continuous_config().is_some() && self.shipping_blocked().is_none()
    }

    /// While this hex ships: the first sequence number of the oldest WAL segment not yet in
    /// the store, which pruning must keep (0 until a pass has run: keep everything). None on
    /// a hex that doesn't ship, so replicas prune their archive by its own limits.
    pub(crate) fn keep_unshipped(&self) -> Option<u64> {
        self.ships().then(|| self.continuous.unshipped_from.load(Ordering::Acquire))
    }

    /// Save the catalog; while this hex ships, also journal a copy, so a restore to a later
    /// moment has index definitions, schemas, kinds and drops made after its base.
    /// Called with the catalog's lock held, so entries are in the order the changes were made.
    pub(crate) fn save_catalog(&self, catalog: &Catalog) -> Result<()> {
        catalog.save(&self.storage_dir, &self.keys)?;
        let _journal = self.continuous.journal_lock.lock().unwrap();
        if self.continuous.journaling.load(Ordering::Acquire) {
            let dir = self.storage_dir.join(JOURNAL_DIR);
            std::fs::create_dir_all(&dir).with_context(|| format!("can't create {}", dir.display()))?;
            let name = journal_name(now_ms(), self.continuous.journal_counter.fetch_add(1, Ordering::AcqRel));
            let partial = dir.join(format!("{}.partial", name));
            std::fs::copy(Catalog::path(&self.storage_dir), &partial).with_context(|| format!("can't write {}", partial.display()))?;
            std::fs::File::open(&partial).and_then(|f| f.sync_all()).ok();
            std::fs::rename(&partial, dir.join(&name)).with_context(|| format!("can't move {} into place", partial.display()))?;
            wal::sync_dir(&dir);
        }
        Ok(())
    }

    /// Stop journaling catalog changes, and drop entries no pass will ship.
    fn stop_journaling(&self) {
        let _journal = self.continuous.journal_lock.lock().unwrap();
        if self.continuous.journaling.swap(false, Ordering::AcqRel) {
            let _ = std::fs::remove_dir_all(self.storage_dir.join(JOURNAL_DIR));
        }
    }

    /// Shipping's state, for `GET /backups/continuous`.
    pub fn continuous_status(&self) -> Value {
        let Some(config) = self.continuous_config() else {
            return json!({ "enabled": false });
        };
        // Only what was shipped to this destination: after a change, nothing until a pass to it succeeds.
        let state = self.continuous.state.lock().unwrap().clone().filter(|(d, _)| *d == config.destination()).map(|(_, s)| s);
        let error = self.continuous.last_error.lock().unwrap().clone();
        let proven = state.as_ref().map(|s| s.proven_until).filter(|t| *t > 0);
        json!({
            "enabled": true,
            "endpoint": config.store.endpoint,
            "bucket": config.store.bucket,
            "prefix": config.prefix,
            "retention_days": config.retention_days,
            "history": state.as_ref().map(|s| s.history.clone()),
            "shipped_through": state.as_ref().map(|s| s.segments_through),
            "last_pass": state.as_ref().map(|s| s.last_pass).filter(|t| *t > 0),
            "oldest_restorable": state.as_ref().and_then(|s| s.bases.first().map(|b| b.created)),
            "latest_restorable": proven,
            "last_base": state.as_ref().and_then(|s| s.bases.last().map(|b| json!({ "sequence": b.sequence, "created": b.created }))),
            "last_error": error.map(|(at, message)| json!({ "at": at, "message": message })),
            "failing_since": *self.continuous.failing_since.lock().unwrap(),
            "waiting": *self.continuous.waiting.lock().unwrap(),
            "in_progress": self.continuous.pass.lock().unwrap().map(|(since, step)| json!({ "since": since, "step": step })),
        })
    }

    /// One shipping pass, on the hex that takes the writes. Errors are kept for the status
    /// and the next pass tries again.
    pub(crate) async fn ship_continuous(&self) {
        let Some(config) = self.continuous_config() else {
            self.stop_journaling();
            return;
        };
        let blocked = self.shipping_blocked();
        *self.continuous.waiting.lock().unwrap() = blocked.clone();
        if !self.is_writable() {
            // A replica: the Overseer ships. If this hex takes over, it starts with a base.
            self.stop_journaling();
            return;
        }
        // The hex that takes the writes journals catalog changes even while it waits (rebuilding):
        // they're shipped once it can.
        if !self.continuous.journaling.swap(true, Ordering::AcqRel) {
            self.continuous.journal_gap.store(true, Ordering::Release);
        }
        if blocked.is_some() {
            return;
        }
        *self.continuous.pass.lock().unwrap() = Some((now_ms(), "starting"));
        let outcome = self.ship_pass(&config).await;
        *self.continuous.pass.lock().unwrap() = None;
        match outcome {
            Ok(()) => {
                *self.continuous.last_error.lock().unwrap() = None;
                let was_failing = self.continuous.failing_since.lock().unwrap().take();
                if was_failing.is_some() && self.continuous.alerted.swap(false, Ordering::AcqRel) {
                    info!("📤 Shipping for point-in-time restore works again.");
                    self.audit("system", "backup.continuous_recovered", &self.name, json!({ "failing_since": was_failing })).await;
                }
            }
            Err(e) => {
                let message = format!("{:#}", e);
                let first = self.continuous.last_error.lock().unwrap().as_ref().map(|(_, m)| m != &message).unwrap_or(true);
                if first {
                    warn!("⚠️ Shipping for point-in-time restore failed: {}", message);
                }
                let now = now_ms();
                *self.continuous.last_error.lock().unwrap() = Some((now, message.clone()));
                let since = *self.continuous.failing_since.lock().unwrap().get_or_insert(now);
                // Failing for a while: tell administrators once, on every alert channel, and audit it.
                if now - since >= ALERT_AFTER_MS && !self.continuous.alerted.swap(true, Ordering::AcqRel) {
                    let alert = crate::alerts::Alert::continuous_failing(self, since, &message);
                    let deliveries = self.send_alert(&alert, None).await;
                    self.audit("system", "backup.continuous_failing", &self.name, json!({ "failing_since": since, "error": message, "alerted": deliveries.len() })).await;
                }
            }
        }
    }

    fn pass_step(&self, step: &'static str) {
        if let Some((_, current)) = self.continuous.pass.lock().unwrap().as_mut() {
            *current = step;
        }
    }

    async fn ship_pass(&self, config: &ContinuousConfig) -> Result<()> {
        let store = ObjectStore::new(config.store.clone())?;
        let history = self.catalog.lock().unwrap().history_id.clone();
        let root = format!("{}/history/{}", config.prefix, history);
        let destination = config.destination();
        let cached = self.continuous.state.lock().unwrap().clone().filter(|(d, s)| *d == destination && s.history == history).map(|(_, s)| s);
        let mut state = match cached {
            Some(s) => s,
            None => self.load_state(&store, &root, &history).await?,
        };

        // 1. The pass's boundary: every commit up to it is in a closed segment.
        let boundary = self.wal_boundary(config).await?;
        // A destination with no base yet starts with one: what came before it isn't needed.
        let indexed_base = state.bases.iter().rev().find(|b| b.indexed).map(|b| b.created);
        let first_base = state.bases.is_empty();
        if first_base {
            self.pass_step("base backup");
            self.ship_base(&store, &root, &mut state).await?;
            // The boundary came before the base: the base itself proves its own moment.
            state.proven_until = state.proven_until.max(state.bases.last().map(|b| b.created).unwrap_or(0));
        }
        // 2. File content: the snapshot comes after the boundary, so it holds every chunk the
        // closed segments refer to. Garbage collection waits for it.
        {
            let _gc = self.file_gc_lock.lock().await;
            self.pass_step("file content");
            self.ship_packs(&store, &root, &mut state).await?;
        }
        // 3. Catalog changes, 4. the closed segments.
        self.pass_step("changes");
        self.ship_journal(&store, &root).await?;
        self.ship_segments(&store, &root, &mut state).await?;
        if let Some(b) = boundary {
            state.proven_until = state.proven_until.max(b);
        }
        // 5. A base when the newest is too old (or none is in this layout yet), or when catalog
        // changes went unjournaled for a while (this hex wasn't shipping).
        let mut pruned_for_base = first_base;
        let gap = self.continuous.journal_gap.load(Ordering::Acquire);
        if !first_base && (gap || indexed_base.is_none_or(|created| now_ms() - created > config.base_hours as i64 * 3_600_000)) {
            self.pass_step("base backup");
            self.ship_base(&store, &root, &mut state).await?;
            pruned_for_base = true;
        }
        if gap {
            // Only once the base is in (a failed pass tries again).
            self.continuous.journal_gap.store(false, Ordering::Release);
        }
        // 6. Retention, every few minutes or after a base, not every pass.
        let prune_due = pruned_for_base || self.continuous.last_prune.lock().unwrap().is_none_or(|at| at.elapsed() >= PRUNE_EVERY);
        if prune_due {
            self.pass_step("retention");
            self.prune_shipped(&store, &root, &mut state, config).await?;
            *self.continuous.last_prune.lock().unwrap() = Some(Instant::now());
        }
        state.format = FORMAT;
        state.last_pass = now_ms();
        self.save_state(&store, &root, &state).await?;
        *self.continuous.state.lock().unwrap() = Some((destination, state));
        Ok(())
    }

    /// The state shipped to this destination, checked against what's actually there: a base
    /// whose index (or 2.7.0 manifest) is missing is dropped, and so is a pack whose objects
    /// are missing (it's shipped again). A history whose newest segment is missing starts over.
    async fn load_state(&self, store: &ObjectStore, root: &str, history: &str) -> Result<ShipState> {
        let fresh = ShipState { history: history.to_string(), format: FORMAT, ..Default::default() };
        let Some(sealed) = store.get(&format!("{}/{}", root, STATE_FILE)).await? else {
            return Ok(fresh);
        };
        let plain = self.keys.decrypt_any(&sealed, STATE_AAD).context("the shipped state can't be read with this lattice's storage key")?;
        let mut state: ShipState = serde_json::from_slice(&plain)?;
        if state.history != history {
            bail!("the shipped state under {} belongs to history {}, not {}", root, state.history, history);
        }
        let objects: HashSet<String> = store.list(&format!("{}/", root)).await?.into_iter().map(|o| o.key).collect();
        state.bases.retain(|b| {
            let marker = if b.indexed { BASE_INDEX } else { super::backup::BACKUP_MANIFEST };
            let present = objects.contains(&format!("{}/base/{:020}/{}", root, b.sequence, marker));
            if !present {
                warn!("⚠️ Point-in-time restore: the base at sequence {} isn't complete in the store; it's left out.", b.sequence);
            }
            present
        });
        state.packs.retain(|key, p| {
            let object = format!("{}/packs/{}", root, key);
            let present = if p.sealed { objects.contains(&object) } else { p.pieces.iter().all(|o| objects.contains(&format!("{}.{:012}", object, o))) };
            if !present {
                warn!("⚠️ Point-in-time restore: pack {} isn't complete in the store; it's shipped again.", key);
            }
            present
        });
        let head_present = state.wal_head == 0 || objects.iter().any(|k| k.starts_with(&format!("{}/wal/{:020}.", root, state.wal_head)));
        if state.bases.is_empty() || !head_present {
            warn!("⚠️ Point-in-time restore: what's shipped under {} can't be continued; starting again with a new base.", root);
            return Ok(fresh);
        }
        Ok(state)
    }

    async fn save_state(&self, store: &ObjectStore, root: &str, state: &ShipState) -> Result<()> {
        let sealed = self.keys.encrypt(&serde_json::to_vec(state)?, STATE_AAD)?;
        store.put(&format!("{}/{}", root, STATE_FILE), sealed).await
    }

    /// Close the open WAL segment when it holds records and the last rotation is `max_lag`
    /// ago. Returns the pass's boundary: every commit up to it is in a closed segment (the
    /// rotation's moment, now if the open segment holds nothing, else the last rotation's).
    async fn wal_boundary(&self, config: &ContinuousConfig) -> Result<Option<i64>> {
        let due = self.continuous.last_rotation.lock().unwrap().is_none_or(|at| at.elapsed() >= config.max_lag);
        let _flush = self.flush_lock.lock().await;
        let active = wal::list_segments(&self.wal_dir)?.last().map(|(seq, _)| *seq).unwrap_or(0);
        let (rotation, at) = {
            let state = self.state.lock().await;
            // Commits take their time under this lock: those before it are older, later ones are newer.
            let at = now_ms() - 1;
            if state.next_seq <= active {
                // Nothing in the open segment: everything up to now is in closed ones.
                *self.continuous.boundary.lock().unwrap() = Some(at);
                return Ok(Some(at));
            }
            if !due {
                return Ok(*self.continuous.boundary.lock().unwrap());
            }
            (self.wal.rotate(state.next_seq).await?, at)
        };
        rotation.await.map_err(|_| anyhow!("the WAL writer stopped"))?.map_err(|e| anyhow!("WAL rotation failed: {}", e))?;
        *self.continuous.last_rotation.lock().unwrap() = Some(Instant::now());
        *self.continuous.boundary.lock().unwrap() = Some(at);
        Ok(Some(at))
    }

    /// A backup, uploaded without its file content (packs are shipped on their own) under
    /// opaque names, then its sealed index; the local copy is removed afterwards.
    async fn ship_base(&self, store: &ObjectStore, root: &str, state: &mut ShipState) -> Result<()> {
        let name = format!("continuous-{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());
        // A split lattice's partition Overseer ships its partition: a hex backup holds all of it.
        let scope = if self.partition_map().is_single() { BackupScope::Lattice } else { BackupScope::Hex };
        let info = self.backup(Some(&name), scope).await?;
        let dir = std::path::PathBuf::from(&info.path);
        let result = async {
            if info.missing_file_chunks > 0 {
                bail!("{} chunk(s) of file content aren't on this hex yet; the base waits for them", info.missing_file_chunks);
            }
            let mut files = Vec::new();
            collect_files(&dir, &dir, &mut files)?;
            let prefix = format!("{}/base/{:020}", root, info.sequence);
            let mut index = BaseIndex { sequence: info.sequence, created: info.created, catalog_at: info.catalog_at, files: Vec::new() };
            for (n, rel) in files.iter().filter(|r| !r.starts_with("blobs/")).enumerate() {
                let bytes = tokio::fs::read(dir.join(rel)).await?;
                let object = format!("{:06}", n);
                index.files.push(BaseFile { path: rel.clone(), object: object.clone(), len: bytes.len() as u64, sha256: sha256_hex(&bytes) });
                store.put(&format!("{}/{}", prefix, object), bytes).await?;
            }
            let sealed = self.keys.encrypt(&serde_json::to_vec(&index)?, BASE_INDEX_AAD)?;
            store.put(&format!("{}/{}", prefix, BASE_INDEX), sealed).await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        result?;
        // The first base of a destination: earlier segments aren't needed by any base. A later
        // base leaves the cursor alone: an older base still needs the segments before it.
        if state.bases.is_empty() {
            state.segments_through = state.segments_through.max(info.sequence);
        }
        state.bases.push(Base { sequence: info.sequence, created: info.created, catalog_at: info.catalog_at, indexed: true });
        info!("📤 Shipped a base backup (sequence {}) for point-in-time restore.", info.sequence);
        Ok(())
    }

    /// Sealed packs whole (once), and the open packs' new bytes.
    async fn ship_packs(&self, store: &ObjectStore, root: &str, state: &mut ShipState) -> Result<()> {
        let packs: Vec<(String, std::path::PathBuf, u64, bool)> = self.blobs.with_snapshot(|packs| {
            packs.iter().map(|(v, path, len, active)| (format!("vertex-{}/{}", v, path.file_name().and_then(|n| n.to_str()).unwrap_or_default()), path.clone(), *len, *active)).collect()
        });
        let live: HashSet<&String> = packs.iter().map(|(k, ..)| k).collect();
        let gone: Vec<String> = state.packs.keys().filter(|k| !live.contains(k) && !state.deleted.contains_key(*k)).cloned().collect();
        for key in gone {
            state.deleted.insert(key, now_ms());
        }
        for (key, path, len, active) in &packs {
            let shipped = state.packs.get(key).cloned().unwrap_or_default();
            if shipped.sealed || (*active && *len <= shipped.len) {
                continue;
            }
            let object = format!("{}/packs/{}", root, key);
            if !*active {
                // Sealed: the whole pack, once. Garbage collection is held off, so it's still there.
                let bytes = tokio::fs::read(path).await.with_context(|| format!("can't read {}", path.display()))?;
                if (bytes.len() as u64) < *len {
                    bail!("pack {} is shorter than its snapshot", key);
                }
                store.put(&object, bytes).await?;
                state.packs.insert(key.clone(), PackShipped { len: *len, sealed: true, pieces: shipped.pieces });
            } else {
                // Open: the bytes appended since the last piece (synced by the snapshot).
                let bytes = read_range(path, shipped.len, *len)?;
                store.put(&format!("{}.{:012}", object, shipped.len), bytes).await?;
                let mut pieces = shipped.pieces;
                pieces.push(shipped.len);
                state.packs.insert(key.clone(), PackShipped { len: *len, sealed: false, pieces });
            }
        }
        Ok(())
    }

    /// True while this hex ships and holds a sealed pack that isn't in the store yet: file
    /// garbage collection waits, since a restore to an earlier moment may need its chunks.
    pub(crate) fn packs_unshipped(&self) -> bool {
        if !self.ships() {
            return false;
        }
        let Some(config) = self.continuous_config() else { return false };
        let shipped = self.continuous.state.lock().unwrap().clone().filter(|(d, _)| *d == config.destination()).map(|(_, s)| s.packs);
        let Some(shipped) = shipped else { return true };
        self.blobs.with_snapshot(|packs| {
            packs.iter().any(|(v, path, _, active)| {
                let key = format!("vertex-{}/{}", v, path.file_name().and_then(|n| n.to_str()).unwrap_or_default());
                !*active && !shipped.get(&key).is_some_and(|p| p.sealed)
            })
        })
    }

    /// The catalog journal: every entry written so far, oldest first; each is deleted
    /// locally once it's in the store.
    async fn ship_journal(&self, store: &ObjectStore, root: &str) -> Result<()> {
        let dir = self.storage_dir.join(JOURNAL_DIR);
        let Ok(entries) = std::fs::read_dir(&dir) else { return Ok(()) };
        let mut names: Vec<String> = entries.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| parse_journal_name(n).is_some()).collect();
        names.sort();
        for name in names {
            let path = dir.join(&name);
            store.put(&format!("{}/catalog/{}", root, name), tokio::fs::read(&path).await?).await?;
            std::fs::remove_file(&path).with_context(|| format!("can't remove {}", path.display()))?;
        }
        Ok(())
    }

    /// Closed segments not shipped yet, oldest first, each chained to the one before;
    /// then the bound pruning keeps.
    async fn ship_segments(&self, store: &ObjectStore, root: &str, state: &mut ShipState) -> Result<()> {
        let mut segments = wal::list_segments(&self.wal_dir.join(wal::ARCHIVE_DIR))?;
        let live = wal::list_segments(&self.wal_dir)?;
        let active = live.last().map(|(seq, _)| *seq);
        segments.extend(live);
        segments.sort_by_key(|(seq, _)| *seq);
        for (seq, path) in &segments {
            if Some(*seq) == active || *seq <= state.segments_through {
                continue;
            }
            let bytes = tokio::fs::read(path).await?;
            let name = chained_segment_name(*seq, state.wal_head, bytes.len() as u64);
            store.put(&format!("{}/wal/{}", root, name), bytes).await?;
            state.segments_through = *seq;
            state.wal_head = *seq;
        }
        // Everything before the open segment is in the store now.
        self.continuous.unshipped_from.store(active.unwrap_or(0), Ordering::Release);
        Ok(())
    }

    /// Bases past the window (but the newest of those), the segments and catalog entries only
    /// they needed, packs deleted before the oldest kept base, and histories of earlier
    /// Overseers left idle past it.
    async fn prune_shipped(&self, store: &ObjectStore, root: &str, state: &mut ShipState, config: &ContinuousConfig) -> Result<()> {
        let window_start = now_ms() - config.retention_days as i64 * 86_400_000;
        let old: Vec<usize> = state.bases.iter().enumerate().filter(|(_, b)| b.created < window_start).map(|(i, _)| i).collect();
        if old.len() > 1 {
            let drop: Vec<Base> = old[..old.len() - 1].iter().map(|i| state.bases[*i].clone()).collect();
            for base in &drop {
                for object in store.list(&format!("{}/base/{:020}/", root, base.sequence)).await? {
                    store.delete(&object.key).await?;
                }
            }
            state.bases.retain(|b| !drop.contains(b));
        }
        let Some(oldest) = state.bases.first().cloned() else { return Ok(()) };
        // Segments wholly before the oldest kept base: each covers up to the next one's start.
        let shipped = store.list(&format!("{}/wal/", root)).await?;
        let mut starts: Vec<(u64, String)> = shipped.iter().filter_map(|o| parse_segment_name(o.key.rsplit('/').next()?).map(|(s, _)| (s, o.key.clone()))).collect();
        starts.sort();
        for pair in starts.windows(2) {
            if pair[1].0 <= oldest.sequence + 1 {
                store.delete(&pair[0].1).await?;
            }
        }
        // Catalog entries the oldest base's own catalog already includes, but the newest of them.
        let entries: Vec<ObjectInfo> = store.list(&format!("{}/catalog/", root)).await?;
        let mut before: Vec<(i64, String)> = entries.iter().filter_map(|o| parse_journal_name(o.key.rsplit('/').next()?).map(|t| (t, o.key.clone()))).filter(|(t, _)| *t < oldest.catalog_at).collect();
        before.sort();
        before.pop();
        for (_, key) in before {
            store.delete(&key).await?;
        }
        let expired: Vec<String> = state.deleted.iter().filter(|(_, at)| **at < oldest.created).map(|(k, _)| k.clone()).collect();
        for key in expired {
            let object = format!("{}/packs/{}", root, key);
            for piece in store.list(&object).await? {
                if piece.key == object || piece.key.starts_with(&format!("{}.", object)) {
                    store.delete(&piece.key).await?;
                }
            }
            state.deleted.remove(&key);
            state.packs.remove(&key);
        }
        // Earlier Overseers' histories, once their last pass is older than the window.
        for object in store.list(&format!("{}/history/", config.prefix)).await? {
            let Some(rest) = object.key.strip_prefix(&format!("{}/history/", config.prefix)) else { continue };
            let Some((other, file)) = rest.split_once('/') else { continue };
            if file != STATE_FILE || other == state.history {
                continue;
            }
            let Some(sealed) = store.get(&object.key).await? else { continue };
            let Ok(plain) = self.keys.decrypt_any(&sealed, STATE_AAD) else { continue };
            let Ok(theirs) = serde_json::from_slice::<ShipState>(&plain) else { continue };
            if theirs.last_pass < window_start {
                for o in store.list(&format!("{}/history/{}/", config.prefix, other)).await? {
                    store.delete(&o.key).await?;
                }
                info!("🗑️ Removed the shipped history {} of an earlier Overseer (past the retention window).", other);
            }
        }
        Ok(())
    }
}

/// Every file under `dir`, as paths relative to `root` with '/' separators.
fn collect_files(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    out.sort();
    Ok(())
}

/// Bytes `from..to` of a file.
fn read_range(path: &std::path::Path, from: u64, to: u64) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = vec![0u8; (to - from) as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TODO 7a: a catalog save wrote its journal entry while the first shipping pass (no
    /// destination) removed the journal folder, and the write failed with a bare "No such
    /// file or directory" (a 500 on the first write that created a tessellation).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_saves_dont_race_journaling_stopping() {
        let (engine, dir) = crate::engine::test_engine().await;
        let engine = std::sync::Arc::new(engine);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let toggler = {
            let (engine, done) = (engine.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Acquire) {
                    engine.continuous.journaling.store(true, Ordering::Release);
                    engine.stop_journaling();
                }
            })
        };
        let saved: Result<Vec<()>> = (0..500)
            .map(|_| {
                let catalog = engine.catalog.lock().unwrap().clone();
                engine.save_catalog(&catalog)
            })
            .collect();
        done.store(true, Ordering::Release);
        toggler.join().unwrap();
        saved.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn segment_names_chain_and_parse() {
        let name = chained_segment_name(120, 80, 4096);
        assert_eq!(parse_segment_name(&name), Some((120, Some((80, 4096)))));
        assert_eq!(parse_segment_name("00000000000000000042.wal"), Some((42, None)), "2.7.0's names still read");
        assert_eq!(parse_segment_name("x.wal"), None);
        assert_eq!(parse_segment_name("1.2.wal"), None);
        assert!(chained_segment_name(9, 0, 1) < chained_segment_name(10, 9, 1), "names sort by first sequence");
    }

    #[test]
    fn journal_names_sort_by_time_and_parse() {
        let a = journal_name(1_764_000_000_000, 7);
        let b = journal_name(1_764_000_000_000, 8);
        let c = journal_name(1_764_000_000_001, 0);
        assert!(a < b && b < c);
        assert_eq!(parse_journal_name(&a), Some(1_764_000_000_000));
        assert_eq!(parse_journal_name("1764000000000-0000000007.hxe.partial"), None);
        assert_eq!(parse_journal_name("../1764000000000-0000000007.hxe"), None);
    }
}
