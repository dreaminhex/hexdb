// HexDB Core Replication
//
// Hexes in a lattice keep full copies of the data. The Overseer accepts writes;
// Harvesters and Replicants are read-only replicas that follow it:
//
//   1. Full sync: read a snapshot from the Overseer (`/lattice/snapshot`):
//      its sequence number S, its tessellations and index definitions, then
//      every document with its version. Local data the Overseer doesn't have
//      is removed.
//   2. Streaming: follow the Overseer's change feed after S
//      (`/lattice/changes`, long polling), applying each batch atomically
//      together with the replication cursor.
//
// A change for a document whose snapshot version is newer than the change is
// skipped, so changes made while the snapshot was read apply exactly once.
//
// The cursor names the Overseer's history (`Catalog::history_id`, kept in its
// data directory) and a sequence number in it. After an Overseer restart the
// history is the same, so a replica resumes from its cursor, reading older
// changes from the Overseer's on-disk change history if needed.
//
// A new Overseer (failover, handover) has a history of its own. A replica it
// was promoted from had applied the old history up to some position A; it
// records that as a `Continuation`: its own position L0 holds exactly the
// old history up to A. A replica whose cursor is exactly A in the old history
// holds the same data, so it resumes after L0 instead of copying everything
// again: after a clean handover (writes stopped, replicas caught up), every
// replica does, and the old Overseer too (a hex that led a history is at its
// last position in it). The promoted hex also keeps its last few positions
// before A (when it held every slice): its own changes after each are exactly
// the old history's after it. So a replica a little behind (a change the old
// Overseer made on its own as it stepped down, or a failover) resumes from the
// latest of them at or before its own position: it gets again the few changes
// it already has, then the rest, in order, which leaves it exactly where the
// new Overseer is (a replicated change is a whole document or a delete). A
// replica ahead of A, or further behind, takes a full sync.
//
// Each poll for changes after N acknowledges N, which gives the Overseer each
// replica's exact position (for lag, and for `replication.min_acks`). With
// `min_acks = 0` replication is asynchronous: a write the Overseer
// acknowledged but no replica received yet is lost if the Overseer fails
// before it comes back.
//
// Slicing (`replication.slicing`, see `crate::slicing`): with two or more
// replicas, each keeps only its slices. A full sync and the change feed are
// filtered to them; when the placement changes, a replica copies the slices it
// gains from the Overseer and gives up the ones it loses once another replica
// holds them. A sliced replica also keeps the last `replication.recent_changes`
// changes of every slice. If the Overseer fails, the most up-to-date replica
// is elected; before taking requests it collects the slices it lacks from the
// other replicas and brings them to its own position with those changes.
//
// Internal endpoints require a fresh, single-use request signature made with
// the lattice key (see `network::lattice_auth`), so only hexes configured with
// the same lattice secret can replicate from each other, and captured requests
// can't be replayed. With `[tls]` configured, replication uses HTTPS.

use crate::slicing::{self, SliceMask, ALL_SLICES};
use crate::{
    catalog::TessellationInfo,
    changes::{Change, ChangeKind},
    config::HexConfig,
    document::Document,
    engine::{HexDBEngine, ReplicaCursor, ReplicaWrite},
    hex::DocKey,
    network::discovery::{LatticeMember, ROLE_OVERSEER},
};
use anyhow::{anyhow, bail, Context, Result};
use crate::clock::UtcTime;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use ulid::Ulid;

pub use crate::network::lattice_auth::{LATTICE_RESPONSE_HEADER, LATTICE_SIGNATURE_HEADER};
/// Documents per snapshot page and per applied batch.
pub(crate) const PAGE: usize = 500;
/// How long a replica long-polls the Overseer for changes.
pub(crate) const POLL_SECONDS: u64 = 5;
/// How often a streaming replica re-checks the Overseer's catalog (new tessellations, indexes).
const CATALOG_EVERY: Duration = Duration::from_secs(15);

/// An HTTP client for talking to other hexes: HTTPS-capable, trusting the
/// system roots plus `tls.ca_file` if set.
pub fn lattice_client(config: &HexConfig, timeout: Duration) -> Result<reqwest::Client> {
    // A hex closes a keep-alive connection that's idle for `limits.header_timeout_seconds`
    // (10 by default). A pooled connection kept longer can be reused just as the other
    // hex closes it, and the request fails with "connection closed" though nothing is
    // wrong, so idle connections are dropped well before then.
    let idle = Duration::from_secs((config.limits.header_timeout_seconds / 2).max(1));
    // Bound only the sockets kept around after a burst. An active request never
    // has to wait for an idle slot, including during a vote or a failover.
    let mut builder = crate::crypt::http_client().timeout(timeout).pool_idle_timeout(idle).pool_max_idle_per_host(8).https_only(config.tls.enabled());
    if !config.tls.ca_file.is_empty() {
        let pem = std::fs::read(&config.tls.ca_file).with_context(|| format!("Failed to read tls.ca_file {}", config.tls.ca_file))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem).context("tls.ca_file is not valid PEM")? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

impl HexDBEngine {
    /// One connection pool per engine. Only a successful build is retained, so
    /// a temporary failure reading the CA file cannot disable later elections.
    /// Long-running polls have their own clients. Other calls default to 10 s.
    pub async fn peer_client(&self) -> Result<&reqwest::Client> {
        self.peer_http.get_or_try_init(|| async { lattice_client(&self.config, Duration::from_secs(10)) }).await
    }
}

/// The base URL of another hex's API.
pub fn peer_base_url(peer: &crate::network::discovery::PeerHex) -> String {
    format!("{}://{}", if peer.tls { "https" } else { "http" }, peer.api_endpoint)
}

/// Path and query of a URL, as signed.
pub(crate) fn path_and_query(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => match u.query() {
            Some(q) => format!("{}?{}", u.path(), q),
            None => u.path().to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// A lattice answer's body, once its signature checks out. A hex that
/// announces `signs_responses` (2.0 and later) must sign; an unsigned answer
/// is accepted only from a hex known not to (an older one, mid-upgrade).
pub(crate) async fn verified_body(engine: &HexDBEngine, url: &str, request_signature: &str, response: reqwest::Response) -> Result<Vec<u8>> {
    let status = response.status().as_u16();
    let tag = response.headers().get(LATTICE_RESPONSE_HEADER).and_then(|v| v.to_str().ok()).map(String::from);
    let body = response.bytes().await.with_context(|| format!("reading {}", url))?;
    match tag {
        Some(tag) if engine.lattice_keys.verify_response(request_signature, status, &body, &tag) => Ok(body.to_vec()),
        Some(_) => bail!("{}: the answer's lattice signature doesn't match (changed in transit?)", url),
        None if !peer_signs(engine, url).await => Ok(body.to_vec()),
        None => bail!("{}: the answer isn't signed with the lattice key (changed in transit, or not a hex of this lattice?)", url),
    }
}

/// Whether the hex at `url` signs its answers (true when it isn't known).
async fn peer_signs(engine: &HexDBEngine, url: &str) -> bool {
    let peers = engine.peers.lock().await;
    peers.iter().find(|p| url.starts_with(&peer_base_url(&p.hex))).is_none_or(|p| p.hex.signs_responses)
}

/// Lattice API calls about this hex's own group (file content, retiring, and what each hex
/// keeps for itself); every other one carries a lattice-wide system write, partition 0's.
const GROUP_CALLS: &[&str] = &["/lattice/content", "/lattice/retire", "/lattice/audit", "/lattice/ai-usage", "/lattice/throttle"];

/// The Overseer a replica's lattice API call goes to: its own group's, or partition 0's for
/// lattice-wide system writes (the same hex on a one-partition lattice).
async fn overseer_for_call(engine: &HexDBEngine, path: &str) -> Option<crate::network::discovery::PeerHex> {
    let map = engine.partition_map();
    let group = map.is_single() || GROUP_CALLS.iter().any(|p| path.starts_with(p));
    let peers = engine.peers.lock().await;
    peers
        .iter()
        .filter(|p| p.status == "active" && p.hex.role == ROLE_OVERSEER)
        .find(|p| if group { engine.in_my_group(&p.hex.id) } else { map.partition_of_hex(&p.hex.id) == Some(0) })
        .map(|p| p.hex.clone())
}

/// POST a JSON body to the Overseer's lattice API (e.g. to forward a sign-out from a replica).
pub async fn post_to_overseer(engine: &HexDBEngine, path: &str, body: &serde_json::Value) -> Result<()> {
    let overseer = overseer_for_call(engine, path).await.ok_or_else(|| anyhow!("no Overseer is reachable"))?;
    post_to_peer(engine, &overseer, path, body).await
}

/// [`post_to_overseer`], returning the answer's body.
pub async fn post_to_overseer_for(engine: &HexDBEngine, path: &str, body: &serde_json::Value, timeout: Duration) -> Result<Vec<u8>> {
    let overseer = overseer_for_call(engine, path).await.ok_or_else(|| anyhow!("no Overseer is reachable"))?;
    post_to_peer_for(engine, &overseer, path, body, timeout).await
}

/// POST a JSON body to a hex's lattice API, signed with the lattice key.
pub async fn post_to_peer(engine: &HexDBEngine, peer: &crate::network::discovery::PeerHex, path: &str, body: &serde_json::Value) -> Result<()> {
    post_to_peer_for(engine, peer, path, body, Duration::from_secs(10)).await.map(|_| ())
}

/// [`post_to_peer`], returning the answer's body (its lattice signature checked).
pub async fn post_to_peer_for(engine: &HexDBEngine, peer: &crate::network::discovery::PeerHex, path: &str, body: &serde_json::Value, timeout: Duration) -> Result<Vec<u8>> {
    let url = format!("{}{}", peer_base_url(peer), path);
    let bytes = serde_json::to_vec(body)?;
    let client = engine.peer_client().await?;
    // A hex that hasn't been given a new lattice secret yet accepts a previous one.
    for index in 0..engine.lattice_keys.len() {
        let signature = engine.lattice_keys.sign_request_with(index, "POST", path, &bytes);
        let response = client
            .post(&url)
            .timeout(timeout)
            .header(LATTICE_SIGNATURE_HEADER, &signature)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes.clone())
            .send()
            .await
            .with_context(|| format!("POST {}", url))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED && index + 1 < engine.lattice_keys.len() {
            continue;
        }
        if !status.is_success() {
            bail!("POST {} returned {}", url, status);
        }
        return verified_body(engine, &url, &signature, response).await;
    }
    bail!("POST {}: no lattice key to sign with", url)
}

/// What replication is doing on this hex, for `/status` and the dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct ReplicationStatus {
    /// "leading" (this hex is the Overseer), "waiting" (no Overseer reachable),
    /// "syncing" (full sync in progress), "streaming", or "error".
    pub state: String,
    /// The Overseer being followed.
    pub source_id: Option<String>,
    pub source_name: Option<String>,
    /// Overseer sequence number applied up to.
    pub applied_seq: u64,
    /// Overseer's latest published sequence number, as last seen.
    pub source_seq: u64,
    /// Documents copied by the last full sync.
    pub synced_documents: u64,
    pub last_sync: Option<UtcTime>,
    pub last_error: Option<String>,
    /// The slices this hex keeps (all of them unless it's a sliced replica).
    pub slices_held: crate::slicing::SliceMask,
    /// The slices it should keep, by the current placement.
    pub slices_wanted: crate::slicing::SliceMask,
    /// The history (Overseer) this hex's data follows.
    pub history: Option<String>,
    /// The generation of the applied history, saved with the replica cursor.
    pub history_generation: u64,
    /// Set while a newly elected Overseer collects slices from replicas.
    pub rebuilding: Option<String>,
    /// While rebuilding: the hexes, not reachable now, that hold slices no reachable hex has.
    pub waiting_for: Vec<String>,
    /// When the oldest change this hex hasn't applied was committed on the
    /// Overseer, as of the last batch (None when it was caught up). `lag_ms` is its age.
    #[serde(skip)]
    pub pending_since: Option<UtcTime>,
}

/// The Overseer answered 503: it's still collecting slices after a failover.
#[derive(Debug)]
struct OverseerRebuilding;

impl std::fmt::Display for OverseerRebuilding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the Overseer is collecting slices after a failover")
    }
}

