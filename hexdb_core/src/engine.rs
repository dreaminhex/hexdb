// HexDB Core Engine Module
//
// The engine ties together the in-memory hex (memtable and cache), the
// write-ahead log, the SSTables on disk, and the tessellation catalog.
//
// Write path: under the state lock, a write gets the next sequence number, is
// queued to the WAL (so WAL order equals sequence order), and is applied to
// the hex. The lock is then released and the caller waits until the WAL
// record is durable before the write is acknowledged.
//
// Read path: the hex holds the newest version of every unflushed document and
// a cache of recently used ones. On a miss, the newest version across the
// SSTables is read from disk and cached. Expired documents and tombstones read
// as "not found".
//
// Flush: dirty hex entries are written to new SSTables, the WAL is rotated,
// and older WAL segments are deleted only after the SSTables are durable.

use crate::{
    catalog::{validate_tessellation_name, Catalog, TessellationInfo},
    document::Document,
    hex::{DocKey, Hex, IntegrityReport, Lookup},
    network::discovery::LatticeMember,
    sst::{parse_document, CompactionStats, DiskLookup, SstEntry, SstStore},
    wal::{self, WalOp, WalRecord, WalWriter},
    HexConfig,
};
use anyhow::{anyhow, bail, Context, Result};
use crate::clock::UtcTime;
use rand::seq::IndexedRandom;
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tokio::sync::{Mutex, Notify};
use tracing::{debug, error, info, warn};
use ulid::Ulid;

pub(crate) mod backup;
pub mod continuous;
pub use backup::BackupScope;
pub mod deletes;
mod files;
pub use files::{ai_files::AiTask, spawn_rescan_task, ExtractQueue, FileContent, FileSync, UploadOptions, UploadResult};
pub use files::approvals::{ApprovalEvent, ApprovalRules, RuleDefaults, TessRule};
mod indexing;
mod reads;
mod history;
mod schemas;
mod replica;
pub use replica::{is_local_only, ReplicaCursor, ReplicaWrite, LOCAL_ONLY_TESSELLATIONS, REPLICATION_TESSELLATION, SKIP_ACKS};
pub use schemas::MigrationStatus;
pub use history::ChangeReader;
mod transactions;
pub(crate) mod coordinator;
pub(crate) mod cuts;
pub mod moves;
pub use cuts::{CutPosition, CUTS_TESSELLATION};
pub(crate) mod unique;
pub(crate) mod prepared;
mod sealing;
mod vectors;
pub mod verify;
pub use vectors::{spawn_embedding_task, SimilarQuery, MAX_K as MAX_SIMILAR};
pub(crate) mod writes;
pub use transactions::{parse_transaction, TransactionResult, TxOpKind, TxOperation, TxResult, MAX_TRANSACTION_OPS};
pub use writes::{
    DocumentQuery, IdempotencyKey, ListPage, Outcome, QueryPage, UpdateSummary, UpsertSummary, FORWARDED_KEY_PREFIX, IDEMPOTENCY_TESSELLATION, MAX_BULK_ITEMS,
};

/// The identity of this hex within its lattice, decided before the engine is built.
#[derive(Debug, Clone)]
pub struct HexIdentity {
    pub id: Ulid,
    pub name: String,
    pub hex_type: String,
}