impl std::error::Error for OverseerRebuilding {}

/// "Carl", "Carl and Donut", "Carl, Donut and Katia".
/// The history a replica names while a full sync is under way (then the
/// Overseer's): whatever it has then is no copy of anything.
pub const INTERRUPTED_SYNC: &str = "full-sync-in-progress:";

/// Tests only (debug builds): `HEXDB_DEBUG_STOP_FULL_SYNC_AFTER=<n>` ends the
/// process once a full sync has copied n tessellations, as a restart or crash
/// in the middle of one would.
fn debug_stop_during_full_sync() {
    #[cfg(debug_assertions)]
    {
        static DONE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if let Some(limit) = std::env::var("HEXDB_DEBUG_STOP_FULL_SYNC_AFTER").ok().and_then(|v| v.parse::<usize>().ok()) {
            if DONE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 >= limit {
                warn!("🧪 Stopping in the middle of a full sync (HEXDB_DEBUG_STOP_FULL_SYNC_AFTER).");
                std::process::exit(86);
            }
        }
    }
}

fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

impl Default for ReplicationStatus {
    fn default() -> Self {
        ReplicationStatus {
            state: String::new(),
            source_id: None,
            source_name: None,
            applied_seq: 0,
            source_seq: 0,
            synced_documents: 0,
            last_sync: None,
            last_error: None,
            slices_held: crate::slicing::ALL_SLICES,
            slices_wanted: crate::slicing::ALL_SLICES,
            history: None,
            history_generation: 0,
            rebuilding: None,
            waiting_for: Vec::new(),
            pending_since: None,
        }
    }
}

impl ReplicationStatus {
    /// Changes the Overseer has published that this hex hasn't applied.
    pub fn lag(&self) -> u64 {
        self.source_seq.saturating_sub(self.applied_seq)
    }

    /// How far behind the Overseer this hex is in time: the age of the oldest
    /// change it hasn't applied, 0 when caught up. Known only while streaming.
    pub fn lag_ms(&self, now: UtcTime) -> Option<u64> {
        if self.state != "streaming" {
            return None;
        }
        Some(self.pending_since.map_or(0, |at| age_ms(at, now)))
    }
}

/// Milliseconds from `at` to `now` (0 if `at` is in the future, as clocks differ a little between hexes).
pub fn age_ms(at: UtcTime, now: UtcTime) -> u64 {
    u64::try_from(now.since(at).as_millis()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Wire format (shared with the API handlers)
// ---------------------------------------------------------------------------

/// `GET /lattice/slice-snapshot/{tessellation}`: a replica's documents in some
/// slices, as of its position in its history (for a rebuild after a failover).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlicePage {
    pub source_id: String,
    pub applied_seq: u64,
    pub documents: Vec<Document>,
    pub next: Option<Ulid>,
}

/// `GET /lattice/snapshot`: where a full sync starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    /// The Overseer's history ID.
    pub source_id: String,
    #[serde(default)]
    pub history_generation: u64,
    pub source_name: String,
    /// The Overseer's hex ID.
    #[serde(default)]
    pub hex_id: String,
    /// The oldest position its change history can resume after.
    #[serde(default)]
    pub available_after: u64,
    /// Follow changes after this sequence number once the documents are copied.
    pub seq: u64,
    pub tessellations: Vec<(String, TessellationInfo)>,
    /// The key that names file chunks, sealed with the lattice transfer key
    /// (hex). Every hex in a lattice names a chunk the same way.
    #[serde(default)]
    pub content_key: String,
    /// The tokenization key, sealed the same way (hex). Every hex in a
    /// lattice tokenizes a value the same way.
    #[serde(default)]
    pub token_key: String,
    /// The history this Overseer took over, if it was promoted (see `Continuation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<Continuation>,
}

/// A promoted Overseer's link to the history it took over: its own position
/// `local_seq` holds exactly `source_id`'s history up to `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuation {
    pub source_id: String,
    pub seq: u64,
    pub local_seq: u64,
    /// Earlier pairs of (`seq`, `local_seq`), oldest first, kept only while
    /// the hex held every slice (see `EARLIER_POSITIONS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<(u64, u64)>,
}

/// How many earlier positions a replica keeps for a continuation.
pub const EARLIER_POSITIONS: usize = 256;

impl Continuation {
    /// Where in this hex's own history a replica that applied `source_id`'s
    /// history up to `seq` resumes: the latest known position at or before it.
    /// None when it's ahead of what this hex took over, or before every known position.
    pub fn resume_at(&self, source_id: &str, seq: u64) -> Option<u64> {
        if source_id != self.source_id || seq > self.seq {
            return None;
        }
        if seq == self.seq {
            return Some(self.local_seq);
        }
        self.earlier.iter().rev().find(|(s, _)| *s <= seq).map(|(_, local)| *local)
    }

    /// The position after applying the history up to `seq` (own position
    /// `local_seq`), keeping this one as an earlier position when it's the
    /// same history and `whole` (every slice held).
    pub fn advanced(previous: Option<Continuation>, source_id: &str, seq: u64, local_seq: u64, whole: bool) -> Continuation {
        let mut earlier = Vec::new();
        if let Some(p) = previous.filter(|p| whole && p.source_id == source_id && p.seq < seq) {
            earlier = p.earlier;
            earlier.push((p.seq, p.local_seq));
            let excess = earlier.len().saturating_sub(EARLIER_POSITIONS);
            earlier.drain(..excess);
        }
        Continuation { source_id: source_id.to_string(), seq, local_seq, earlier }
    }
}

/// `GET /lattice/snapshot/{tessellation}`: one page of documents with versions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotPage {
    pub documents: Vec<(Document, u64)>,
    pub next: Option<Ulid>,
}

/// `GET /lattice/changes`: changes after a sequence number.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeBatch {
    pub source_id: String,
    #[serde(default)]
    pub history_generation: u64,
    pub changes: Vec<Change>,
    /// Pass back as `after`.
    pub last_seq: u64,
    /// The Overseer's latest published sequence number.
    pub published_seq: u64,
    /// A fingerprint of the Overseer's catalog (tessellations, index
    /// definitions, schemas). When it changes, the replica re-reads the
    /// catalog at once instead of waiting for its periodic check.
    #[serde(default)]
    pub catalog: String,
    /// When the first change after `last_seq` was committed (None when there's
    /// none yet), so the replica knows how far behind it is in time (2.3.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_since: Option<UtcTime>,
}

/// What a feed (snapshot, changes) carries: a group's own data, the lattice-wide system
/// tessellations partition 0 serves to every hex, or (for catalog syncs) every
/// tessellation's definition. On a one-partition lattice, Group is everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedScope {
    Group,
    System,
    Catalog,
}

impl FeedScope {
    pub fn parse(value: Option<&str>) -> Option<FeedScope> {
        match value {
            None | Some("group") => Some(FeedScope::Group),
            Some("system") => Some(FeedScope::System),
            Some("catalog") => Some(FeedScope::Catalog),
            Some(_) => None,
        }
    }
}

impl HexDBEngine {
    /// Fingerprint of what replicas copy from the catalog (see `ChangeBatch::catalog`).
    pub fn catalog_fingerprint(&self) -> String {
        let details: Vec<(String, crate::catalog::TessellationInfo)> =
            self.tessellation_details().into_iter().filter(|(name, _)| !crate::engine::is_local_only(name)).collect();
        let bytes = serde_json::to_vec(&details).unwrap_or_default();
        blake3::hash(&bytes).to_hex()[..16].to_string()
    }

    /// Snapshot metadata. The sequence number is taken first, so every change
    /// after it is either in the documents read afterwards or in the feed.
    pub fn snapshot_meta(&self) -> SnapshotMeta {
        self.snapshot_meta_for(FeedScope::Group)
    }

    /// Whether a change or a tessellation goes out in a feed of this scope.
    pub fn in_feed(&self, tessellation: &str, scope: FeedScope) -> bool {
        if crate::engine::is_local_only(tessellation) {
            return false;
        }
        match scope {
            // A hex outside partition 0 leaves out what its replicas get from partition 0 directly.
            FeedScope::Group => !self.from_system_stream(tessellation),
            FeedScope::System => self.in_system_scope(tessellation),
            // Every definition but those each partition keeps itself (the trash, the delete
            // history, transaction records, reservations...): another partition's indexes on
            // those aren't its own, and copying them would drop one it's building.
            FeedScope::Catalog => !self.kept_per_partition(tessellation),
        }
    }

    /// A system tessellation each partition (or hex) keeps for itself, definition and all.
    pub fn kept_per_partition(&self, tessellation: &str) -> bool {
        self.is_system_tessellation(tessellation) && !self.in_system_scope(tessellation)
    }

    /// [`Self::snapshot_meta`] for a feed scope.
    pub fn snapshot_meta_for(&self, scope: FeedScope) -> SnapshotMeta {
        let seq = self.changes.published_seq();
        SnapshotMeta {
            source_id: self.history_id(),
            history_generation: self.history_generation(),
            source_name: self.name.clone(),
            hex_id: self.id.to_string(),
            available_after: self.history_available_after(),
            seq,
            tessellations: self.tessellation_details().into_iter().filter(|(name, _)| self.in_feed(name, scope)).collect(),
            content_key: self.sealed_content_key(),
            token_key: self.sealed_token_key(),
            continues: self.continuation.read().unwrap().clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Follower
// ---------------------------------------------------------------------------

/// Start following the Overseer whenever this hex isn't one.
pub fn spawn_replication_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise("replication", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            let mut follower = Follower::new(engine.clone());
            loop {
                let pause = tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    pause = follower.step() => pause,
                };
                if !pause.is_zero() {
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        _ = tokio::time::sleep(pause) => {}
                    }
                }
            }
            debug!("🛑 Replication task is shutting down...");
        }
    });
}

struct Session {
    /// The Overseer's history ID.
    source_id: String,
    /// The Overseer's hex ID (a different hex means start over).
    overseer_id: String,
    base: String,
    cursor: u64,
    /// Documents whose snapshot version is newer than the snapshot sequence.
    guard: HashMap<DocKey, u64>,
    last_catalog: std::time::Instant,
    /// The Overseer's catalog fingerprint as of the last catalog sync.
    catalog_seen: String,
    /// The slices this hex keeps.
    held: SliceMask,
    /// Whether the Overseer slices the data (recent changes are kept then).
    sliced: bool,
}

/// How often a sliced replica re-checks the placement for slices to copy or give up.
const REBALANCE_EVERY: Duration = Duration::from_secs(5);

/// The last changes of every slice, kept by a sliced replica (see the module comment).
#[derive(Default)]
pub struct RecentChanges {
    source: String,
    entries: std::collections::VecDeque<Change>,
}

impl RecentChanges {
    fn push(&mut self, source: &str, change: &Change, limit: usize) {
        if self.source != source {
            self.source = source.to_string();
            self.entries.clear();
        }
        self.entries.push_back(change.clone());
        while self.entries.len() > limit.max(1) {
            self.entries.pop_front();
        }
    }
}

struct Follower {
    engine: Arc<HexDBEngine>,
    client: reqwest::Client,
    session: Option<Session>,
    was_leading: Option<bool>,
    /// The lattice key the Overseer last accepted (0 is the current key).
    key_index: std::sync::atomic::AtomicUsize,
    last_rebalance: std::time::Instant,
}

impl Follower {
    fn new(engine: Arc<HexDBEngine>) -> Self {
        let client = lattice_client(&engine.config, Duration::from_secs(POLL_SECONDS + 30)).unwrap_or_else(|e| {
            warn!("⚠️ Replication client: {:#}. Using system certificates only.", e);
            crate::crypt::http_client().build().unwrap_or_default()
        });
        Follower {
            engine,
            client,
            session: None,
            was_leading: None,
            key_index: std::sync::atomic::AtomicUsize::new(0),
            last_rebalance: std::time::Instant::now(),
        }
    }

    fn set_status(&self, update: impl FnOnce(&mut ReplicationStatus)) {
        let mut status = self.engine.replication.lock().unwrap();
        update(&mut status);
    }