/// Errors callers may want to tell apart (e.g. to choose an HTTP status).
#[derive(Debug, Clone, PartialEq)]
pub enum EngineError {
    NotFound(String),
    /// The request is well-formed but can't be processed (e.g. an idempotency key reused with a different request).
    Unprocessable(String),
    Invalid(String),
    Conflict(String),
    /// This hex is a read-only replica; writes go to the Overseer.
    ReadOnly(String),
    /// No valid credentials (401).
    Unauthorized(String),
    /// The write committed, but not enough replicas confirmed it in time (503).
    ReplicationTimeout(String),
    /// A document is larger than `limits.max_document_kb` (413).
    TooLarge(String),
    /// A document doesn't fit its tessellation's schema (422).
    SchemaViolation(String),
    /// A before trigger refused the write, or failed (422).
    TriggerRejected(String),
    /// The data directory is over `storage.disk_mb` (507).
    DiskFull(String),
    /// This hex doesn't see enough of the lattice to accept writes (503).
    NoQuorum(String),
    /// Authenticated, but not allowed (403).
    Forbidden(String),
    /// Too many attempts; retry after this many seconds (429).
    RateLimited(String, u64),
    /// The password was right, but the account also needs a one-time code (401).
    MfaRequired(String),
    /// The password was right, but it's for one sign-in: send a new one with it (403).
    PasswordChangeRequired(String),
    /// Stored content can't be read right now (503): its shards are unreadable
    /// here and no other hex could supply it.
    Unavailable(String),
    /// This Overseer is handing its role over and took no part of the write (503): the
    /// API sends the same request on to the next Overseer (see `hexdb_api::forward`).
    SteppingDown(String),
    /// An upload would take a user past their quota (507).
    QuotaExceeded(String),
    /// The malware scanner can't give a verdict, so the upload is held (503).
    ScannerUnavailable(String),
    /// The upload was infected and is quarantined (422).
    Quarantined(String),
    /// A delete or update by filter without a filter, and without `"all": true` (400).
    FilterRequired(String),
    /// A delete would remove a different number of documents than the
    /// request's `expect` (409): the data changed since it was previewed.
    CountChanged(String),
    /// Documents link to what's being deleted with `on_delete: restrict` (409).
    HasChildren(String),
    /// A delete would remove more documents than one request may (413).
    TooMany(String),
    /// A document names a parent that doesn't exist, through an enforced parent link (422).
    ParentMissing(String),
    /// A write for a slice another partition owns, which this hex can't pass on (503);
    /// nothing was written.
    PartitionUnavailable(String),
    /// A write to a slice fenced for a move (503), refused before anything was written;
    /// the router holds it and sends it again (see `hexdb_api::forward`).
    SliceMoving(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::NotFound(m)
            | EngineError::Invalid(m)
            | EngineError::Conflict(m)
            | EngineError::ReadOnly(m)
            | EngineError::Unauthorized(m)
            | EngineError::Forbidden(m)
            | EngineError::RateLimited(m, _)
            | EngineError::MfaRequired(m)
            | EngineError::PasswordChangeRequired(m)
            | EngineError::ReplicationTimeout(m)
            | EngineError::TooLarge(m)
            | EngineError::SchemaViolation(m)
            | EngineError::TriggerRejected(m)
            | EngineError::DiskFull(m)
            | EngineError::NoQuorum(m)
            | EngineError::Unavailable(m)
            | EngineError::SteppingDown(m)
            | EngineError::QuotaExceeded(m)
            | EngineError::ScannerUnavailable(m)
            | EngineError::Quarantined(m)
            | EngineError::FilterRequired(m)
            | EngineError::CountChanged(m)
            | EngineError::HasChildren(m)
            | EngineError::TooMany(m)
            | EngineError::ParentMissing(m)
            | EngineError::PartitionUnavailable(m)
            | EngineError::SliceMoving(m)
            | EngineError::Unprocessable(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for EngineError {}

/// Result of a flush.
#[derive(Debug, Default, Clone, Copy)]
pub struct FlushStats {
    pub entries: usize,
    pub tessellations: usize,
    pub wal_segments_deleted: usize,
}

/// Point-in-time engine statistics.
#[derive(Debug, Clone)]
pub struct EngineStats {
    pub ram_budget_bytes: usize,
    pub memory_bytes: usize,
    pub memory_entries: usize,
    pub memory_live_entries: usize,
    pub dirty_entries: usize,
    pub dirty_bytes: usize,
    pub disk_bytes: u64,
    pub sst_files: usize,
    pub next_seq: u64,
    pub wal_floor: u64,
    pub vertices: Vec<VertexStats>,
    /// Document reads (single-document fetches) since startup.
    pub reads_total: u64,
    /// Documents written or deleted since startup.
    pub writes_total: u64,
    /// Queries (filtered lists and counts) since startup.
    pub queries_total: u64,
}

#[derive(Debug, Clone)]
pub struct VertexStats {
    pub id: usize,
    pub bytes: usize,
    pub shards: usize,
    pub corrupt_found: u64,
    pub repaired: u64,
}

/// Per-tessellation statistics.
#[derive(Debug, Clone, Default)]
pub struct TessellationStats {
    pub document_count: usize,
    pub documents_in_memory: usize,
    pub documents_on_disk_only: usize,
    /// Stored size of each live document: uncompressed in memory, compressed on disk.
    pub sizes: Vec<usize>,
}

struct EngineState {
    hex: Hex,
    next_seq: u64,
}

/// The newest version of a document across memory and disk.
enum Version {
    Memory { seq: u64, live: bool, expired: bool, len: usize, ttl: Option<i64> },
    Disk { seq: u64, live: bool, expired: bool, len: usize, ttl: Option<i64> },
}

impl Version {
    fn seq(&self) -> u64 {
        match self {
            Version::Memory { seq, .. } | Version::Disk { seq, .. } => *seq,
        }
    }
    fn visible(&self) -> bool {
        match self {
            Version::Memory { live, expired, .. } | Version::Disk { live, expired, .. } => *live && !*expired,
        }
    }
}

pub struct HexDBEngine {
    pub config: HexConfig,
    pub id: Ulid,
    pub name: String,
    /// Lattice role (Overseer, Harvester or Replicant); changes when the lattice re-elects.
    role: std::sync::RwLock<String>,
    pub version: String,
    pub start_datetime: UtcTime,
    /// Other hexes in the lattice, as last seen by discovery.
    pub peers: Arc<Mutex<Vec<LatticeMember>>>,
    /// This hex's identity as of the last discovery round, for answering
    /// discovery when building a fresh one takes too long (see discovery).
    pub(crate) identity_cache: std::sync::RwLock<Option<crate::network::discovery::PeerHex>>,
    /// Discovery addresses of hexes that probed this one, with when they last did.
    pub(crate) learned_peers: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,

    storage_dir: PathBuf,
    wal_dir: PathBuf,
    state: Mutex<EngineState>,
    sst: SstStore,
    catalog: std::sync::Mutex<Catalog>,
    wal: WalWriter,
    flush_lock: Mutex<()>,
    /// Held by file garbage collection and by a backup, so a backup's file content
    /// is exactly what its documents reference (see `engine::backup`).
    file_gc_lock: Mutex<()>,
    /// Shipping for point-in-time restore (see `continuous`).
    pub(crate) continuous: continuous::Runtime,
    /// The audit trail's hash chain (see `crate::audit_chain`).
    pub(crate) audit_chain: crate::audit_chain::Runtime,
    /// The audit trail's write-once archive (see `crate::audit_archive`).
    pub(crate) audit_archive: crate::audit_archive::Runtime,
    /// IP to location (see `crate::geoip`).
    pub geoip: crate::geoip::GeoIp,
    /// The access log (see `crate::access_log`).
    pub(crate) access_log: crate::access_log::Runtime,
    flush_needed: Notify,
    /// Sequence numbers below this are no longer in the WAL.
    wal_floor: AtomicU64,
    ram_budget: usize,
    flush_threshold: usize,
    /// Idempotency keys of requests currently being processed.
    inflight: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Serializes user-management writes (e.g. so two users can't claim one login).
    pub(crate) users_lock: Mutex<()>,
    /// Serializes integration configuration changes and their reference checks.
    pub(crate) integrations_lock: Mutex<()>,
    /// In-flight consent, execution limits and service access tokens for this Overseer term.
    pub(crate) mcp_sign_ins: crate::mcp_client::oauth::SignIns,
    pub(crate) mcp_outbound: crate::mcp_client::outbound::Outbound,
    pub(crate) mcp_tokens: crate::mcp_client::store::AccessTokens,
    /// When each MCP connection was last called, for its limit per minute.
    pub(crate) mcp_recent: Mutex<crate::mcp_client::read::RecentCalls>,
    /// Integration delivery (see `crate::integrations`): what commits capture, the worker's
    /// wake-ups and schedule, the adapters, and sends under way.
    pub(crate) integration_capture: std::sync::RwLock<Arc<crate::integrations::CaptureIndex>>,
    pub(crate) integration_refresh_pending: std::sync::atomic::AtomicBool,
    pub(crate) integration_missed: AtomicU64,
    pub(crate) integration_captured: tokio::sync::Notify,
    pub(crate) integration_dispatch: tokio::sync::Notify,
    /// Wakes the import worker (a run asked for now).
    pub(crate) integration_imports: tokio::sync::Notify,
    /// Unfinished deliveries' states, for the status (rebuilt with the schedule).
    pub(crate) integration_states: std::sync::Mutex<HashMap<Ulid, crate::integrations::DeliveryState>>,
    pub(crate) integration_rescan: std::sync::atomic::AtomicBool,
    pub(crate) integration_schedule: std::sync::Mutex<HashMap<Ulid, i64>>,
    pub(crate) integration_sending: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Connection -> when it may send again (the provider asked it to wait).
    pub(crate) integration_paced: std::sync::Mutex<HashMap<String, i64>>,
    pub(crate) integration_adapters: std::sync::RwLock<HashMap<String, Arc<dyn crate::integrations::DeliveryAdapter>>>,
    pub(crate) integration_fresh: std::sync::Mutex<Option<std::time::Instant>>,
    pub(crate) integration_sends: tokio::sync::Semaphore,
    /// Schema migrations in progress (or finished), per tessellation.
    pub(crate) schema_jobs: std::sync::Mutex<HashMap<String, schemas::MigrationStatus>>,
    /// Running stream sources and destinations (see `crate::streams`).
    pub stream_tasks: crate::streams::StreamTasks,
    /// Monotonic IDs for stream messages.
    pub(crate) stream_ids: std::sync::Mutex<ulid::Generator>,
    /// Query shapes, for the query advisor.
    pub query_stats: crate::advisor::QueryStats,
    /// Serializes upserts, so two can't both insert the same key.
    pub(crate) upsert_lock: Mutex<()>,
    pub(crate) reads_total: AtomicU64,
    pub(crate) writes_total: AtomicU64,
    pub(crate) queries_total: AtomicU64,
    /// Recent metrics samples, for charts.
    pub history: crate::metrics::MetricsHistory,
    /// Committed changes, for `/changes`, replication, and plugins.
    pub changes: crate::changes::ChangeFeed,
    /// Secondary indexes (contents in memory). Never held across an await.
    pub(crate) indexes: std::sync::RwLock<crate::index::Indexes>,
    /// The Overseer's API endpoint, when this hex is a replica (for error messages).
    pub overseer_endpoint: std::sync::RwLock<Option<String>>,
    /// What this hex's replication is doing.
    pub replication: std::sync::Mutex<crate::replication::ReplicationStatus>,
    /// Shared by signed peer calls made with this engine's TLS configuration.
    pub(crate) peer_http: tokio::sync::OnceCell<reqwest::Client>,
    /// The history this hex took over as Overseer, if it was promoted (see `crate::replication`).
    pub(crate) continuation: std::sync::RwLock<Option<crate::replication::Continuation>>,
    /// As a replica: the Overseer's history and position it last applied, with
    /// this hex's own position right after (taken when it's promoted).
    pub(crate) replica_position: std::sync::Mutex<Option<crate::replication::Continuation>>,
    /// Malware scanning of uploads (`files.scan`; None when it's off).
    pub(crate) scanner: Option<Arc<crate::scan::Scanner>>,
    /// The scanner with the lattice's shared ClamAV, by its address (`files.clamav_address`).
    pub(crate) shared_scanner: std::sync::Mutex<Option<(String, Arc<crate::scan::Scanner>)>>,
    /// Rescans of stored files (see `files::spawn_rescan_task`).
    pub(crate) rescan: std::sync::Mutex<files::RescanProgress>,
    pub(crate) rescan_now: tokio::sync::Notify,
    /// A sliced replica's recent changes of every slice (see replication).
    pub recent_changes: std::sync::Mutex<crate::replication::RecentChanges>,
    /// Loaded plugins and their delivery state.
    pub plugins: crate::plugins::PluginRegistry,
    /// Failed sign-ins, for throttling.
    pub login_throttle: crate::auth::LoginThrottle,
    /// Keys that authenticate hexes to each other.
    pub lattice_keys: crate::network::lattice_auth::LatticeKeys,
    /// Seals masked fields in memory (see `crate::sealed`).
    pub(crate) sealer: crate::sealed::Sealer,
    pub(crate) seal_policy: std::sync::RwLock<Arc<crate::sealed::SealPolicy>>,
    /// AI calls running on this hex (`ai.max_concurrent_calls`).
    pub(crate) ai_gate: crate::ai::AiGate,
    /// Active peers as last counted (`check_quorum` falls back on it when the peer list is busy).
    pub(crate) active_peers_seen: std::sync::atomic::AtomicUsize,
    /// The candidate this hex last voted for to lead its partition, and until when
    /// it votes for no other (`discovery::grant_vote`).
    pub(crate) vote: std::sync::Mutex<Option<(String, std::time::Instant)>>,
    /// Cuts across partitions (see `engine::cuts`).
    pub(crate) cuts: cuts::Cuts,
    /// A role change committed but its seal-policy refresh not yet run (its request went away).
    pub(crate) seal_refresh_pending: std::sync::atomic::AtomicBool,
    /// The next policy refresh also seals what WAL replay put in the hex.
    seal_pending: std::sync::atomic::AtomicBool,
    /// Documents waiting to be embedded for vector indexes (see `vectors`).
    pub(crate) embeddings: vectors::EmbedState,
    /// Makes tokens for tokenized fields (see `crate::tokens`).
    pub(crate) token_key: std::sync::RwLock<crate::tokens::TokenKey>,
    /// The OpenID Connect provider's keys and verified access tokens (see `crate::oauth`).
    pub(crate) oauth: crate::oauth::OAuth,
    /// Nonces of discovery hellos and replication requests already seen.
    pub lattice_nonces: crate::network::lattice_auth::NonceCache,
    /// Bumped by every change to stored data (the role cache keys on it).
    generation: AtomicU64,
    /// Per-tessellation write generations and document counts (see `reads`).
    counts: std::sync::Mutex<reads::Counts>,
    /// Trigger run status on this hex, and the trigger list (by `_triggers` generation).
    pub(crate) trigger_status: std::sync::Mutex<HashMap<String, crate::triggers::TriggerStatus>>,
    pub(crate) trigger_cache: std::sync::Mutex<Option<(u64, Arc<Vec<crate::triggers::Trigger>>)>>,
    stats_cache: std::sync::Mutex<HashMap<String, reads::CachedStats>>,
    doc_cache: reads::DocCache,
    /// The storage key ring (for encrypted metadata files).
    pub(crate) keys: Arc<crate::crypt::KeyRing>,
    /// Binary file content (see `crate::blobs`).
    pub(crate) blobs: Arc<crate::blobs::BlobStore>,
    /// Files waiting for metadata extraction.
    pub(crate) extract_queue: files::ExtractQueue,
    /// Files waiting for AI tagging or thumbnails.
    pub(crate) ai_queue: files::ai_files::AiQueue,
    /// Upload quota usage per user (see `files::quotas`).
    pub(crate) quota_cache: files::quotas::QuotaCache,
    /// Queue state on the Overseer (see `crate::queues`).
    pub(crate) queues: crate::queues::Queues,
    /// Copying file content from other hexes.
    pub(crate) file_sync: files::FileSync,
    /// The last TOTP step each user signed in with on this hex (replay protection
    /// that also works on replicas, which can't write it to the user record).
    pub(crate) mfa_steps: std::sync::Mutex<HashMap<Ulid, i64>>,
    /// Names this data directory's sequence of changes (see `Catalog::history_id`).
    history_id: String,
    /// Settings that can change while running (see `crate::settings`).
    live: std::sync::RwLock<crate::settings::LiveSettings>,
    /// The lattice configuration in effect (see `crate::lattice_config`).
    pub(crate) lattice_config: crate::lattice_config::LatticeConfigState,
    /// The partition map this hex routes by (see `crate::partitioning`).
    pub(crate) partitions: crate::partitioning::PartitionState,
    /// Documents held by prepared cross-partition transactions (see `prepared`).
    pub(crate) prepared: prepared::PreparedState,
    /// Live coordinators collecting the versions returned by their participants.
    coordinating: std::sync::Mutex<std::collections::HashSet<Ulid>>,
    /// Bytes the data directory uses (refreshed by the metrics task and after flushes).
    pub(crate) disk_used: AtomicU64,
    /// Set once indexes are loaded at startup; snapshots are saved only after.
    pub(crate) indexes_loaded: std::sync::atomic::AtomicBool,
    /// How far each replica has applied this hex's changes (from its polls).
    pub(crate) replica_progress: std::sync::Mutex<HashMap<String, replica::Progress>>,
    /// Woken when a replica reports progress (writes waiting for acks).
    pub(crate) progress_notify: tokio::sync::Notify,
    /// Role permissions, with the generation they were read at.
    pub(crate) role_cache: std::sync::Mutex<Option<(u64, Arc<crate::auth::RoleDefinitions>)>>,
}

const MAX_WRITE_RETRIES: usize = 16;

#[cfg(test)]
#[path = "review_regressions.rs"]
mod review_regressions;

/// An Overseer in a fresh temporary directory, for in-crate tests. Returns the
/// engine and the directory (delete it when done).
#[cfg(test)]
pub(crate) async fn test_engine() -> (HexDBEngine, PathBuf) {
    test_engine_with(|_| {}).await
}

/// A test engine with some of its configuration changed.
#[cfg(test)]
pub(crate) async fn test_engine_with(change: impl FnOnce(&mut HexConfig)) -> (HexDBEngine, PathBuf) {
    let dir = std::env::temp_dir().join(format!("hexdb-engine-test-{}", Ulid::generate()));
    let mut config = HexConfig::default();
    change(&mut config);
    config.storage.path = dir.join("data").to_string_lossy().into_owned();
    config.storage.encryption_key = "base64:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into();
    let keys = Arc::new(crate::crypt::KeyRing::new(&[7u8; 32], &[]));
    let identity = HexIdentity { id: Ulid::generate(), name: "Test".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
    let engine = HexDBEngine::open(config, identity, keys).await.expect("a test engine");
    (engine, dir)
}
/// The saved metrics history in the data directory.
const METRICS_FILE: &str = "metrics-history.hxe";
/// The query advisor's saved statistics.
const QUERY_STATS_FILE: &str = "query-stats.hxe";


impl HexDBEngine {
    /// Open (or create) the storage directory, recover from SSTables and the
    /// WAL, and start the WAL writer. Anything recovered from the WAL is flushed
    /// to SSTables before this returns.
    pub async fn open(config: HexConfig, identity: HexIdentity, keys: Arc<crate::crypt::KeyRing>) -> Result<Self> {
        let storage_dir = config.storage_dir();
        let wal_dir = storage_dir.join("wal");
        // Before anything is read: stored documents may hold sealed fields.
        let sealer = crate::sealed::Sealer::new(&config.lattice_keys()?);
        std::fs::create_dir_all(&storage_dir)
            .with_context(|| format!("Failed to create {}", storage_dir.display()))?;
        let scanner = crate::scan::Scanner::from_config(&config.files.scan).context("files.scan")?.map(Arc::new);

        let legacy = wal::legacy_wal_files(&storage_dir);
        if !legacy.is_empty() {
            bail!(
                "Found WAL files from an older HexDB build in {} ({}). This build can't read them; move them out of the data directory to start.",
                storage_dir.display(),
                legacy.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect::<Vec<_>>().join(", ")
            );
        }

        let level = config.compression.compression_level;
        let mut catalog = Catalog::load(&storage_dir, &keys)?.unwrap_or_default();
        let sst = SstStore::open(&storage_dir, level, keys.clone())?;
        let mut history_created = false;
        if catalog.history_id.is_empty() {
            catalog.history_id = Ulid::generate().to_string();
            history_created = true;
        }
        let history_id = catalog.history_id.clone();
        // Remember the lattice name (generated or configured) for the next start.
        let lattice_changed = !config.network.lattice_name.is_empty() && catalog.lattice_name != config.network.lattice_name;
        if lattice_changed {
            catalog.lattice_name = config.network.lattice_name.clone();
        }
        // Remember who we are (ID and name) so the next start is the same hex.
        let id_text = identity.id.to_string();
        let identity_changed = catalog.hex_id != id_text || catalog.hex_name != identity.name;
        if identity_changed {
            catalog.hex_id = id_text;
            catalog.hex_name = identity.name.clone();
        }
        // The key that names chunks in the chunk store.
        let content_key_created = catalog.content_key.is_empty();
        if content_key_created {
            catalog.content_key = hex::encode(crate::crypt::random_bytes(32));
        }
        // The tokenization key: kept from the data's creation, never re-derived
        // from a rotated key.
        let token_key_created = catalog.token_key.is_empty();
        if token_key_created {
            catalog.token_key = hex::encode(crate::tokens::TokenKey::derive(&config.lattice_key()?));
        }
        let token_key = std::sync::RwLock::new(crate::tokens::TokenKey::from_bytes(
            hex::decode(&catalog.token_key)
                .ok()
                .and_then(|k| k.try_into().ok())
                .ok_or_else(|| anyhow!("The catalog's tokenization key is corrupt."))?,
        ));
        let content_key: [u8; 32] = hex::decode(&catalog.content_key)
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| anyhow!("The catalog's content key is corrupt."))?;
        if !config.files.vertex_paths.is_empty() && config.files.vertex_paths.len() != crate::hex::VERTEX_COUNT {
            bail!("files.vertex_paths must list exactly {} directories (one per vertex), or none.", crate::hex::VERTEX_COUNT);
        }
        let blobs = Arc::new(crate::blobs::BlobStore::open(
            &config.blob_dirs(),
            keys.clone(),
            content_key,
            level,
            (config.files.cache_mb as usize).saturating_mul(1024 * 1024),
        )?);

        // Clean up tables left behind by a drop that was interrupted.
        for (tess, &dropped_seq) in &catalog.dropped {
            sst.purge_dropped(tess, dropped_seq).await?;
        }
        // Register tessellations found on disk but missing from the catalog.
        let mut catalog_changed = history_created || lattice_changed || identity_changed || content_key_created || token_key_created;
        for tess in sst.tessellations().await {
            if !catalog.tessellations.contains_key(&tess) {
                catalog.tessellations.insert(
                    tess.clone(),
                    TessellationInfo { kind: Catalog::default_kind(&tess).into(), created: jiff::Timestamp::now().as_millisecond(), indexes: Vec::new(), schemas: Vec::new(), pending_schema: None, quota: None },
                );
                catalog_changed = true;
            }
        }

        // Replay the WAL.
        let mut records = Vec::new();
        let replay = wal::replay(&wal_dir, &keys, |r| records.push(r))?;
        if replay.corrupt_records > 0 {
            bail!(
                "{} WAL record(s) in {} could not be decrypted or decoded. This usually means storage.encryption_key changed without the old key being added to storage.previous_encryption_keys. HexDB will not start, so the records aren't discarded.",
                replay.corrupt_records,
                wal_dir.display()
            );
        }

        let mut hex = Hex::new();
        let mut applied = 0usize;
        for (seq, op) in records.into_iter().flat_map(WalRecord::into_ops) {
            let (tess, id) = match &op {
                WalOp::Put(doc) => (doc.tessellation.clone(), doc.id),
                WalOp::Delete { tessellation, id } => (tessellation.clone(), *id),
                WalOp::Batch(_) => {
                    warn!("⚠️ Skipping a nested WAL batch at sequence {}.", seq);
                    continue;
                }
            };
            if catalog.dropped.get(&tess).is_some_and(|&d| seq <= d) {
                continue;
            }
            if sst.seq_of(&tess, &id).await.is_some_and(|s| s >= seq) {
                continue;
            }
            let key = DocKey::new(&tess, id);
            if hex.meta(&key).is_some_and(|m| m.seq >= seq) {
                continue;
            }
            match op {
                WalOp::Put(doc) => hex.put(&key, seq, doc.ttl, &serde_json::to_vec(&doc)?, true),
                WalOp::Delete { .. } => hex.put_tombstone(&key, seq, true),
                WalOp::Batch(_) => unreachable!(),
            }
            if !catalog.tessellations.contains_key(&tess) {
                catalog.tessellations.insert(
                    tess.clone(),
                    TessellationInfo { kind: Catalog::default_kind(&tess).into(), created: jiff::Timestamp::now().as_millisecond(), indexes: Vec::new(), schemas: Vec::new(), pending_schema: None, quota: None },
                );
                catalog_changed = true;
            }
            applied += 1;
        }
        // Also rewrite a plaintext catalog (earlier builds) or one under a previous key.
        if catalog_changed || Catalog::needs_rewrite(&storage_dir, &keys) {
            catalog.save(&storage_dir, &keys)?;
        }

        let next_seq = sst
            .max_seq()
            .await
            .max(replay.max_seq)
            .max(catalog.max_dropped_seq())
            + 1;
        let wal_floor = wal::list_segments(&wal_dir)?
            .first()
            .map(|(seq, _)| *seq)
            .unwrap_or(next_seq);

        info!(
            "🔁 Recovered {} of {} WAL record(s) from {} segment(s){}. Next sequence number: {}.",
            applied,
            replay.records,
            replay.segments,
            if replay.torn_tails > 0 { format!(", ignoring {} incomplete record(s)", replay.torn_tails) } else { String::new() },
            next_seq
        );

        let wal = WalWriter::start(&wal_dir, &keys, level, config.storage.wal_sync, next_seq)?;
        let ram_budget = (config.memory.ram_mb as usize).saturating_mul(1024 * 1024).max(1024 * 1024);

        let login_throttle = crate::auth::LoginThrottle::new(config.security.max_failed_logins, config.security.lockout_minutes);
        let lattice_keys = crate::network::lattice_auth::LatticeKeys::with_previous(&config.lattice_keys()?);
        let live_settings = crate::settings::LiveSettings::from_config(&config);
        let prepare_timeout = std::time::Duration::from_millis(config.partitioning.prepare_timeout_ms.max(100));
        let integration_concurrency = config.integrations.concurrency.clamp(1, 64);
        // Providers' adapters; tests replace them with simulated ones.
        let slack: Arc<dyn crate::integrations::DeliveryAdapter> = Arc::new(crate::integrations::slack::SlackAdapter::new(&config.integrations));
        let integration_adapters = HashMap::from([("slack".to_string(), slack)]);
        let engine = HexDBEngine {
            id: identity.id,
            name: identity.name,
            role: std::sync::RwLock::new(identity.hex_type),
            version: env!("CARGO_PKG_VERSION").to_string(),
            start_datetime: UtcTime::now(),
            peers: Arc::new(Mutex::new(Vec::new())),
            identity_cache: std::sync::RwLock::new(None),
            learned_peers: std::sync::Mutex::new(std::collections::HashMap::new()),
            config,
            storage_dir,
            wal_dir,
            state: Mutex::new(EngineState { hex, next_seq }),
            sst,
            catalog: std::sync::Mutex::new(catalog),
            wal,
            flush_lock: Mutex::new(()),
            file_gc_lock: Mutex::new(()),
            continuous: Default::default(),
            audit_chain: Default::default(),
            audit_archive: Default::default(),
            geoip: Default::default(),
            access_log: Default::default(),
            flush_needed: Notify::new(),
            wal_floor: AtomicU64::new(wal_floor),
            ram_budget,
            flush_threshold: ram_budget / 4,
            inflight: std::sync::Mutex::new(std::collections::HashSet::new()),
            users_lock: Mutex::new(()),
            integrations_lock: Mutex::new(()),
            mcp_sign_ins: Default::default(),
            mcp_outbound: Default::default(),
            mcp_tokens: Default::default(),
            mcp_recent: Default::default(),
            integration_capture: Default::default(),
            integration_refresh_pending: Default::default(),
            integration_missed: AtomicU64::new(0),
            integration_captured: tokio::sync::Notify::new(),
            integration_dispatch: tokio::sync::Notify::new(),
            integration_imports: tokio::sync::Notify::new(),
            integration_states: Default::default(),
            integration_rescan: Default::default(),
            integration_schedule: Default::default(),
            integration_sending: Default::default(),
            integration_paced: Default::default(),
            integration_adapters: std::sync::RwLock::new(integration_adapters),
            integration_fresh: Default::default(),
            integration_sends: tokio::sync::Semaphore::new(integration_concurrency),
            upsert_lock: Mutex::new(()),
            query_stats: Default::default(),
            stream_tasks: Default::default(),
            stream_ids: std::sync::Mutex::new(ulid::Generator::new()),
            schema_jobs: std::sync::Mutex::new(HashMap::new()),
            reads_total: AtomicU64::new(0),
            writes_total: AtomicU64::new(0),
            queries_total: AtomicU64::new(0),
            history: crate::metrics::MetricsHistory::default(),
            changes: crate::changes::ChangeFeed::new(next_seq, crate::changes::CHANGE_HISTORY),
            indexes: std::sync::RwLock::new(crate::index::Indexes::default()),
            overseer_endpoint: std::sync::RwLock::new(None),
            replication: std::sync::Mutex::new(crate::replication::ReplicationStatus::default()),
            peer_http: tokio::sync::OnceCell::new(),
            continuation: std::sync::RwLock::new(None),
            replica_position: std::sync::Mutex::new(None),
            scanner: scanner.clone(),
            shared_scanner: std::sync::Mutex::new(None),
            rescan: Default::default(),
            rescan_now: tokio::sync::Notify::new(),
            recent_changes: std::sync::Mutex::new(crate::replication::RecentChanges::default()),
            plugins: crate::plugins::PluginRegistry::default(),
            login_throttle,
            lattice_keys,
            sealer,
            seal_policy: Default::default(),
            ai_gate: Default::default(),
            active_peers_seen: std::sync::atomic::AtomicUsize::new(0),
            vote: Default::default(),
            cuts: Default::default(),
            seal_refresh_pending: std::sync::atomic::AtomicBool::new(false),
            seal_pending: std::sync::atomic::AtomicBool::new(true),
            embeddings: Default::default(),
            token_key,
            oauth: crate::oauth::OAuth::default(),
            lattice_nonces: crate::network::lattice_auth::NonceCache::default(),
            generation: AtomicU64::new(0),
            counts: std::sync::Mutex::new(reads::Counts::default()),
            trigger_status: Default::default(),
            trigger_cache: Default::default(),
            stats_cache: std::sync::Mutex::new(HashMap::new()),
            doc_cache: reads::DocCache::new(ram_budget / 4),
            keys: keys.clone(),
            blobs,
            extract_queue: Default::default(),
            ai_queue: Default::default(),
            quota_cache: Default::default(),
            queues: Default::default(),
            file_sync: Default::default(),
            role_cache: std::sync::Mutex::new(None),
            history_id,
            indexes_loaded: std::sync::atomic::AtomicBool::new(false),
            live: std::sync::RwLock::new(live_settings),
            lattice_config: Default::default(),
            partitions: Default::default(),
            prepared: prepared::PreparedState::with_timeout(prepare_timeout),
            coordinating: Default::default(),
            disk_used: AtomicU64::new(0),
            replica_progress: std::sync::Mutex::new(HashMap::new()),
            progress_notify: tokio::sync::Notify::new(),
            mfa_steps: std::sync::Mutex::new(HashMap::new()),
        };

        // Move recovered writes into SSTables and retire the old WAL segments.
        if replay.segments > 0 {
            engine.flush().await.context("Failed to flush recovered WAL records")?;
        }
        engine.refresh_seal_policy().await;
        // The configuration first: vector indexes need the embedding model.
        engine.refresh_lattice_config().await;
        engine.refresh_partition_map().await;
        engine.refresh_integration_capture().await;
        engine.rebuild_indexes().await?;
        engine.load_metrics_history();
        engine.refresh_disk_usage().await;
        // Tesseract and ffmpeg, when installed (files.tesseract, files.ffmpeg); never HexDB's own files.
        if engine.config.files.extract {
            crate::tools::detect(&engine.config.files, crate::plugins::protected_paths(&engine)).await;
        }
        // Say at startup if TypeScript functions can't run (they need Node.js 22.6 or later).
        if engine.config.functions.scripts {
            let node = engine.config.functions.node.clone();
            tokio::spawn(async move { crate::functions::check_node(&node).await });
        }
        // Look for a ClamAV (clamd = "auto") without holding up the start; say loudly
        // if uploads will be scanned by the built-in rules only.
        if let Some(scanner) = scanner {
            tokio::spawn(async move {
                scanner.clamd().await;
                if let Some(warning) = scanner.warning() {
                    warn!("⚠️ Malware scanning: {}", warning);
                }
            });
        } else {
            warn!("⚠️ Malware scanning is off (files.scan.enabled = false): uploads aren't scanned.");
        }

        Ok(engine)
    }

    /// The storage key ring.
    pub fn keys(&self) -> Arc<crate::crypt::KeyRing> {
        self.keys.clone()
    }

    /// The configuration as the config file (and environment) give it now,
    /// without the runtime overrides.
    pub fn file_config(&self) -> HexConfig {
        crate::config::load_config_from(self.config.source.as_deref()).unwrap_or_default()
    }

    /// The current live settings.
    pub fn live(&self) -> crate::settings::LiveSettings {
        self.live.read().unwrap().clone()
    }

    /// Replace the live settings (after `PUT /settings`).
    pub fn set_live(&self, settings: crate::settings::LiveSettings) {
        *self.live.write().unwrap() = settings;
    }

    /// Measure the data directory again.
    pub async fn refresh_disk_usage(&self) {
        let dir = self.storage_dir.clone();
        if let Ok(bytes) = tokio::task::spawn_blocking(move || dir_size(&dir)).await {
            self.disk_used.store(bytes, Ordering::Relaxed);
        }
    }

    /// Bytes the data directory used at the last measurement.
    pub fn disk_used_bytes(&self) -> u64 {
        self.disk_used.load(Ordering::Relaxed)
    }

    /// This hex's current lattice role.
    pub fn role(&self) -> String {
        self.role.read().unwrap().clone()
    }

    /// Change this hex's lattice role (after an election).
    pub fn set_role(&self, role: &str) {
        // Another hex may have stored audit events while this one had another role.
        if self.role() != role {
            self.audit_chain.new_generation();
        }
        // A sliced replica becoming the Overseer has only part of the data:
        // it takes no requests until it has collected the rest (see replication).
        if role == crate::network::discovery::ROLE_OVERSEER {
            // What this hex promised as a replica is in storage; the set is read from it
            // before the first write as the Overseer.
            if self.role() != role {
                self.prepared.invalidate();
            }
            let owned = self.owned_slices();
            let mut status = self.replication.lock().unwrap();
            if status.slices_held & owned != owned && status.rebuilding.is_none() {
                status.rebuilding = Some("This hex just became the Overseer and is collecting slices from the other hexes; try again shortly.".into());
            }
        } else {
            // No longer the Overseer: a collection it had started is another hex's job now.
            let mut status = self.replication.lock().unwrap();
            status.rebuilding = None;
            status.waiting_for.clear();
        }
        // A replica becoming the Overseer continues the history it followed, from
        // exactly where it is: taken before it can accept a write as the Overseer.
        if role == crate::network::discovery::ROLE_OVERSEER && self.role() != role {
            let position = self.replica_position.lock().unwrap().take();
            if let Some(position) = position.filter(|p| p.source_id != self.history_id()) {
                // A split partition has elected a successor. Its sequence numbers
                // start in a different history and cannot order the two histories.
                if !self.partition_map().is_single() {
                    let mut status = self.replication.lock().unwrap();
                    status.history_generation = status.history_generation.saturating_add(1);
                }
                *self.continuation.write().unwrap() = Some(position);
            }
        }
        let previous = std::mem::replace(&mut *self.role.write().unwrap(), role.to_string());
        // A hex that (re)gains leadership reloads queue state another Overseer may have changed.
        if previous != role {
            self.mcp_outbound.stop();
            self.mcp_sign_ins.clear();
            self.mcp_tokens.clear();
            self.queues.reset();
        }
    }

    /// Picks a random name for the Hex from the provided list of names.
    pub fn pick_random_name(names: &[String]) -> Option<String> {
        let mut rng = rand::rng();
        names.choose(&mut rng).cloned()
    }

    /// Signalled when enough unflushed data has accumulated to warrant a flush.
    pub fn flush_needed(&self) -> &Notify {
        &self.flush_needed
    }

    // -----------------------------------------------------------------------
    // Tessellations
    // -----------------------------------------------------------------------

    /// All tessellations as (name, kind).
    pub fn tessellations(&self) -> Vec<(String, String)> {
        self.catalog
            .lock()
            .unwrap()
            .tessellations
            .iter()
            .map(|(name, info)| (name.clone(), info.kind.clone()))
            .collect()
    }

    pub fn tessellation_exists(&self, name: &str) -> bool {
        self.catalog.lock().unwrap().tessellations.contains_key(name)
    }

    /// Catalog details for one tessellation.
    /// The fields a tessellation's full-text index covers, if it has one.
    pub fn text_index_fields(&self, tess: &str) -> Option<Vec<String>> {
        self.indexes.read().unwrap().text_index(tess).map(|(fields, _)| fields)
    }

    pub fn tessellation_info(&self, name: &str) -> Option<TessellationInfo> {
        self.catalog.lock().unwrap().tessellations.get(name).cloned()
    }

    /// All tessellations with their catalog details, ordered by name.
    pub fn tessellation_details(&self) -> Vec<(String, TessellationInfo)> {
        self.catalog
            .lock()
            .unwrap()
            .tessellations
            .iter()
            .map(|(name, info)| (name.clone(), info.clone()))
            .collect()
    }

    /// True for tessellations managed by HexDB itself (users, roles, idempotency
    /// records). The generic document API must not read or write them.
    pub fn is_system_tessellation(&self, name: &str) -> bool {
        name.starts_with('_')
            || Catalog::default_kind(name) == "system"
            || self.tessellation_info(name).is_some_and(|info| info.kind == "system")
    }

    /// Save the metrics history and the query advisor's statistics
    /// (encrypted) to the data directory.
    pub fn save_metrics_history(&self) -> Result<()> {
        let bytes = serde_json::to_vec(&self.history.all())?;
        crate::crypt::write_sealed_file(&self.storage_dir.join(METRICS_FILE), &self.keys, &bytes)?;
        let stats = serde_json::to_vec(&self.query_stats.snapshot())?;
        crate::crypt::write_sealed_file(&self.storage_dir.join(QUERY_STATS_FILE), &self.keys, &stats)
    }

    /// Load the saved metrics history, and continue the operation counters
    /// from the newest sample so rates stay continuous across restarts. Also
    /// load the query advisor's statistics.
    fn load_metrics_history(&self) {
        match crate::crypt::read_sealed_file(&self.storage_dir.join(QUERY_STATS_FILE), &self.keys) {
            Ok(Some(bytes)) => match serde_json::from_slice(&bytes) {
                Ok(saved) => self.query_stats.restore(saved),
                Err(e) => warn!("Ignoring unreadable query statistics: {}", e),
            },
            Ok(None) => {}
            Err(e) => warn!("Ignoring unreadable query statistics: {:#}", e),
        }
        match crate::crypt::read_sealed_file(&self.storage_dir.join(METRICS_FILE), &self.keys) {
            Ok(Some(bytes)) => match serde_json::from_slice::<Vec<crate::metrics::MetricsSample>>(&bytes) {
                Ok(samples) => {
                    self.history.restore(samples);
                    if let Some(last) = self.history.last() {
                        self.reads_total.store(last.reads_total, Ordering::Relaxed);
                        self.writes_total.store(last.writes_total, Ordering::Relaxed);
                        self.queries_total.store(last.queries_total, Ordering::Relaxed);
                    }
                }
                Err(e) => warn!("Ignoring an unreadable metrics history: {}", e),
            },
            Ok(None) => {}
            Err(e) => warn!("Ignoring the metrics history: {:#}", e),
        }
    }

    /// SSTables not encrypted with the current key.
    pub async fn sst_files_needing_rewrite(&self) -> usize {
        self.sst.files_needing_rewrite().await
    }

    /// True if this hex accepts writes (it is the Overseer of its lattice).
    /// Why this hex can't serve data right now, while it rebuilds after becoming the Overseer.
    pub fn rebuilding(&self) -> Option<String> {
        self.replication.lock().unwrap().rebuilding.clone()
    }

    /// True for a replica that keeps only some slices: it can't answer queries itself.
    pub fn is_partial_replica(&self) -> bool {
        let owned = self.owned_slices();
        !self.is_writable() && self.replication.lock().unwrap().slices_held & owned != owned
    }

    /// True if documents of this tessellation are sliced (user data; system tessellations never are).
    pub fn is_sliced_tessellation(&self, tess: &str) -> bool {
        !tess.starts_with('_') && !self.is_system_tessellation(tess)
    }

    /// True for the lattice's AI hex (`identity.role = "oracle"`), which keeps no user data.
    pub fn is_oracle(&self) -> bool {
        self.role() == crate::network::discovery::ROLE_ORACLE
    }

    pub fn is_writable(&self) -> bool {
        self.role() == crate::network::discovery::ROLE_OVERSEER
    }

    /// Fail with `EngineError::ReadOnly` unless this hex accepts writes.
    pub fn ensure_writable(&self) -> Result<()> {
        if self.is_writable() {
            if let Some(note) = self.rebuilding() {
                return Err(EngineError::Unavailable(note).into());
            }
            if crate::updates::stepping_down() {
                return Err(EngineError::SteppingDown(crate::updates::STEPPING_DOWN_MESSAGE.into()).into());
            }
            return self.check_quorum();
        }
        let overseer = self.overseer_endpoint.read().unwrap().clone();
        Err(EngineError::ReadOnly(match overseer {
            Some(endpoint) => format!(
                "This hex is {} (a read-only replica). Send writes to the Overseer at http://{}.",
                crate::network::discovery::a_role(&self.role()),
                endpoint
            ),
            None => format!("This hex is {} (a read-only replica) and no Overseer is reachable right now; try again shortly.", crate::network::discovery::a_role(&self.role())),
        })
        .into())
    }

    /// Read a document from a system tessellation (`None` if the tessellation
    /// or document doesn't exist).
    pub(crate) async fn get_system_document(&self, tess: &str, id: Ulid) -> Result<Option<Document>> {
        if !self.tessellation_exists(tess) {
            return Ok(None);
        }
        Ok(self.read_latest(&DocKey::new(tess, id)).await?.0)
    }

    /// Write a document into a system tessellation (created if missing).
    /// `ttl` is an expiry in epoch milliseconds. Only on the Overseer.
    /// Waits for the commit in progress (if any) to finish: commits hold this lock while
    /// they check and append, so any commit that started before returns first.
    pub(crate) async fn commit_barrier(&self) {
        drop(self.state.lock().await);
    }

    pub(crate) async fn put_system_document(&self, tess: &str, id: Ulid, data: serde_json::Value, ttl: Option<i64>) -> Result<()> {
        self.ensure_writable()?;
        self.ensure_system_tessellation(tess)?;
        let fields = crate::document::infer_fields_from_json(&data);
        let doc = Document { id, tessellation: tess.to_string(), data: fields, ttl };
        let item = writes::BatchItem { key: DocKey::new(tess, id), op: WalOp::Put(doc), expected_seq: None };
        self.commit(vec![item]).await.map(|_| ())
    }

    /// Delete a document from a system tessellation.
    /// Write several documents to a system tessellation in one commit.
    pub(crate) async fn put_system_documents(&self, tess: &str, docs: Vec<Document>) -> Result<()> {
        self.ensure_writable()?;
        self.ensure_system_tessellation(tess)?;
        let items = docs
            .into_iter()
            .map(|doc| writes::BatchItem { key: DocKey::new(tess, doc.id), op: WalOp::Put(doc), expected_seq: None })
            .collect();
        self.commit(items).await.map(|_| ())
    }

    /// Review-only fault injection: suspend the WAL writer until the returned sender sends.
    #[cfg(test)]
    pub(crate) async fn pause_wal_for_review(&self) -> std::sync::mpsc::Sender<()> {
        self.wal.pause_for_review().await
    }

    /// Write documents to system tessellations and delete others, all in one commit
    /// (so all of it happens or none of it does).
    pub(crate) async fn commit_system(&self, puts: Vec<Document>, deletes: Vec<(String, Ulid)>) -> Result<()> {
        self.ensure_writable()?;
        let mut items = Vec::with_capacity(puts.len() + deletes.len());
        for (tess, id) in deletes {
            if self.tessellation_exists(&tess) {
                items.push(writes::BatchItem { key: DocKey::new(&tess, id), op: WalOp::Delete { tessellation: tess.clone(), id }, expected_seq: None });
            }
        }
        for doc in puts {
            self.ensure_system_tessellation(&doc.tessellation)?;
            items.push(writes::BatchItem { key: DocKey::new(&doc.tessellation, doc.id), op: WalOp::Put(doc), expected_seq: None });
        }
        self.commit(items).await.map(|_| ())
    }

    pub(crate) async fn delete_system_document(&self, tess: &str, id: Ulid) -> Result<()> {
        self.ensure_writable()?;
        if !self.tessellation_exists(tess) {
            return Ok(());
        }
        let op = WalOp::Delete { tessellation: tess.to_string(), id };
        let item = writes::BatchItem { key: DocKey::new(tess, id), op, expected_seq: None };
        self.commit(vec![item]).await.map(|_| ())
    }

    /// Create a system tessellation if missing, bypassing user-facing name rules.
    pub(crate) fn ensure_system_tessellation(&self, name: &str) -> Result<()> {
        let mut catalog = self.catalog.lock().unwrap();
        if !catalog.tessellations.contains_key(name) {
            catalog.tessellations.insert(
                name.to_string(),
                TessellationInfo { kind: "system".into(), created: jiff::Timestamp::now().as_millisecond(), indexes: Vec::new(), schemas: Vec::new(), pending_schema: None, quota: None },
            );
            self.save_catalog(&catalog)?;
        }
        Ok(())
    }

    /// Create a tessellation. Returns false if it already exists. User
    /// tessellations can only be created on the Overseer.
    pub fn create_tessellation(&self, name: &str, kind: &str) -> Result<bool> {
        if kind == "user" || kind == crate::files::FILES_KIND {
            self.ensure_writable()?;
            // Names that became API routes later. Unlike the older reserved
            // names they're refused only for new tessellations, so data an
            // earlier version stored under them stays writable.
            if crate::catalog::NEW_ROUTE_NAMES.iter().any(|r| r.eq_ignore_ascii_case(name)) && !self.tessellation_exists(name) {
                return Err(EngineError::Invalid(format!("'{}' is reserved and can't be used as a new tessellation name.", name)).into());
            }
        }
        self.create_tessellation_unchecked(name, kind)
    }

    /// Create a tessellation without the write guard (replication).
    pub(crate) fn create_tessellation_unchecked(&self, name: &str, kind: &str) -> Result<bool> {
        validate_tessellation_name(name).map_err(|e| EngineError::Invalid(e.to_string()))?;
        let mut catalog = self.catalog.lock().unwrap();
        if let Some(existing) = catalog.find_case_insensitive(name) {
            if existing == name {
                return Ok(false);
            }
            return Err(EngineError::Conflict(format!(
                "Tessellation '{}' conflicts with existing tessellation '{}' (names are case-insensitive).",
                name, existing
            ))
            .into());
        }
        catalog.tessellations.insert(
            name.to_string(),
            TessellationInfo { kind: kind.to_string(), created: jiff::Timestamp::now().as_millisecond(), indexes: Vec::new(), schemas: Vec::new(), pending_schema: None, quota: None },
        );
        self.save_catalog(&catalog)?;
        info!("🧩 Created tessellation '{}' ({}).", name, kind);
        Ok(true)
    }

    fn ensure_tessellation(&self, name: &str) -> Result<()> {
        if !self.tessellation_exists(name) {
            self.create_tessellation(name, Catalog::default_kind(name))?;
        }
        Ok(())
    }

    /// Delete a tessellation and all of its documents. Returns false if it doesn't exist.
    pub async fn delete_tessellation(&self, name: &str) -> Result<bool> {
        self.ensure_writable()?;
        self.check_not_parent(name)?;
        let files = self.tessellation_info(name).is_some_and(|i| i.is_files());
        let deleted = self.delete_tessellation_unchecked(name).await?;
        if deleted && files {
            // Its trashed files go too; garbage collection frees their content.
            self.drop_trash_of(name).await?;
        }
        Ok(deleted)
    }

    /// Delete a tessellation without the write guard (replication).
    pub(crate) async fn delete_tessellation_unchecked(&self, name: &str) -> Result<bool> {
        if !self.tessellation_exists(name) {
            return Ok(false);
        }
        // No flush may write this tessellation's SSTables while it is dropped.
        let _flush = self.flush_lock.lock().await;
        {
            let mut state = self.state.lock().await;
            let drop_seq = state.next_seq;
            state.next_seq += 1;
            state.hex.remove_tessellation(name);
            self.indexes.write().unwrap().by_tessellation.remove(name);
            self.doc_cache.drop_tessellation(name);
            self.query_stats.forget(name);
            self.note_writes(&[name.to_string()], &HashMap::new());

            let saved = {
                let mut catalog = self.catalog.lock().unwrap();
                catalog.tessellations.remove(name);
                catalog.dropped.insert(name.to_string(), drop_seq);
                self.save_catalog(&catalog)
            };
            // The sequence number is used either way; the feed must not stall on it.
            let change = crate::changes::Change {
                created: false,
                origin: None,
                seq: drop_seq,
                timestamp: UtcTime::now(),
                kind: crate::changes::ChangeKind::DropTessellation,
                tessellation: name.to_string(),
                id: None,
                document: None,
                commit_last: 0,
            };
            self.changes.complete(drop_seq, 1, if saved.is_ok() { vec![change] } else { Vec::new() });
            saved?;
        }
        self.sst.drop_tessellation(name).await?;
        info!("🗑️ Deleted tessellation '{}'.", name);
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // Documents
    // -----------------------------------------------------------------------

    /// Fetch a document. Returns `None` for unknown, deleted or expired documents.
    pub async fn get_document(&self, tess: &str, id: &str) -> Result<Option<Document>> {
        let Ok(id) = Ulid::from_string(id) else { return Ok(None) };
        if validate_tessellation_name(tess).is_err() {
            return Ok(None);
        }
        self.reads_total.fetch_add(1, Ordering::Relaxed);
        if self.hides(tess, id) {
            return Ok(None);
        }
        Ok(self.read_latest(&DocKey::new(tess, id)).await?.0)
    }

    /// A document and its version (the sequence number of its newest write).
    /// Pass the version as a transaction's `if_version` for optimistic concurrency.
    pub async fn get_document_versioned(&self, tess: &str, id: &str) -> Result<Option<(Document, u64)>> {
        let Ok(id) = Ulid::from_string(id) else { return Ok(None) };
        if validate_tessellation_name(tess).is_err() {
            return Ok(None);
        }
        self.reads_total.fetch_add(1, Ordering::Relaxed);
        if self.hides(tess, id) {
            return Ok(None);
        }
        let (doc, seq) = self.read_latest(&DocKey::new(tess, id)).await?;
        // The caller's role may not see this document, or some of its fields.
        let scope = self.caller_scope(tess, crate::auth::Action::Read);
        Ok(doc.filter(|d| scope.allows(d)).map(|d| (scope.mask(d), seq)))
    }

    /// Number of visible documents in a tessellation (cached and kept up to
    /// date by commits; see `reads`).
    pub async fn count_documents(&self, tess: &str) -> Result<usize> {
        Ok(self.cached_count(tess).await)
    }

    /// Per-tessellation statistics (cached; see `reads`).
    pub async fn tessellation_stats(&self, tess: &str) -> TessellationStats {
        self.cached_stats(tess).await
    }

    /// Compute statistics by scanning a tessellation's keys. Also returns when
    /// the result goes stale: the earliest TTL among the counted documents.
    async fn compute_stats(&self, tess: &str, now: i64) -> (TessellationStats, i64) {
        let mut stats = TessellationStats::default();
        let mut valid_until = i64::MAX;
        let readable = self.readable_slices(tess);
        for (id, version) in self.versions(tess).await.iter() {
            if !version.visible() || readable.is_some_and(|m| !crate::slicing::holds(m, crate::slicing::slice_of(tess, *id))) {
                continue;
            }
            stats.document_count += 1;
            match version {
                Version::Memory { len, ttl, .. } => {
                    stats.documents_in_memory += 1;
                    stats.sizes.push(*len);
                    if let Some(t) = ttl.filter(|t| *t > now) {
                        valid_until = valid_until.min(t);
                    }
                }
                Version::Disk { len, ttl, .. } => {
                    stats.documents_on_disk_only += 1;
                    stats.sizes.push(*len);
                    if let Some(t) = ttl.filter(|t| *t > now) {
                        valid_until = valid_until.min(t);
                    }
                }
            }
        }
        (stats, valid_until)
    }

    /// The newest version of every document in a tessellation.
    async fn versions(&self, tess: &str) -> HashMap<Ulid, Version> {
        let now = jiff::Timestamp::now().as_millisecond();
        let state = self.state.lock().await;
        let disk = self.sst.latest_entries(tess).await;
        let memory = state.hex.entries_in(tess);
        drop(state);

        let mut versions: HashMap<Ulid, Version> = disk
            .into_iter()
            .map(|(id, (_file, entry))| {
                (
                    id,
                    Version::Disk {
                        seq: entry.seq,
                        live: !entry.tombstone,
                        expired: entry.is_expired(now),
                        len: entry.len as usize,
                        ttl: entry.ttl,
                    },
                )
            })
            .collect();
        for (key, meta) in memory {
            if versions.get(&key.id).is_none_or(|v| v.seq() <= meta.seq) {
                versions.insert(
                    key.id,
                    Version::Memory { seq: meta.seq, live: !meta.tombstone, expired: meta.is_expired(now), len: meta.len, ttl: meta.ttl },
                );
            }
        }
        versions
    }

    /// Read the newest version of a document. Returns the document (if visible)
    /// and the sequence number of the version seen (0 if none).
    pub(crate) async fn read_latest(&self, key: &DocKey) -> Result<(Option<Document>, u64)> {
        let now = jiff::Timestamp::now().as_millisecond();
        {
            let mut state = self.state.lock().await;
            if let Some(meta) = state.hex.meta(key) {
                if !meta.tombstone && !meta.is_expired(now) {
                    if let Some(doc) = self.doc_cache.get(key, meta.seq) {
                        return Ok((Some(doc), meta.seq));
                    }
                }
            }
            match state.hex.read(key) {
                Some(Lookup::Live { bytes, seq, ttl }) => {
                    if ttl.is_some_and(|t| t <= now) {
                        return Ok((None, seq));
                    }
                    let doc = parse_document(&bytes)?;
                    if self.cacheable(key) {
                        self.doc_cache.put(key, seq, &doc, bytes.len());
                    }
                    return Ok((Some(doc), seq));
                }
                Some(Lookup::Tombstone { seq }) => return Ok((None, seq)),
                Some(Lookup::Unrecoverable { seq }) => {
                    let dirty = state.hex.meta(key).is_some_and(|m| m.dirty);
                    if dirty {
                        bail!(
                            "Document {} in '{}' is corrupt in memory on too many vertices to rebuild. It will be restored from the WAL on restart.",
                            key.id,
                            key.tessellation
                        );
                    }
                    error!("❌ Document {} in '{}' is corrupt in memory; reloading it from disk.", key.id, key.tessellation);
                    let _ = seq;
                    state.hex.remove(key);
                }
                None => {}
            }
        }

        for attempt in 0..3 {
            match self.sst.lookup(&key.tessellation, &key.id).await {
                None => return Ok((None, 0)),
                Some(DiskLookup::Tombstone { seq }) => return Ok((None, seq)),
                Some(DiskLookup::Live { file, entry }) => {
                    if entry.is_expired(now) {
                        return Ok((None, entry.seq));
                    }
                    if let Some(doc) = self.doc_cache.get(key, entry.seq) {
                        return Ok((Some(doc), entry.seq));
                    }
                    let read = {
                        let file = file.clone();
                        let id = key.id;
                        tokio::task::spawn_blocking(move || file.read_entry(&id, &entry)).await?
                    };
                    match read {
                        Ok(bytes) => {
                            let doc = parse_document(&bytes)?;
                            // Documents from older files go into memory in the current, smaller form.
                            let bytes = if crate::document::is_legacy_stored(&bytes) { serde_json::to_vec(&doc)? } else { bytes };
                            // ...and with their sealed fields sealed, which older files may not have.
                            let bytes = self.sealed_bytes(&doc, bytes);
                            if self.cacheable(key) {
                                self.doc_cache.put(key, entry.seq, &doc, bytes.len());
                            }
                            self.cache(key, entry.seq, entry.ttl, &bytes).await;
                            return Ok((Some(doc), entry.seq));
                        }
                        // The file may have been replaced by compaction; look again.
                        Err(e) if attempt < 2 && !file.path.exists() => {
                            debug!("Retrying read after compaction: {}", e);
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        bail!("Document {} in '{}' could not be read.", key.id, key.tessellation)
    }

    /// The newest visible versions of many documents of one scan, in order: one
    /// lock per batch for what memory holds (parsed outside the lock), the
    /// usual path (`read_latest`) for the rest. For aggregations and other
    /// reads of many documents, where a lock per document costs more than the read.
    pub(crate) async fn read_latest_many(&self, keys: &[DocKey]) -> Result<Vec<Option<Arc<Document>>>> {
        const BATCH: usize = 1024;
        let mut out = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(BATCH) {
            let now = jiff::Timestamp::now().as_millisecond();
            // Per key: a cached document, bytes to parse, or "ask read_latest".
            enum Found {
                Doc(Option<Arc<Document>>),
                Bytes(Vec<u8>, u64),
                Slow,
            }
            let found: Vec<Found> = {
                let mut state = self.state.lock().await;
                chunk
                    .iter()
                    .map(|key| {
                        let Some(meta) = state.hex.meta(key) else { return Found::Slow };
                        if meta.tombstone || meta.is_expired(now) {
                            return Found::Doc(None);
                        }
                        if let Some(doc) = self.doc_cache.get_shared(key, meta.seq) {
                            return Found::Doc(Some(doc));
                        }
                        match state.hex.read(key) {
                            Some(Lookup::Live { bytes, seq, ttl }) if ttl.is_none_or(|t| t > now) => Found::Bytes(bytes, seq),
                            Some(Lookup::Live { .. }) | Some(Lookup::Tombstone { .. }) => Found::Doc(None),
                            _ => Found::Slow,
                        }
                    })
                    .collect()
            };
            // Parse what memory held on every core (documents are independent).
            let mut found = found;
            let raw: Vec<(usize, Vec<u8>, u64)> = found.iter_mut().enumerate().filter_map(|(i, f)| if let Found::Bytes(b, s) = f { Some((i, std::mem::take(b), *s)) } else { None }).collect();
            let parsed: Vec<(usize, Result<Document>, usize, u64)> = if raw.len() < 64 {
                raw.into_iter().map(|(i, b, s)| (i, parse_document(&b), b.len(), s)).collect()
            } else {
                tokio::task::spawn_blocking(move || {
                    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).min(8);
                    let per = raw.len().div_ceil(threads);
                    std::thread::scope(|scope| {
                        let parts: Vec<_> = raw.chunks(per).map(|part| scope.spawn(move || part.iter().map(|(i, b, s)| (*i, parse_document(b), b.len(), *s)).collect::<Vec<_>>())).collect();
                        parts.into_iter().flat_map(|p| p.join().unwrap_or_default()).collect()
                    })
                })
                .await?
            };
            let mut parsed: std::collections::HashMap<usize, (Result<Document>, usize, u64)> = parsed.into_iter().map(|(i, d, n, s)| (i, (d, n, s))).collect();
            for (i, (key, found)) in chunk.iter().zip(found).enumerate() {
                out.push(match found {
                    Found::Doc(doc) => doc,
                    Found::Bytes(..) => {
                        let (doc, size, seq) = parsed.remove(&i).ok_or_else(|| anyhow!("a parsed document went missing"))?;
                        let doc = doc?;
                        if self.cacheable(key) {
                            self.doc_cache.put(key, seq, &doc, size);
                        }
                        Some(Arc::new(doc))
                    }
                    Found::Slow => self.read_latest(key).await?.0.map(Arc::new),
                });
            }
        }
        Ok(out)
    }

    /// Cache a document read from disk, unless a newer version appeared meanwhile.
    async fn cache(&self, key: &DocKey, seq: u64, ttl: Option<i64>, bytes: &[u8]) {
        let mut state = self.state.lock().await;
        if state.hex.meta(key).is_some() {
            return;
        }
        if self.sst.seq_of(&key.tessellation, &key.id).await != Some(seq) {
            return;
        }
        state.hex.put(key, seq, ttl, bytes, false);
        if state.hex.memory_bytes() > self.ram_budget {
            state.hex.evict_clean(self.ram_budget * 3 / 4);
        }
    }

    // -----------------------------------------------------------------------
    // Maintenance
    // -----------------------------------------------------------------------

    /// Write all unflushed documents to SSTables, then delete WAL segments
    /// that are no longer needed.
    pub async fn flush(&self) -> Result<FlushStats> {
        let _guard = self.flush_lock.lock().await;

        let (snapshot, rotation) = {
            let mut state = self.state.lock().await;
            if state.hex.dirty_count() == 0 {
                return Ok(FlushStats::default());
            }
            let snapshot = state.hex.dirty_snapshot().map_err(|key| {
                anyhow!(
                    "Flush aborted: unflushed document {} in '{}' is corrupt on too many vertices. It will be restored from the WAL on restart.",
                    key.id,
                    key.tessellation
                )
            })?;
            // Everything queued before this point lands in the old segment.
            let rotation = self.wal.rotate(state.next_seq).await?;
            (snapshot, rotation)
        };
        let new_segment = rotation
            .await
            .map_err(|_| anyhow!("WAL writer stopped during rotation"))?
            .map_err(|e| anyhow!("WAL rotation failed: {}", e))?;

        let mut by_tess: BTreeMap<String, Vec<SstEntry>> = BTreeMap::new();
        let mut flushed = Vec::with_capacity(snapshot.len());
        for entry in snapshot {
            flushed.push((entry.key.clone(), entry.seq));
            by_tess.entry(entry.key.tessellation.clone()).or_default().push(SstEntry {
                id: entry.key.id,
                seq: entry.seq,
                ttl: entry.ttl,
                data: entry.bytes,
            });
        }

        let mut stats = FlushStats { entries: flushed.len(), tessellations: by_tess.len(), ..Default::default() };
        for (tess, entries) in by_tess {
            self.sst
                .add_table(&tess, entries)
                .await
                .with_context(|| format!("Failed to write SSTable for '{}'", tess))?;
        }

        {
            let mut state = self.state.lock().await;
            state.hex.mark_clean(&flushed);
            if state.hex.memory_bytes() > self.ram_budget {
                let evicted = state.hex.evict_clean(self.ram_budget * 3 / 4);
                debug!("🧠 Evicted {} cached documents after flush.", evicted);
            }
        }

        // While shipping for point-in-time restore is on, retired segments go to the archive
        // even without a change history, so none is deleted before it's in the store.
        stats.wal_segments_deleted = if self.keeps_change_history() || self.keep_unshipped().is_some() {
            wal::archive_segments_before(&self.wal_dir, new_segment)?
        } else {
            wal::delete_segments_before(&self.wal_dir, new_segment)?
        };
        self.wal_floor.store(new_segment, Ordering::SeqCst);
        self.prune_change_history().await;
        self.save_index_snapshots().await;
        self.refresh_disk_usage().await;
        info!("💾 Flushed {} entries across {} tessellation(s) to SSTables.", stats.entries, stats.tessellations);
        Ok(stats)
    }

    /// Merge SSTables and drop tombstones and expired documents that are safe to drop.
    pub async fn compact(&self) -> Result<CompactionStats> {
        let stats = self
            .sst
            .compact(self.wal_floor.load(Ordering::SeqCst), jiff::Timestamp::now().as_millisecond())
            .await?;
        if stats.files_merged > 0 {
            info!(
                "🗜️  Compacted {} SSTables in {} tessellation(s): kept {}, dropped {}.",
                stats.files_merged, stats.tessellations, stats.entries_kept, stats.entries_dropped
            );
        }
        Ok(stats)
    }

    /// Evict expired documents from memory. Returns how many were evicted.
    pub async fn sweep_expired(&self) -> usize {
        let removed = self.state.lock().await.hex.evict_expired_clean(jiff::Timestamp::now().as_millisecond());
        if removed > 0 {
            info!("🧹 TTL sweep evicted {} expired documents from memory.", removed);
        }
        removed
    }

    /// Evict cached documents if memory use is over budget.
    pub async fn enforce_memory_budget(&self) -> usize {
        let mut state = self.state.lock().await;
        if state.hex.memory_bytes() > self.ram_budget {
            state.hex.evict_clean(self.ram_budget * 3 / 4)
        } else {
            0
        }
    }

    /// Verify every document's shards across the vertices and repair corrupt ones.
    pub async fn check_vertices(&self) -> IntegrityReport {
        let keys = self.state.lock().await.hex.keys();
        let mut total = IntegrityReport::default();
        for chunk in keys.chunks(512) {
            let report = self.state.lock().await.hex.check_integrity(chunk);
            total.checked += report.checked;
            total.corrupt_shards += report.corrupt_shards;
            total.repaired_shards += report.repaired_shards;
            total.unrecoverable += report.unrecoverable;
        }
        if total.corrupt_shards > 0 {
            warn!(
                "🩹 Vertex check: {} corrupt fragment(s), {} repaired, {} document(s) unrecoverable in memory.",
                total.corrupt_shards, total.repaired_shards, total.unrecoverable
            );
        }
        total
    }

    /// Flush everything and stop the WAL writer. Call once, after the server stops accepting requests.
    pub async fn shutdown(&self) -> Result<()> {
        let flushed = self.flush().await;
        if let Err(e) = &flushed {
            error!("❌ Final flush failed; unflushed writes remain in the WAL: {:#}", e);
        }
        // A flush with nothing to write doesn't save index snapshots; save them anyway.
        if matches!(&flushed, Ok(stats) if stats.entries == 0) {
            self.save_index_snapshots().await;
        }
        self.wal.shutdown().await?;
        if let Err(e) = self.save_metrics_history() {
            warn!("Couldn't save the metrics history: {:#}", e);
        }
        flushed.map(|_| ())
    }

    /// Point-in-time statistics.
    pub async fn stats(&self) -> EngineStats {
        let (disk_bytes, sst_files) = self.sst.disk_usage().await;
        let state = self.state.lock().await;
        EngineStats {
            ram_budget_bytes: self.ram_budget,
            memory_bytes: state.hex.memory_bytes(),
            memory_entries: state.hex.entry_count(),
            memory_live_entries: state.hex.live_count(),
            dirty_entries: state.hex.dirty_count(),
            dirty_bytes: state.hex.dirty_bytes(),
            disk_bytes,
            sst_files,
            next_seq: state.next_seq,
            reads_total: self.reads_total.load(Ordering::Relaxed),
            writes_total: self.writes_total.load(Ordering::Relaxed),
            queries_total: self.queries_total.load(Ordering::Relaxed),
            wal_floor: self.wal_floor.load(Ordering::SeqCst),
            vertices: state
                .hex
                .vertices
                .iter()
                .map(|v| VertexStats {
                    id: v.id,
                    bytes: v.bytes(),
                    shards: v.shard_count(),
                    corrupt_found: v.corrupt_found,
                    repaired: v.repaired,
                })
                .collect(),
        }
    }

    /// Corrupt one vertex's shard of a document held in memory. Testing aid only.
    #[doc(hidden)]
    pub async fn corrupt_shard_for_testing(&self, tess: &str, id: Ulid, vertex: usize) -> bool {
        self.state.lock().await.hex.corrupt_for_testing(&DocKey::new(tess, id), vertex)
    }
}

/// Total size of the files under a directory.
fn dir_size(dir: &std::path::Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    for entry in entries.flatten() {
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => total += dir_size(&entry.path()),
            Ok(meta) => total += meta.len(),
            Err(_) => {}
        }
    }
    total
}