    /// Do one unit of work; returns how long to wait before the next.
    async fn step(&mut self) -> Duration {
        if self.engine.role() == ROLE_OVERSEER {
            if self.engine.rebuilding().is_some() {
                return match self.rebuild().await {
                    Ok(true) => Duration::ZERO,
                    Ok(false) => Duration::from_secs(2),
                    Err(e) => {
                        warn!("⚠️ Collecting slices after the failover failed: {:#}", e);
                        Duration::from_secs(2)
                    }
                };
            }
            if self.was_leading != Some(true) {
                // A replica promoted from another history (taken in `set_role`):
                // keep it, so replicas resume from here after a restart too.
                let taken = self.engine.continuation.read().unwrap().clone();
                if let Some(continuation) = taken {
                    if let Err(e) = self.engine.record_continuation(continuation).await {
                        warn!("⚠️ Couldn't record the history this hex took over: {:#}", e);
                    }
                }
                // Remember that this hex leads its own history now, so after a
                // restart it reports where it really is (see restore_replication_state).
                // It holds whatever its partition owns, now and after slices move in (a move
                // copies them here), so it records every slice: recording the slices owned at
                // promotion would make a restart, or a restore of its history, think the
                // slices moved in since are missing.
                let led = ReplicaCursor { source_id: self.engine.history_id(), history_generation: self.engine.history_generation(), applied_seq: self.engine.changes.published_seq(), held_slices: crate::slicing::ALL_SLICES };
                if let Err(e) = self.engine.apply_replicated(Vec::new(), Some(&led)).await {
                    warn!("⚠️ Couldn't record that this hex leads the lattice: {:#}", e);
                }
                if self.was_leading == Some(false) {
                    info!("🎖️ This hex is now the Overseer; replication stops and writes are accepted.");
                    // A promoted replica makes sure the default roles and admin exist.
                    if let Err(e) = crate::users::bootstrap(&self.engine, &self.engine.config.security).await {
                        warn!("⚠️ Couldn't initialize security after promotion: {:#}", e);
                    }
                    self.engine.resume_schema_migrations().await;
                }
                self.was_leading = Some(true);
                self.session = None;
                self.set_status(|s| {
                    *s = ReplicationStatus { state: "leading".into(), history_generation: led.history_generation, history: Some(led.source_id), ..Default::default() };
                });
                self.engine.recent_changes.lock().unwrap().entries.clear();
            }
            return Duration::from_secs(1);
        }
        self.was_leading = Some(false);

        let overseer = {
            let peers = self.engine.peers.lock().await;
            // A replica follows its own partition group's Overseer.
            peers.iter().find(|p| p.status == "active" && p.hex.role == ROLE_OVERSEER && self.engine.in_my_group(&p.hex.id)).cloned()
        };
        let Some(overseer) = overseer else {
            *self.engine.overseer_endpoint.write().unwrap() = None;
            self.set_status(|s| {
                s.state = "waiting".into();
                s.last_error = None;
            });
            return Duration::from_secs(1);
        };
        *self.engine.overseer_endpoint.write().unwrap() = Some(overseer.hex.api_endpoint.clone());

        // Keep streaming only from the same hex at the same address. A hex keeps
        // its ID across restarts but can come back on another address; then the
        // session starts again, resuming from the saved cursor (no full sync).
        let base = peer_base_url(&overseer.hex);
        let wanted = self.wanted_slices(&overseer).await;
        self.set_status(|s| s.slices_wanted = wanted);
        if let Some(session) = self.session.as_mut() {
            session.sliced = overseer.hex.slicing;
        }
        let result = match &self.session {
            Some(session) if session.overseer_id == overseer.hex.id && session.base == base => {
                if session.held != wanted && self.last_rebalance.elapsed() >= REBALANCE_EVERY {
                    self.last_rebalance = std::time::Instant::now();
                    if let Err(e) = self.rebalance(wanted, &overseer).await {
                        warn!("⚠️ Moving slices failed: {:#}", e);
                    }
                }
                self.stream().await
            }
            _ => self.start(&overseer).await,
        };
        match result {
            Ok(pause) => pause,
            // Not a failure: a new Overseer is collecting slices, and serves them when it has.
            Err(e) if e.downcast_ref::<OverseerRebuilding>().is_some() => {
                let note = format!("The Overseer '{}' is collecting slices after a failover; this hex follows it once it has them.", overseer.hex.name);
                self.set_status(|s| {
                    s.state = "waiting".into();
                    s.last_error = Some(note.clone());
                });
                Duration::from_secs(3)
            }
            Err(e) => {
                warn!("⚠️ Replication from '{}' failed: {:#}", overseer.hex.name, e);
                self.set_status(|s| {
                    s.state = "error".into();
                    s.last_error = Some(format!("{:#}", e));
                });
                Duration::from_secs(2)
            }
        }
    }

    /// Resume from the saved cursor if it belongs to this Overseer; otherwise full sync.
    async fn start(&mut self, overseer: &LatticeMember) -> Result<Duration> {
        let base = peer_base_url(&overseer.hex);
        self.set_status(|s| {
            s.source_id = Some(overseer.hex.id.clone());
            s.source_name = Some(overseer.hex.name.clone());
        });
        if let Some(mut cursor) = self.engine.load_replica_cursor().await {
            // A hex that led its history is at its last position in it.
            if cursor.source_id == self.engine.history_id() {
                cursor = ReplicaCursor { applied_seq: self.engine.changes.published_seq(), held_slices: crate::slicing::ALL_SLICES, ..cursor };
            }
            let meta: SnapshotMeta = self.get_ok(&format!("{}/lattice/catalog", base)).await?;
            // The Overseer continues the history this hex followed, from its position or just before it.
            let resume_at = meta.continues.as_ref().and_then(|c| c.resume_at(&cursor.source_id, cursor.applied_seq));
            if cursor.source_id != meta.source_id && !resume_at.is_some_and(|local| local >= meta.available_after && local <= meta.seq) {
                // Why a hex that followed the old history copies everything again.
                info!(
                    "📥 '{}' doesn't continue this hex's history from its position (it followed {} up to {}; continues: {}; mapped to {:?}; '{}' keeps changes {}..={}).",
                    overseer.hex.name,
                    cursor.source_id,
                    cursor.applied_seq,
                    meta.continues.as_ref().map_or("none".to_string(), |c| format!("{:?}", c)),
                    resume_at,
                    overseer.hex.name,
                    meta.available_after,
                    meta.seq
                );
            }
            if let Some(local) = resume_at {
                if local >= meta.available_after && local <= meta.seq {
                    info!("🔁 '{}' took over the history this hex followed, at its position; continuing without a full sync.", overseer.hex.name);
                    cursor = ReplicaCursor { source_id: meta.source_id.clone(), history_generation: meta.history_generation, applied_seq: local, held_slices: cursor.held_slices };
                    self.engine.apply_replicated(Vec::new(), Some(&cursor)).await?;
                }
            }
            // Resume if the Overseer has the same history and still reaches back to the cursor.
            if cursor.source_id == meta.source_id && cursor.applied_seq >= meta.available_after && cursor.applied_seq <= meta.seq {
                info!("🔁 Resuming replication from '{}' after sequence {}.", overseer.hex.name, cursor.applied_seq);
                let held = cursor.held_slices;
                self.set_status(|s| {
                    s.slices_held = held;
                    s.history = Some(cursor.source_id.clone());
                    s.applied_seq = cursor.applied_seq;
                });
                self.session = Some(Session {
                    source_id: cursor.source_id,
                    overseer_id: overseer.hex.id.clone(),
                    base,
                    cursor: cursor.applied_seq,
                    guard: HashMap::new(),
                    last_catalog: std::time::Instant::now() - CATALOG_EVERY,
                    catalog_seen: String::new(),
                    held,
                    sliced: overseer.hex.slicing,
                });
                return Ok(Duration::ZERO);
            }
            if cursor.source_id == meta.source_id {
                info!("📥 '{}' no longer has changes after {}; a full sync is needed.", overseer.hex.name, cursor.applied_seq);
            }
        }
        self.full_sync(overseer, base).await?;
        Ok(Duration::ZERO)
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<Result<T, reqwest::StatusCode>> {
        let keys = &self.engine.lattice_keys;
        let mut index = self.key_index.load(std::sync::atomic::Ordering::Relaxed).min(keys.len() - 1);
        let mut tried = 0;
        loop {
            let signature = keys.sign_request_with(index, "GET", &path_and_query(url), b"");
            let response = self
                .client
                .get(url)
                .header(LATTICE_SIGNATURE_HEADER, &signature)
                .header(crate::kms::MANAGED_KEY_HEADER, self.engine.config.storage.key.key_id.as_str())
                .send()
                .await
                .with_context(|| format!("GET {}", url))?;
            let status = response.status();
            tried += 1;
            // During a lattice secret rotation the Overseer may only know a
            // previous key; remember whichever key it accepts.
            if status == reqwest::StatusCode::UNAUTHORIZED && tried < keys.len() {
                index = (index + 1) % keys.len();
                continue;
            }
            if !status.is_success() {
                return Ok(Err(status));
            }
            self.key_index.store(index, std::sync::atomic::Ordering::Relaxed);
            let body = verified_body(&self.engine, url, &signature, response).await?;
            return Ok(Ok(serde_json::from_slice(&body).with_context(|| format!("GET {}: unreadable response", url))?));
        }
    }

    async fn get_ok<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T> {
        match self.get(url).await? {
            Ok(value) => Ok(value),
            Err(status) if status == reqwest::StatusCode::UNAUTHORIZED => {
                bail!("the Overseer refused this hex's lattice signature; every hex in a lattice needs the same network.lattice_secret (or, without one, the same storage.encryption_key), and clocks within a minute of each other")
            }
            Err(status) if status == reqwest::StatusCode::SERVICE_UNAVAILABLE => Err(OverseerRebuilding.into()),
            Err(status) => bail!("GET {} returned {}", url, status),
        }
    }

    async fn full_sync(&mut self, overseer: &LatticeMember, base: String) -> Result<()> {
        self.session = None;
        self.set_status(|s| {
            s.state = "syncing".into();
            s.last_error = None;
        });
        let meta: SnapshotMeta = self.get_ok(&format!("{}/lattice/snapshot", base)).await?;
        if meta.hex_id != overseer.hex.id {
            bail!("expected Overseer {} but {} answered", overseer.hex.id, meta.hex_id);
        }
        info!("📥 Full sync from Overseer '{}' at sequence {}...", meta.source_name, meta.seq);

        let engine = self.engine.clone();
        // Until the copy is complete, this hex vouches for nothing: a full sync
        // deletes, tessellation by tessellation, what the Overseer no longer has
        // and the slices this hex no longer keeps, so a sync cut short (a
        // restart, a crash, an error) leaves some tessellations thinned out.
        // Its old cursor would still claim every slice it held, and a hex that
        // claims a slice is counted as a copy of it and, elected Overseer,
        // collects nothing: that lost documents for good. Recorded first, this
        // marks it as a copy in progress: it holds no slice, follows no history
        // another hex can resume or collect from, can't be elected Overseer
        // (`discovery::elect`), and its next start copies everything again.
        let interrupted = format!("{}{}", INTERRUPTED_SYNC, meta.source_id);
        engine.apply_replicated(Vec::new(), Some(&ReplicaCursor { source_id: interrupted.clone(), history_generation: engine.history_generation(), applied_seq: 0, held_slices: 0 })).await?;
        self.set_status(|s| {
            s.slices_held = 0;
            s.applied_seq = 0;
            s.history = Some(interrupted.clone());
        });
        engine.adopt_content_key(&meta.content_key)?;
        engine.adopt_token_key(&meta.token_key)?;
        let slices = self.wanted_slices(overseer).await;
        let wanted: HashSet<&str> = meta.tessellations.iter().map(|(n, _)| n.as_str()).collect();
        for (name, _) in engine.tessellation_details() {
            // What partition 0's system stream brings isn't in a group's snapshot: never dropped here.
            if !crate::engine::is_local_only(name.as_str()) && !wanted.contains(name.as_str()) && !engine.from_system_stream(&name) {
                engine.drop_replicated_tessellation(&name).await?;
            }
        }

        let mut guard = HashMap::new();
        let mut copied = 0u64;
        for (name, info) in &meta.tessellations {
            engine.ensure_replicated_tessellation(name)?;
            engine.set_replicated_kind(name, &info.kind)?;
            let mut seen: HashSet<Ulid> = HashSet::new();
            let mut after: Option<Ulid> = None;
            let filtered = slices != ALL_SLICES && engine.is_sliced_tessellation(name);
            loop {
                let mut url = format!("{}/lattice/snapshot/{}?limit={}", base, name, PAGE);
                if let Some(a) = after {
                    url.push_str(&format!("&after={}", a));
                }
                if filtered {
                    url.push_str(&format!("&slices={}", slices));
                }
                let page: SnapshotPage = self.get_ok(&url).await?;
                // Elected, or moved to another partition, while copying: stop before applying it.
                if engine.is_writable() || !engine.in_my_group(&overseer.hex.id) {
                    bail!("this hex's role or partition changed during the full sync from '{}'", overseer.hex.name);
                }
                let mut writes = Vec::with_capacity(page.documents.len());
                for (doc, seq) in page.documents {
                    if filtered && !slicing::holds(slices, slicing::slice_of(name, doc.id)) {
                        continue;
                    }
                    seen.insert(doc.id);
                    if seq > meta.seq {
                        guard.insert(DocKey::new(name, doc.id), seq);
                    }
                    writes.push(ReplicaWrite::Put(doc));
                }
                copied += writes.len() as u64;
                engine.apply_replicated(writes, None).await?;
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            // Remove local documents the Overseer doesn't have.
            let stale: Vec<ReplicaWrite> = engine
                .visible_ids(name)
                .await
                .into_iter()
                .filter(|id| !seen.contains(id))
                .map(|id| ReplicaWrite::Delete { tessellation: name.clone(), id })
                .collect();
            for chunk in stale.chunks(PAGE) {
                engine.apply_replicated(chunk.to_vec(), None).await?;
            }
            debug_stop_during_full_sync();
        }
        for (name, info) in &meta.tessellations {
            engine.reconcile_indexes(name, &info.indexes).await?;
            engine.set_schemas_unchecked(name, &info.schemas, info.pending_schema.as_ref())?;
            engine.set_quota_unchecked(name, info.quota.clone())?;
        }

        let cursor = ReplicaCursor { source_id: meta.source_id.clone(), history_generation: meta.history_generation, applied_seq: meta.seq, held_slices: slices };
        engine.apply_replicated(Vec::new(), Some(&cursor)).await?;
        self.engine.recent_changes.lock().unwrap().entries.clear();
        info!("✅ Full sync from '{}' complete: {} documents in {} tessellations.", meta.source_name, copied, meta.tessellations.len());
        // Fetch the content of every file the snapshot brought.
        engine.request_chunk_catch_up();
        self.set_status(|s| {
            s.state = "streaming".into();
            s.applied_seq = meta.seq;
            s.source_seq = s.source_seq.max(meta.seq);
            s.synced_documents = copied;
            s.last_sync = Some(UtcTime::now());
            s.slices_held = slices;
            s.history = Some(meta.source_id.clone());
        });
        self.session = Some(Session {
            source_id: meta.source_id,
            overseer_id: meta.hex_id,
            base,
            cursor: meta.seq,
            guard,
            last_catalog: std::time::Instant::now(),
            catalog_seen: String::new(),
            held: slices,
            sliced: overseer.hex.slicing,
        });
        Ok(())
    }

    // If partition zero splits between polls, its old group feed correctly
    // refuses this replica before it can see the map that moved it. A 409
    // alone proves nothing. Read only signed system history from that same
    // Overseer, without acknowledging or advancing either replication cursor.
    async fn recover_split(&self, session: &Session) -> Result<bool> {
        use crate::partitioning::PARTITIONS_TESSELLATION;
        let engine = &self.engine;
        let still_following = || {
            engine.config.partitioning.enabled && !engine.is_oracle() && !engine.is_writable()
                && engine.my_partition() == Some(0) && engine.in_my_group(&session.overseer_id)
                && !crate::network::discovery::fenced_from(engine, &session.overseer_id)
        };
        if !still_following() {
            return Ok(false);
        }
        let mut after = session.cursor;
        let mut horizon = None;
        loop {
            let url = format!("{}/lattice/changes?after={}&wait=0&limit=1000&scope=system", session.base, after);
            let batch: ChangeBatch = self.get_ok(&url).await?;
            if batch.source_id != session.source_id || batch.last_seq <= after || !still_following() {
                return Ok(false);
            }
            // Stop at the initial high-water mark even on a busy lattice.
            let end = *horizon.get_or_insert(batch.published_seq);
            let mut maps = Vec::new();
            for change in batch.changes {
                if change.tessellation != PARTITIONS_TESSELLATION || !matches!(change.kind, ChangeKind::Put) {
                    continue;
                }
                if let Some(doc) = change.document.filter(|d| d.tessellation == PARTITIONS_TESSELLATION && Some(d.id) == change.id) {
                    maps.push(ReplicaWrite::Put(doc));
                }
            }
            if !maps.is_empty() {
                engine.apply_system_replicated(maps, None).await?;
                // Reuse normal validation, conflict handling and monotonic epoch checks.
                engine.refresh_partition_map().await;
                if !engine.in_my_group(&session.overseer_id) {
                    return Ok(true);
                }
            }
            after = batch.last_seq;
            if after >= end {
                return Ok(false);
            }
        }
    }

    /// Long-poll the Overseer's change feed once and apply what arrives.
    async fn stream(&mut self) -> Result<Duration> {
        let (base, cursor, catalog_due) = {
            let s = self.session.as_ref().unwrap();
            // Fencing: a hex whose vote is bound to another candidate stops polling (each
            // poll acknowledges what it has applied), so an Overseer being replaced, which
            // may not know it yet, can't count it towards `min_acks` and answer a write
            // that the new Overseer won't have.
            if crate::network::discovery::fenced_from(&self.engine, &s.overseer_id) {
                return Ok(Duration::from_millis(500));
            }
            (s.base.clone(), s.cursor, s.last_catalog.elapsed() >= CATALOG_EVERY)
        };
        if catalog_due {
            self.sync_catalog(&base).await?;
        }
        // The Oracle doesn't say who it is: it holds no user data, so its position
        // must not count as a replica acknowledging a write (replication.min_acks).
        let url = if self.engine.is_oracle() {
            format!("{}/lattice/changes?after={}&wait={}&limit=1000", base, cursor, POLL_SECONDS)
        } else {
            format!("{}/lattice/changes?after={}&wait={}&limit=1000&hex={}", base, cursor, POLL_SECONDS, self.engine.id)
        };
        let batch: ChangeBatch = match self.get(&url).await? {
            Ok(batch) => batch,
            Err(status) if status == reqwest::StatusCode::GONE => {
                info!("📥 The Overseer no longer has changes after {}; starting a full sync.", cursor);
                self.session = None;
                self.forget_cursor();
                return Ok(Duration::ZERO);
            }
            Err(reqwest::StatusCode::CONFLICT) => {
                if self.recover_split(self.session.as_ref().unwrap()).await? {
                    self.session = None;
                    return Ok(Duration::ZERO);
                }
                bail!("GET {} returned 409 Conflict", url);
            }
            Err(status) => return Err(anyhow!("GET {} returned {}", url, status)),
        };
        let session = self.session.as_mut().unwrap();
        if batch.source_id != session.source_id {
            self.session = None;
            return Ok(Duration::ZERO);
        }
        // The long poll may have been sent before this hex was elected, or before the
        // partition map moved it to another group: a batch from an Overseer that isn't its
        // group's (any more) is dropped unapplied, or it would hold another partition's documents.
        if self.engine.is_writable() || !self.engine.in_my_group(&session.overseer_id) {
            self.session = None;
            return Ok(Duration::ZERO);
        }
        // A new tessellation, index or schema version on the Overseer: copy it now.
        if !batch.catalog.is_empty() && batch.catalog != session.catalog_seen {
            let seen = batch.catalog.clone();
            self.sync_catalog(&base).await?;
            if let Some(s) = self.session.as_mut() {
                s.catalog_seen = seen;
            }
        }
        let session = self.session.as_mut().unwrap();

        let engine = self.engine.clone();
        let mut writes = Vec::new();
        let (held, sliced) = (session.held, session.sliced);
        if sliced {
            let limit = engine.config.replication.recent_changes;
            let mut recent = engine.recent_changes.lock().unwrap();
            for change in &batch.changes {
                if change.id.is_some() && engine.is_sliced_tessellation(&change.tessellation) {
                    // Kept in memory: with its sealed fields sealed (see crate::sealed).
                    let mut kept = change.clone();
                    if let Some(doc) = &kept.document {
                        kept.document = Some(engine.sealer.seal_document(doc, &engine.doc_sealed_paths(doc)));
                    }
                    recent.push(&session.source_id, &kept, limit);
                }
            }
        }
        for change in &batch.changes {
            if held != ALL_SLICES
                && engine.is_sliced_tessellation(&change.tessellation)
                && change.id.is_some_and(|id| !slicing::holds(held, slicing::slice_of(&change.tessellation, id)))
            {
                continue;
            }
            let key = change.id.map(|id| DocKey::new(&change.tessellation, id));
            if let Some(key) = &key {
                if session.guard.get(key).is_some_and(|snap| change.seq <= *snap) {
                    continue;
                }
            }
            match change.kind {
                ChangeKind::Put => {
                    if let Some(doc) = &change.document {
                        writes.push(ReplicaWrite::Put(doc.clone()));
                    }
                }
                ChangeKind::Delete => {
                    if let Some(id) = change.id {
                        writes.push(ReplicaWrite::Delete { tessellation: change.tessellation.clone(), id });
                    }
                }
                ChangeKind::DropTessellation => {
                    // Apply what came before, then drop.
                    let cursor = ReplicaCursor { source_id: session.source_id.clone(), history_generation: batch.history_generation, applied_seq: change.seq.saturating_sub(1), held_slices: held };
                    engine.apply_replicated(std::mem::take(&mut writes), Some(&cursor)).await?;
                    engine.drop_replicated_tessellation(&change.tessellation).await?;
                }
            }
        }
        let cursor = ReplicaCursor { source_id: session.source_id.clone(), history_generation: batch.history_generation, applied_seq: batch.last_seq, held_slices: held };
        if !writes.is_empty() || batch.last_seq != session.cursor || batch.history_generation != engine.history_generation() {
            engine.apply_replicated(writes, Some(&cursor)).await?;
        }
        session.cursor = batch.last_seq;
        // Guard entries are only needed until the feed passes their version.
        session.guard.retain(|_, seq| *seq > batch.last_seq);
        let applied = batch.last_seq;
        // An Overseer before 2.3.3 doesn't say when the next change was made; while
        // still behind, the last change received is the closest known (an upper bound).
        let pending_since = if applied >= batch.published_seq {
            None
        } else {
            batch.pending_since.or_else(|| batch.changes.last().map(|c| c.timestamp))
        };
        self.set_status(|s| {
            s.state = "streaming".into();
            s.applied_seq = applied;
            s.source_seq = batch.published_seq.max(applied);
            s.pending_since = pending_since;
            s.last_error = None;
        });
        Ok(Duration::ZERO)
    }

    /// The slices this hex should keep: its share of the Overseer's placement,
    /// or all of them (no slicing, or fewer than two replicas).
    async fn wanted_slices(&self, overseer: &LatticeMember) -> SliceMask {
        // The Oracle keeps no user data (only the system tessellations).
        if self.engine.is_oracle() {
            return 0;
        }
        // Never more than this hex's partition owns (every slice on a one-partition lattice).
        let owned = self.engine.owned_slices();
        if !overseer.hex.slicing {
            return owned;
        }
        let me = self.engine.id.to_string();
        // A retiring hex keeps nothing: the others take its slices before it gives any up.
        if crate::retire::is_retiring(&me) {
            return 0;
        }
        let (mut replicas, members): (Vec<String>, Vec<(crate::network::discovery::PeerHex, String)>) = {
            let peers = self.engine.peers.lock().await;
            let replicas = peers
                .iter()
                .filter(|p| p.status == "active" && p.hex.role != ROLE_OVERSEER && p.hex.role != crate::network::discovery::ROLE_ORACLE && p.hex.id != me && self.engine.in_my_group(&p.hex.id))
                .filter(|p| !crate::retire::is_retiring(&p.hex.id))
                .map(|p| p.hex.id.clone())
                .collect();
            (replicas, peers.iter().map(|p| (p.hex.clone(), p.status.clone())).collect())
        };
        // The successor of a retiring Overseer keeps every slice, to take over without collecting any.
        let identity = self.engine.identity_cache.read().unwrap().clone();
        if identity.is_some_and(|mine| crate::retire::is_successor(&mine, &overseer.hex, &members)) {
            return owned;
        }
        replicas.push(me.clone());
        if replicas.len() < 2 {
            return owned;
        }
        slicing::placement(&replicas, overseer.hex.slice_copies.max(1)).get(&me).copied().unwrap_or(ALL_SLICES) & owned
    }

    /// Copy slices this hex gains from the Overseer; give up the ones it loses
    /// once enough other replicas hold them.
    async fn rebalance(&mut self, wanted: SliceMask, overseer: &LatticeMember) -> Result<()> {
        let Some(session) = self.session.as_ref() else { return Ok(()) };
        let (base, held, cursor, source) = (session.base.clone(), session.held, session.cursor, session.source_id.clone());
        let engine = self.engine.clone();
        let tessellations: Vec<String> = engine.tessellation_details().into_iter().map(|(n, _)| n).filter(|n| engine.is_sliced_tessellation(n)).collect();

        let gained = wanted & !held;
        if gained != 0 {
            info!("📥 Copying {} slice(s) from the Overseer.", slicing::count(gained));
            // Anything left over from an earlier time with these slices is stale.
            self.delete_slices(&tessellations, gained).await?;
            let mut guard = HashMap::new();
            for name in &tessellations {
                let mut after: Option<Ulid> = None;
                loop {
                    let mut url = format!("{}/lattice/snapshot/{}?limit={}&slices={}", base, name, PAGE, gained);
                    if let Some(a) = after {
                        url.push_str(&format!("&after={}", a));
                    }
                    let page: SnapshotPage = match self.get(&url).await? {
                        Ok(page) => page,
                        Err(status) if status == reqwest::StatusCode::NOT_FOUND => break,
                        Err(status) => bail!("GET {} returned {}", url, status),
                    };
                    let mut writes = Vec::new();
                    for (doc, seq) in page.documents {
                        if !slicing::holds(gained, slicing::slice_of(name, doc.id)) {
                            continue;
                        }
                        // The feed (from `cursor`) skips changes this copy already has.
                        if seq > cursor {
                            guard.insert(DocKey::new(name, doc.id), seq);
                        }
                        writes.push(ReplicaWrite::Put(doc));
                    }
                    engine.apply_replicated(writes, None).await?;
                    match page.next {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
            }
            let held = held | gained;
            engine.apply_replicated(Vec::new(), Some(&ReplicaCursor { source_id: source.clone(), history_generation: engine.history_generation(), applied_seq: cursor, held_slices: held })).await?;
            if let Some(s) = self.session.as_mut() {
                s.held = held;
                s.guard.extend(guard);
            }
            self.set_status(|s| s.slices_held = held);
            engine.request_chunk_catch_up();
            info!("✅ Now keeping {} of {} slices.", slicing::count(held), slicing::SLICES);
        }

        let held = self.session.as_ref().map_or(held, |s| s.held);
        let mut lost = held & !wanted;
        if lost != 0 {
            // Decide on how things are now, not at the last discovery round: the Overseer may have
            // started retiring (its successor keeps everything), and another replica may have given
            // up the very slices it's counted on for.
            crate::retire::refresh(&engine).await;
            crate::network::discovery::elect_now(&engine).await;
            lost = held & !self.wanted_slices(overseer).await;
        }
        // Elected meanwhile: an Overseer gives nothing up.
        if lost != 0 && !engine.is_writable() {
            // Give up a slice only when enough other live replicas hold it.
            let copies = overseer.hex.slice_copies.max(1);
            let me = engine.id.to_string();
            let others: Vec<SliceMask> = {
                let peers = engine.peers.lock().await;
                peers
                    .iter()
                    // A retiring replica is about to go: its copies don't count.
                    .filter(|p| p.status == "active" && p.hex.role != ROLE_OVERSEER && p.hex.id != me && p.hex.replication_source == source && !crate::retire::is_retiring(&p.hex.id) && engine.in_my_group(&p.hex.id))
                    .map(|p| p.hex.slices_held)
                    .collect()
            };
            let safe: SliceMask = slicing::list(lost)
                .into_iter()
                .filter(|slice| others.iter().filter(|m| slicing::holds(**m, *slice)).count() >= copies)
                .fold(0, |mask, slice| mask | (1u64 << slice));
            if safe != 0 {
                let held = held & !safe;
                // Record the smaller set first: a crash in between leaves extra documents, never missing ones.
            engine.apply_replicated(Vec::new(), Some(&ReplicaCursor { source_id: source.clone(), history_generation: engine.history_generation(), applied_seq: cursor, held_slices: held })).await?;
                if let Some(s) = self.session.as_mut() {
                    s.held = held;
                }
                self.set_status(|s| s.slices_held = held);
                self.delete_slices(&tessellations, safe).await?;
                info!("📤 Gave up {} slice(s) other replicas now keep; keeping {} of {}.", slicing::count(safe), slicing::count(held), slicing::SLICES);
            }
        }
        Ok(())
    }

    /// Delete this hex's documents in some slices.
    async fn delete_slices(&self, tessellations: &[String], slices: SliceMask) -> Result<()> {
        for name in tessellations {
            let doomed: Vec<ReplicaWrite> = self
                .engine
                .visible_ids(name)
                .await
                .into_iter()
                .filter(|id| slicing::holds(slices, slicing::slice_of(name, *id)))
                .map(|id| ReplicaWrite::Delete { tessellation: name.clone(), id })
                .collect();
            for chunk in doomed.chunks(PAGE) {
                self.engine.apply_replicated(chunk.to_vec(), None).await?;
            }
        }
        Ok(())
    }

    /// A newly elected Overseer that kept only some slices collects the rest
    /// from the replicas that kept them (from the same history), and brings
    /// each to its own position with its recent changes. Returns true when done.
    async fn rebuild(&mut self) -> Result<bool> {
        let engine = self.engine.clone();
        let Some(cursor) = engine.load_replica_cursor().await else {
            // Nothing was ever replicated here: there's nothing to rebuild.
            self.finish_rebuild(None).await?;
            return Ok(true);
        };
        // Complete when it holds every slice its partition owns (all 64 on a one-partition lattice).
        let owned = engine.owned_slices();
        let mut held = cursor.held_slices;
        if held & owned == owned {
            self.finish_rebuild(Some(&cursor)).await?;
            return Ok(true);
        }
        self.set_status(|s| s.state = "rebuilding".into());
        let me = engine.id.to_string();
        let holders: Vec<crate::network::discovery::PeerHex> = {
            let peers = engine.peers.lock().await;
            peers
                .iter()
                .filter(|p| p.status == "active" && p.hex.id != me && p.hex.replication_source == cursor.source_id)
                .map(|p| p.hex.clone())
                .collect()
        };
        let tessellations: Vec<String> = engine.tessellation_details().into_iter().map(|(n, _)| n).filter(|n| engine.is_sliced_tessellation(n)).collect();
        // For each missing slice, the holder furthest along.
        let mut plan: HashMap<String, (crate::network::discovery::PeerHex, SliceMask)> = HashMap::new();
        for slice in slicing::list(owned & !held) {
            if let Some(best) = holders.iter().filter(|h| slicing::holds(h.slices_held, slice)).max_by_key(|h| h.applied_seq) {
                plan.entry(best.id.clone()).or_insert_with(|| (best.clone(), 0)).1 |= 1u64 << slice;
            }
        }
        for (holder, slices) in plan.into_values() {
            info!("📥 Collecting {} slice(s) from '{}'.", slicing::count(slices), holder.name);
            // Anything left here in these slices (a give-up or a full sync cut
            // short) is stale: the holder's copy replaces it, deletions included.
            self.delete_slices(&tessellations, slices).await?;
            let base = peer_base_url(&holder);
            let mut position: Option<u64> = None;
            for name in &tessellations {
                let mut after: Option<Ulid> = None;
                loop {
                    let mut url = format!("{}/lattice/slice-snapshot/{}?limit={}&slices={}", base, name, PAGE, slices);
                    if let Some(a) = after {
                        url.push_str(&format!("&after={}", a));
                    }
                    let page: SlicePage = self.get_ok(&url).await?;
                    if page.source_id != cursor.source_id {
                        bail!("'{}' follows another history now", holder.name);
                    }
                    // The Overseer of another partition moves on, but nothing it writes is in
                    // these slices (see the slice snapshot).
                    if *position.get_or_insert(page.applied_seq) != page.applied_seq && engine.in_my_group(&holder.id) {
                        bail!("'{}' moved on while its slices were being copied", holder.name);
                    }
                    let writes: Vec<ReplicaWrite> = page.documents.into_iter().map(ReplicaWrite::Put).collect();
                    engine.apply_replicated(writes, None).await?;
                    match page.next {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
            }
            // Bring these slices from the holder's position to this hex's.
            let from = position.unwrap_or(holder.applied_seq);
            let (changes, covered) = {
                let recent = engine.recent_changes.lock().unwrap();
                let same = recent.source == cursor.source_id;
                let oldest = recent.entries.front().map(|c| c.seq);
                let covered = from >= cursor.applied_seq || (same && oldest.is_some_and(|o| o <= from + 1));
                let changes: Vec<Change> = if same {
                    recent
                        .entries
                        .iter()
                        .filter(|c| c.seq > from && c.seq <= cursor.applied_seq)
                        .filter(|c| c.id.is_some_and(|id| slicing::holds(slices, slicing::slice_of(&c.tessellation, id))))
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                (changes, covered)
            };
            if !covered {
                warn!(
                    "⚠️ '{}' was further behind ({}) than this hex's recent changes reach; its slices may miss changes up to {}.",
                    holder.name, from, cursor.applied_seq
                );
                engine
                    .audit(
                        "system",
                        "lattice.slices_incomplete",
                        &holder.name,
                        serde_json::json!({ "slices": slicing::list(slices), "holder_seq": from, "overseer_seq": cursor.applied_seq }),
                    )
                    .await;
            }
            let writes: Vec<ReplicaWrite> = changes
                .iter()
                .filter_map(|c| match c.kind {
                    ChangeKind::Put => c.document.clone().map(ReplicaWrite::Put),
                    ChangeKind::Delete => c.id.map(|id| ReplicaWrite::Delete { tessellation: c.tessellation.clone(), id }),
                    ChangeKind::DropTessellation => None,
                })
                .collect();
            engine.apply_replicated(writes, None).await?;
            held |= slices;
            engine
                .apply_replicated(Vec::new(), Some(&ReplicaCursor { held_slices: held, ..cursor.clone() }))
                .await?;
            self.set_status(|s| s.slices_held = held);
        }
        if held & owned != owned {
            let missing = slicing::count(owned & !held);
            // Who has them: hexes discovery knows but can't reach now, holding a missing slice.
            let waiting_for: Vec<String> = {
                let peers = engine.peers.lock().await;
                let mut names: Vec<String> = peers
                    .iter()
                    .filter(|p| p.status != "active" && p.hex.replication_source == cursor.source_id && p.hex.slices_held & !held != 0)
                    .map(|p| p.hex.name.clone())
                    .collect();
                names.sort();
                names
            };
            let note = match waiting_for.as_slice() {
                [] => format!(
                    "This hex just became the Overseer and is collecting slices; {} slice(s) are on hexes that aren't reachable yet. Writes and queries resume when they're back.",
                    missing
                ),
                names => format!(
                    "This hex just became the Overseer and is collecting slices; {} slice(s) are only on {}, which {} reachable. Writes and queries resume when {} back.",
                    missing,
                    join_names(names),
                    if names.len() == 1 { "isn't" } else { "aren't" },
                    if names.len() == 1 { "it's" } else { "one of them is" }
                ),
            };
            if self.engine.replication.lock().unwrap().rebuilding.as_deref() != Some(note.as_str()) {
                warn!("⏳ {}", note);
            }
            self.set_status(|s| {
                s.rebuilding = Some(note);
                s.waiting_for = waiting_for;
            });
            return Ok(false);
        }
        let done = ReplicaCursor { held_slices: owned, ..cursor };
        self.finish_rebuild(Some(&done)).await?;
        Ok(true)
    }

    async fn finish_rebuild(&mut self, cursor: Option<&ReplicaCursor>) -> Result<()> {
        let owned = self.engine.owned_slices();
        if let Some(cursor) = cursor {
            self.engine.apply_replicated(Vec::new(), Some(&ReplicaCursor { held_slices: owned, ..cursor.clone() })).await?;
        }
        self.engine.request_chunk_catch_up();
        self.set_status(|s| {
            s.slices_held = owned;
            s.rebuilding = None;
            s.waiting_for.clear();
        });
        info!("✅ This hex has every slice; it takes writes and queries as the Overseer.");
        Ok(())
    }

    /// Pick up tessellations and index definitions created on the Overseer.
    async fn sync_catalog(&mut self, base: &str) -> Result<()> {
        let meta: SnapshotMeta = self.get_ok(&format!("{}/lattice/catalog", base)).await?;
        self.engine.adopt_content_key(&meta.content_key)?;
        self.engine.adopt_token_key(&meta.token_key)?;
        for (name, info) in &meta.tessellations {
            self.engine.ensure_replicated_tessellation(name)?;
            self.engine.set_replicated_kind(name, &info.kind)?;
            self.engine.reconcile_indexes(name, &info.indexes).await?;
            self.engine.set_schemas_unchecked(name, &info.schemas, info.pending_schema.as_ref())?;
            self.engine.set_quota_unchecked(name, info.quota.clone())?;
        }
        if let Some(s) = self.session.as_mut() {
            s.last_catalog = std::time::Instant::now();
        }
        Ok(())
    }

    fn forget_cursor(&self) {
        self.set_status(|s| s.state = "syncing".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_peer_client_build_does_not_disable_later_requests() {
        let (mut engine, dir) = crate::engine::test_engine().await;
        engine.config.tls.ca_file = dir.join("missing-ca.pem").to_string_lossy().into_owned();
        assert!(engine.peer_client().await.is_err());
        assert!(engine.peer_http.get().is_none());
        engine.config.tls.ca_file.clear();
        let (a, b) = tokio::join!(engine.peer_client(), engine.peer_client());
        assert!(std::ptr::eq(a.unwrap(), b.unwrap()));
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn peer_requests_reuse_connections_and_do_not_replay_a_lost_commit() {
        use crate::partitioning::{Partition, PartitionMap};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let (engine, dir) = crate::engine::test_engine().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut peer = crate::network::discovery::local_identity(&engine).await;
        peer.id = Ulid::generate().to_string();
        peer.api_endpoint = listener.local_addr().unwrap().to_string();
        let low = (1u64 << 32) - 1;
        engine.set_partition_map_for_test(PartitionMap {
            epoch: 2,
            generations: Default::default(),
            partitions: vec![
                Partition { id: 0, slices: low, hexes: vec![peer.id.clone()] },
                Partition { id: 1, slices: !low, hexes: vec![engine.id.to_string()] },
            ],
        });
        engine.peers.lock().await.push(LatticeMember { hex: peer.clone(), status: "active".into(), last_seen: UtcTime::now(), missed: 0 });
        let cursor = ReplicaCursor { source_id: "system".into(), history_generation: 0, applied_seq: 1, held_slices: 0 };
        engine.apply_system_replicated(vec![], Some(&cursor)).await.unwrap();

        // Count TCP accepts, including a peer closing its connection *after*
        // receiving the finish. Only the following explicit call may reconnect.
        let serve = async {
            let (mut accepts, mut requests) = (0, 0);
            let body = r#"{"source_id":"system","changes":[],"last_seq":1,"published_seq":1}"#;
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                accepts += 1;
                let mut io = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if io.read_line(&mut line).await.unwrap() == 0 {
                        break;
                    }
                    requests += 1;
                    let finish = line.starts_with("POST /lattice/tx/finish ");
                    assert_eq!(finish, requests == 33, "unexpected replay of a transaction");
                    let mut signature = String::new();
                    let mut len = 0;
                    loop {
                        line.clear();
                        io.read_line(&mut line).await.unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        let (name, value) = line.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("content-length") {
                            len = value.trim().parse().unwrap();
                        } else if name.eq_ignore_ascii_case(LATTICE_SIGNATURE_HEADER) {
                            signature = value.trim().to_string();
                        }
                    }
                    io.read_exact(&mut vec![0; len]).await.unwrap();
                    assert!(!signature.is_empty());
                    if finish {
                        break;
                    }
                    let tag = engine.lattice_keys.sign_response(&signature, 200, body.as_bytes());
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}: {}\r\n\r\n{}", body.len(), LATTICE_RESPONSE_HEADER, tag, body);
                    io.write_all(reply.as_bytes()).await.unwrap();
                    if requests == 34 {
                        return accepts;
                    }
                }
            }
        };
        let calls = async {
            let body = serde_json::json!({});
            for _ in 0..16 {
                post_to_peer_for(&engine, &peer, "/lattice/content", &body, Duration::from_secs(3)).await.unwrap();
                crate::system_follower::verify_system_current(&engine).await.unwrap();
            }
            assert!(post_to_peer(&engine, &peer, "/lattice/tx/finish", &body).await.is_err());
            post_to_peer(&engine, &peer, "/lattice/vote", &body).await.unwrap();
        };
        let (accepts, ()) = tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(serve, calls) }).await.unwrap();
        eprintln!("34 signed requests, {accepts} TCP connections including one forced disconnect");
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(accepts, 2);
    }

    #[test]
    fn lag_in_time_is_the_age_of_the_oldest_unapplied_change() {
        let now = UtcTime::now();
        let mut status = ReplicationStatus { state: "streaming".into(), ..Default::default() };
        assert_eq!(status.lag_ms(now), Some(0), "caught up");
        status.pending_since = Some(now.minus(jiff::SignedDuration::from_millis(7)));
        assert_eq!(status.lag_ms(now), Some(7));
        // Another hex's clock a little ahead counts as no lag, not an underflow.
        status.pending_since = Some(now.plus(jiff::SignedDuration::from_millis(5)));
        assert_eq!(status.lag_ms(now), Some(0));
        // Unknown unless streaming (a full sync, an Overseer, waiting).
        status.state = "syncing".into();
        assert_eq!(status.lag_ms(now), None);
    }

    #[test]
    fn a_continuation_resumes_replicas_at_or_a_little_behind_its_position() {
        let mut position = None;
        for (seq, local) in [(10, 3), (12, 5), (15, 9)] {
            position = Some(Continuation::advanced(position, "old", seq, local, true));
        }
        let c = position.clone().unwrap();
        assert_eq!(c.resume_at("old", 15), Some(9));
        assert_eq!(c.resume_at("old", 12), Some(5));
        assert_eq!(c.resume_at("old", 10), Some(3));
        // Between two known positions: from the earlier one.
        assert_eq!(c.resume_at("old", 14), Some(5));
        assert_eq!(c.resume_at("old", 11), Some(3));
        // Ahead of it (changes it never got), before everything it knows, or another history.
        assert_eq!(c.resume_at("old", 16), None);
        assert_eq!(c.resume_at("old", 9), None);
        assert_eq!(c.resume_at("other", 12), None);

        // Another history, or only some slices held: earlier positions don't carry over.
        assert!(Continuation::advanced(position.clone(), "new", 1, 10, true).earlier.is_empty());
        assert!(Continuation::advanced(position, "old", 16, 10, false).earlier.is_empty());

        // At most EARLIER_POSITIONS, oldest dropped first.
        let mut position = None;
        for seq in 1..=(EARLIER_POSITIONS as u64 + 10) {
            position = Some(Continuation::advanced(position, "old", seq, seq, true));
        }
        let c = position.unwrap();
        assert_eq!(c.earlier.len(), EARLIER_POSITIONS);
        assert_eq!(c.resume_at("old", 9), None);
        assert_eq!(c.resume_at("old", 10), Some(10));
    }
}
