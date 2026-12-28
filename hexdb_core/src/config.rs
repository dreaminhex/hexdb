// HexDB Core Configuration
// This module provides a configuration structure for the HexDB engine.
// allowing for easy customization of various parameters such as endpoints,
// memory allocation, and disk space.
//
// Configuration is layered: built-in defaults, then the config file, then
// environment variables (HEXDB_<SECTION>__<FIELD>, e.g. HEXDB_NETWORK__API_ENDPOINT).
// Relative paths inside the config file are resolved against the directory
// that contains the config file, so the server can be started from anywhere.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Default config file name searched for in the working directory and next to the executable.
pub const CONFIG_FILE_NAME: &str = "hexdb.toml";

/// Environment variable that points at an explicit config file.
pub const CONFIG_ENV_VAR: &str = "HEXDB_CONFIG";

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct HexConfig {
    pub network: NetworkConfig,
    pub memory: MemoryConfig,
    pub storage: StorageConfig,
    pub compression: CompressionConfig,
    pub security: SecurityConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub tls: TlsConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub replication: ReplicationConfig,
    /// Partitioned writes (see `crate::partitioning`).
    #[serde(default)]
    pub partitioning: PartitioningConfig,
    /// Binary file storage (see `crate::files`).
    #[serde(default)]
    pub files: FilesConfig,
    /// Script runtimes for functions (see `crate::functions`).
    #[serde(default)]
    pub functions: crate::functions::FunctionsConfig,
    /// The AI query advisor's model and key (see `crate::advisor`).
    #[serde(default)]
    pub ai: crate::advisor::AiConfig,
    /// Custom text analyzers (see `crate::analysis`).
    #[serde(default)]
    pub analyzers: std::collections::BTreeMap<String, crate::analysis::AnalyzerConfig>,
    /// Checking for new HexDB releases (see `crate::updates`).
    #[serde(default)]
    pub updates: UpdatesConfig,

    /// Where client addresses are (see `crate::geoip`).
    #[serde(default)]
    pub geoip: GeoipConfig,

    /// Integration delivery limits (see `crate::integrations`).
    #[serde(default)]
    pub integrations: IntegrationsConfig,

    /// The config file this configuration was loaded from, if any.
    #[serde(skip)]
    pub source: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct NetworkConfig {
    pub api_endpoint: String,
    /// No longer used: GraphQL is served at /graphql on `api_endpoint`. Accepted so
    /// older config files still load; a warning is logged if it is set.
    #[serde(default, skip_serializing)]
    pub query_endpoint: Option<String>,
    pub discovery_endpoint: String,
    /// The lattice this hex belongs to; hexes only join a lattice with the
    /// same name. Leave empty on the first hex to have one generated (it is
    /// saved in the data directory); give every other hex the same name.
    #[serde(default)]
    pub lattice_name: String,
    /// Discovery endpoints (`host:port`) of other hexes to probe, e.g. on other machines.
    #[serde(default)]
    pub peers: Vec<String>,
    /// Also probe the local discovery ports 7702-7709 (several hexes on one machine).
    #[serde(default = "default_true")]
    pub scan_local_ports: bool,
    /// Seconds between discovery rounds.
    #[serde(default = "default_discovery_interval")]
    pub discovery_interval_seconds: u64,
    /// Find hexes on the local network by multicast, without listing them in
    /// `peers` (see `network::multicast`). Cloud networks usually don't carry it.
    #[serde(default)]
    pub multicast: bool,
    /// The IPv4 multicast group and UDP port `multicast` uses.
    #[serde(default = "default_multicast_group")]
    pub multicast_group: String,
    /// Shared secret (`base64:<32 bytes>`) that authenticates hexes to each
    /// other (discovery and replication). Every hex in a lattice needs the same
    /// value. When empty, it is derived from `storage.encryption_key`.
    #[serde(default)]
    pub lattice_secret: String,
    /// Lattice secrets used before `lattice_secret`. Hexes still accept them
    /// (for discovery, replication and sessions) so the secret can be rotated
    /// one hex at a time; remove them once every hex has the new secret.
    #[serde(default)]
    pub previous_lattice_secrets: Vec<String>,
    /// Reverse proxies (IP addresses or CIDR ranges) whose `X-Forwarded-For`
    /// header is trusted for the client address. Empty: the TCP peer is the client.
    /// Fly.io is handled separately through Fly-Client-IP.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// Host other hexes should use to reach this one, when the endpoints bind 0.0.0.0.
    #[serde(default)]
    pub advertise_host: Option<String>,
    /// The lattice's public address (e.g. https://hexdb.example.com), for links in its
    /// emails when the lattice configuration's `email.link_url` isn't set. Hosting sets it.
    #[serde(default)]
    pub public_url: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct MemoryConfig {
    pub ram_mb: u64,
    pub ttl_scan_frequency: u64, // seconds
    pub vertex_integrity_check_frequency: u64, // seconds
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct StorageConfig {
    /// Data directory. Relative paths are resolved against the config file's directory.
    pub path: String,
    pub disk_mb: u64,
    /// AES-256 key for data at rest (WAL and SSTables), formatted as
    /// `base64:<32 bytes base64-encoded>`. Keep it out of version control: put
    /// it in `hexdb.local.toml` or the `HEXDB_STORAGE__ENCRYPTION_KEY` variable.
    pub encryption_key: String,
    /// Keys used before the current one. Data written with them stays readable;
    /// compaction re-encrypts it with the current key, after which they can be removed.
    #[serde(default)]
    pub previous_encryption_keys: Vec<String>,
    /// A customer-managed key: the data key kept only wrapped by a key in AWS KMS
    /// or Azure Key Vault, unwrapped at start (then `encryption_key` stays empty).
    #[serde(default)]
    pub key: crate::kms::ManagedKey,
    /// With a customer-managed key: the Overseer sends data only to hexes that keep it
    /// under the same key (they say which in every sync request), so revoking it covers them all.
    #[serde(default)]
    pub require_managed_key: bool,
    pub compaction_frequency: u64, // seconds
    pub wal_flush_check_frequency: u64, // seconds
    /// fsync the WAL before acknowledging writes. Disabling it is faster, but a
    /// power loss or OS crash can lose recently acknowledged writes.
    #[serde(default = "default_true")]
    pub wal_sync: bool,
    /// Hours of change history kept on disk (retired WAL segments), so
    /// replicas, plugins and `/changes` clients can resume after being away.
    /// 0 deletes retired segments instead.
    #[serde(default = "default_change_history_hours")]
    pub change_history_hours: u64,
    /// Most disk space the change history may use, in MB.
    #[serde(default = "default_change_history_mb")]
    pub change_history_mb: u64,
    /// Where `POST /backup` writes backups. Empty: `backups` next to the data
    /// directory. Must be outside the data directory; on the same file system,
    /// SSTables are hard-linked instead of copied.
    #[serde(default)]
    pub backup_path: String,
    /// Days a deleted document stays in the trash, restorable (0: deleted
    /// documents aren't kept; their deletes are still in the history).
    #[serde(default = "default_trash_days")]
    pub trash_days: u64,
    /// Days the delete history (`GET /deletes`) keeps each delete.
    #[serde(default = "default_delete_history_days")]
    pub delete_history_days: u64,
}

fn default_delete_history_days() -> u64 {
    90
}

fn default_change_history_hours() -> u64 {
    24
}

fn default_change_history_mb() -> u64 {
    512
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SecurityConfig {
    /// The first administrator, created when there are no users.
    pub admin_login: String,
    /// Password for the first administrator. Leave empty to have HexDB
    /// generate one and print it once at first start. Ignored once users exist.
    #[serde(default)]
    pub admin_password: String,
    pub admin_email: String,
    /// The first administrator's first sign-in must choose a new password, so the
    /// one set up here (or generated) works once. Turn off only for automation
    /// that signs in with it repeatedly (tests, demos).
    #[serde(default = "default_true")]
    pub change_first_password: bool,
    /// How long a sign-in session lasts.
    #[serde(default = "default_session_hours")]
    pub session_hours: u64,
    /// Failed sign-ins (per login, and per client address) before sign-in is
    /// refused for `lockout_minutes`.
    #[serde(default = "default_max_failed_logins")]
    pub max_failed_logins: u32,
    #[serde(default = "default_lockout_minutes")]
    pub lockout_minutes: u64,
    /// Days to keep audit events (0 keeps them forever).
    #[serde(default = "default_audit_retention_days")]
    pub audit_retention_days: u64,
    /// Days to keep the access log: sign-ins and new addresses, with location and browser (7 to 90).
    #[serde(default = "default_access_log_days")]
    pub access_log_days: u64,
    /// Demo mode, for public demos: every signed-in user may view the lattice
    /// configuration, its history, AI usage and estimates (secrets are never
    /// shown to anyone). Changing anything still needs an administrator.
    #[serde(default)]
    pub demo_mode: bool,
    /// Let the operating system write a core dump if the server crashes. Off
    /// by default: a dump holds the process's memory, keys included.
    #[serde(default)]
    pub core_dumps: bool,
}

fn default_access_log_days() -> u64 {
    30
}

fn default_audit_retention_days() -> u64 {
    90
}

fn default_session_hours() -> u64 {
    12
}

fn default_max_failed_logins() -> u32 {
    5
}

fn default_lockout_minutes() -> u64 {
    15
}

/// HTTPS for the API (and for replication between hexes).
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct TlsConfig {
    /// PEM certificate chain. HTTPS is on when this and `key_file` are set.
    #[serde(default)]
    pub cert_file: String,
    /// PEM private key.
    #[serde(default)]
    pub key_file: String,
    /// Extra PEM CA certificate(s) to trust when connecting to other hexes
    /// (for private or self-signed certificates).
    #[serde(default)]
    pub ca_file: String,
}

impl TlsConfig {
    pub fn enabled(&self) -> bool {
        !self.cert_file.is_empty() && !self.key_file.is_empty()
    }
}

/// Partitioned writes (`[partitioning]`; see `crate::partitioning`). Off by default.
/// Limits for integration delivery, per partition (see `crate::integrations`).
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct IntegrationsConfig {
    /// Captured events plus unfinished deliveries a partition keeps. At the limit it stops
    /// capturing and reports the gap until an administrator resumes capture.
    #[serde(default = "default_integration_backlog")]
    pub max_backlog: usize,
    /// Days finished deliveries and their attempts are kept.
    #[serde(default = "default_integration_retention_days")]
    pub retention_days: u32,
    /// Connections a partition sends to at once (each connection's messages go one at a time).
    #[serde(default = "default_integration_concurrency")]
    pub concurrency: usize,
    /// Hosts a Slack connection's incoming webhook may be on.
    #[serde(default = "default_slack_hosts")]
    pub slack_hosts: Vec<String>,
    /// Let integration webhooks reach private addresses and plain http, for a receiver
    /// on the same network (a relay, or a test). Off: https and public addresses only.
    #[serde(default)]
    pub private_networks: bool,
    /// HubSpot's API, for imports. Change it only for a relay or a test.
    #[serde(default = "default_hubspot_api")]
    pub hubspot_api: String,
    /// Where the MCP providers in the catalog are reached instead of their own addresses:
    /// `<relay>/<provider>/mcp`, and `/token` for access tokens. For a relay or a test;
    /// it receives the credentials. Empty: the providers themselves.
    #[serde(default)]
    pub mcp_relay: String,
}

impl Default for IntegrationsConfig {
    fn default() -> Self {
        IntegrationsConfig {
            max_backlog: default_integration_backlog(),
            retention_days: default_integration_retention_days(),
            concurrency: default_integration_concurrency(),
            slack_hosts: default_slack_hosts(),
            private_networks: false,
            hubspot_api: default_hubspot_api(),
            mcp_relay: String::new(),
        }
    }
}

fn default_hubspot_api() -> String {
    "https://api.hubapi.com".into()
}

fn default_slack_hosts() -> Vec<String> {
    vec!["hooks.slack.com".into()]
}

fn default_integration_backlog() -> usize {
    100_000
}

fn default_integration_retention_days() -> u32 {
    30
}

fn default_integration_concurrency() -> usize {
    4
}

/// In 2.6 a lattice is one partition either way; turned on, forwarded requests carry
/// the partition map's epoch once every hex runs 2.6 or later.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PartitioningConfig {
    #[serde(default)]
    pub enabled: bool,
    /// How long the coordinator of a write across partitions waits for every partition to
    /// prepare its part before it aborts (see `crate::engine::coordinator`).
    #[serde(default = "default_prepare_timeout_ms")]
    pub prepare_timeout_ms: u64,
    /// How often partition 0's Overseer takes a cut, a point consistent across partitions
    /// that point-in-time restore goes back to (0 turns cuts off; see `crate::engine::cuts`).
    #[serde(default = "default_cut_interval_ms")]
    pub cut_interval_ms: u64,
    /// A label for the partition this hex is meant to form (stage 4): hexes started with the
    /// same label are listed together, for an administrator to form a partition of them.
    #[serde(default)]
    pub join_as: String,
}

impl Default for PartitioningConfig {
    fn default() -> Self {
        PartitioningConfig { enabled: false, prepare_timeout_ms: default_prepare_timeout_ms(), cut_interval_ms: default_cut_interval_ms(), join_as: String::new() }
    }
}

fn default_prepare_timeout_ms() -> u64 {
    10_000
}

fn default_cut_interval_ms() -> u64 {
    1_000
}

/// How writes are replicated and where they may be made.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ReplicationConfig {
    /// Replicas that must have applied a write before the Overseer
    /// acknowledges it (0: asynchronous replication).
    #[serde(default)]
    pub min_acks: usize,
    /// How long a write waits for `min_acks`. On timeout the write stays
    /// committed and the client gets 503 `replication_timeout`.
    #[serde(default = "default_ack_timeout_ms")]
    pub ack_timeout_ms: u64,
    /// Replicas pass writes on to the Overseer instead of refusing them with 421.
    #[serde(default = "default_true")]
    pub forward_writes: bool,
    /// Hexes (including itself) the Overseer must see to accept writes. With
    /// a majority of the lattice here (e.g. 2 of 3), a hex cut off from the
    /// others stops taking writes, so a network partition can't leave two
    /// Overseers accepting conflicting writes. 0 turns the check off.
    #[serde(default)]
    pub quorum: usize,
    /// With two or more replicas, each keeps only some of the data's 64
    /// slices (see `crate::slicing`); the Overseer keeps all of them. The
    /// Overseer's setting applies to the lattice. On by default: a lattice of
    /// several hexes shouldn't keep a full copy on every one.
    #[serde(default = "default_true")]
    pub slicing: bool,
    /// Replicas that keep each slice (the Overseer keeps every slice too).
    #[serde(default = "default_slice_copies")]
    pub slice_copies: usize,
    /// Recent changes a sliced replica keeps from the Overseer's feed, for
    /// every slice: if it becomes the Overseer, they bring the slices it
    /// collects from other replicas up to the same point.
    #[serde(default = "default_recent_changes")]
    pub recent_changes: usize,
}

fn default_ack_timeout_ms() -> u64 {
    5000
}

fn default_slice_copies() -> usize {
    1
}

fn default_recent_changes() -> usize {
    20_000
}

impl Default for ReplicationConfig {
    fn default() -> Self {
        ReplicationConfig {
            min_acks: 0,
            ack_timeout_ms: default_ack_timeout_ms(),
            forward_writes: true,
            quorum: 0,
            slicing: true,
            slice_copies: default_slice_copies(),
            recent_changes: default_recent_changes(),
        }
    }
}

/// Binary file storage: files tessellations and the chunk store.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FilesConfig {
    /// Accept uploads. Off: files already stored can still be read, moved and
    /// deleted, but nothing new is stored (a host's plan without a scanner, say).
    #[serde(default = "default_true")]
    pub uploads: bool,
    /// Largest file accepted, in MB (0: no limit beyond `storage.disk_mb`).
    #[serde(default)]
    pub max_file_mb: u64,
    /// Days a deleted file stays in the trash before it's purged.
    #[serde(default = "default_trash_days")]
    pub trash_days: u64,
    /// Earlier versions kept per file (0: none).
    #[serde(default = "default_max_versions")]
    pub max_versions: usize,
    /// Days earlier versions are kept (0: until `max_versions` pushes them out).
    #[serde(default)]
    pub version_days: u64,
    /// Six directories for the vertices' shard packs, e.g. on six disks
    /// (empty: `blobs/vertex-0` to `blobs/vertex-5` in the data directory).
    #[serde(default)]
    pub vertex_paths: Vec<String>,
    /// Memory for recently read chunks, in MB.
    #[serde(default = "default_files_cache_mb")]
    pub cache_mb: u64,
    /// Hours between scrubs that verify every shard (0: never).
    #[serde(default = "default_scrub_hours")]
    pub scrub_hours: u64,
    /// Read metadata (EXIF, ID3, XMP, ...) from uploaded files into `meta`.
    #[serde(default = "default_true")]
    pub extract: bool,
    /// Bytes of one file extraction may read, in MB.
    #[serde(default = "default_extract_max_mb")]
    pub extract_max_mb: u64,
    /// Seconds extraction may take per file.
    #[serde(default = "default_extract_timeout_seconds")]
    pub extract_timeout_seconds: u64,
    /// Text kept per file for full-text search (`meta.text`), in KB.
    #[serde(default = "default_text_kb")]
    pub text_kb: u64,
    /// Make thumbnails of images (and Photoshop previews).
    #[serde(default = "default_true")]
    pub thumbnails: bool,
    /// The longest side of a thumbnail, in pixels.
    #[serde(default = "default_thumbnail_px")]
    pub thumbnail_px: u32,
    /// Parse files (metadata, thumbnails, video frames) in a separate,
    /// restricted worker process (see `crate::extract::sandbox`).
    #[serde(default = "default_true")]
    pub sandbox: bool,
    /// Memory a parser worker may use, in MB.
    #[serde(default = "default_sandbox_memory_mb")]
    pub sandbox_memory_mb: u64,
    /// OCR with Tesseract (see `crate::tools`): "auto" (the PATH and the usual
    /// install folders), a path to the program, or "off".
    #[serde(default = "default_tool")]
    pub tesseract: String,
    /// Tesseract's languages, joined with '+' ("eng", "eng+deu"); each one's
    /// traineddata must be installed.
    #[serde(default = "default_ocr_languages")]
    pub ocr_languages: String,
    /// Pages of a scanned PDF read by OCR, at most.
    #[serde(default = "default_ocr_pages")]
    pub ocr_pages: u32,
    /// ffmpeg, for thumbnails of HEIC and AVIF photos and HEVC, VP9 and AV1
    /// video: "auto", a path to the program, or "off".
    #[serde(default = "default_tool")]
    pub ffmpeg: String,
    /// Malware scanning of uploads (see `crate::scan`).
    #[serde(default)]
    pub scan: ScanConfig,
}

/// `[files.scan]`: scan every uploaded file before it's stored (see `crate::scan`).
/// On by default. An infected file is quarantined; while a ClamAV that's configured
/// (or was found) can't answer, uploads are refused.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct ScanConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// ClamAV's daemon: `auto` (look for one on this machine at startup), `tcp://host:3310`,
    /// `host:3310`, a Unix socket path, or `off`.
    #[serde(default = "default_clamd")]
    pub clamd: String,
    /// Seconds clamd may take to scan one file.
    #[serde(default = "default_scan_timeout_seconds")]
    pub timeout_seconds: u64,
    /// Files larger than this (MB) aren't scanned; their documents say so. clamd's
    /// StreamMaxLength and MaxFileSize must be at least this (deploy/clamav/clamd.conf).
    #[serde(default = "default_scan_max_size_mb")]
    pub max_size_mb: u64,
    /// A directory of extra YARA rules (`.yar`, `.yara`, searched recursively) for YARA-X,
    /// besides the rules built into HexDB.
    #[serde(default)]
    pub yara_rules: String,
    /// YARA-X reads a file into memory: files larger than this (MB) skip it.
    #[serde(default = "default_yara_max_mb")]
    pub yara_max_mb: u64,
    /// Rescan stored files when the signatures or rules have changed, at most this
    /// often (hours; 0: never). Files stored before scanning was on are scanned too.
    #[serde(default = "default_rescan_hours")]
    pub rescan_hours: u64,
}

fn default_rescan_hours() -> u64 {
    24
}

fn default_clamd() -> String {
    "auto".into()
}

fn default_scan_timeout_seconds() -> u64 {
    300
}

fn default_scan_max_size_mb() -> u64 {
    2000
}

fn default_yara_max_mb() -> u64 {
    128
}

impl Default for ScanConfig {
    fn default() -> Self {
        ScanConfig {
            enabled: true,
            clamd: default_clamd(),
            timeout_seconds: default_scan_timeout_seconds(),
            max_size_mb: default_scan_max_size_mb(),
            yara_rules: String::new(),
            yara_max_mb: default_yara_max_mb(),
            rescan_hours: default_rescan_hours(),
        }
    }
}

fn default_sandbox_memory_mb() -> u64 {
    1024
}

fn default_tool() -> String {
    "auto".into()
}

fn default_ocr_languages() -> String {
    "eng".into()
}

fn default_ocr_pages() -> u32 {
    20
}

fn default_thumbnail_px() -> u32 {
    320
}

fn default_extract_max_mb() -> u64 {
    64
}

fn default_extract_timeout_seconds() -> u64 {
    30
}

fn default_text_kb() -> u64 {
    64
}

fn default_trash_days() -> u64 {
    30
}

fn default_max_versions() -> usize {
    10
}

fn default_files_cache_mb() -> u64 {
    64
}

fn default_scrub_hours() -> u64 {
    24
}

impl Default for FilesConfig {
    fn default() -> Self {
        FilesConfig {
            uploads: true,
            max_file_mb: 0,
            trash_days: default_trash_days(),
            max_versions: default_max_versions(),
            version_days: 0,
            vertex_paths: Vec::new(),
            cache_mb: default_files_cache_mb(),
            scrub_hours: default_scrub_hours(),
            extract: true,
            extract_max_mb: default_extract_max_mb(),
            extract_timeout_seconds: default_extract_timeout_seconds(),
            text_kb: default_text_kb(),
            thumbnails: true,
            thumbnail_px: default_thumbnail_px(),
            sandbox: true,
            sandbox_memory_mb: default_sandbox_memory_mb(),
            tesseract: default_tool(),
            ocr_languages: default_ocr_languages(),
            ocr_pages: default_ocr_pages(),
            ffmpeg: default_tool(),
            scan: ScanConfig::default(),
        }
    }
}

/// Limits that protect the server from slow or abusive clients.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LimitsConfig {
    /// Open connections the API accepts at once; more wait to be accepted.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// Open connections from one client address; more are closed.
    #[serde(default = "default_max_connections_per_client")]
    pub max_connections_per_client: usize,
    /// Seconds a request may take (reading the body included). Long polls and
    /// streams (the change feed) are exempt and have their own limits.
    #[serde(default = "default_request_timeout")]
    pub request_timeout_seconds: u64,
    /// Seconds a client has to send a request's headers (and to finish the
    /// TLS handshake), and how long an idle keep-alive connection stays open.
    #[serde(default = "default_header_timeout")]
    pub header_timeout_seconds: u64,
    /// Largest document accepted, in KB of JSON.
    #[serde(default = "default_max_document_kb")]
    pub max_document_kb: u64,
    /// Largest request body for bulk writes, queries, transactions and GraphQL, in MB.
    #[serde(default = "default_max_request_mb")]
    pub max_request_mb: u64,
    /// Most documents one table read may return in SQL that joins, nests
    /// queries or computes expressions (see `sql::exec`). It also scales
    /// how much work such a statement may do.
    #[serde(default = "default_sql_max_rows")]
    pub sql_max_rows: usize,
    /// Most megabytes of documents such a statement may hold in memory, across
    /// all its table reads (measured as JSON).
    #[serde(default = "default_sql_max_mb")]
    pub sql_max_mb: u64,
}

fn default_sql_max_rows() -> usize {
    crate::sql::DEFAULT_SQL_MAX_ROWS
}

fn default_sql_max_mb() -> u64 {
    256
}

fn default_max_document_kb() -> u64 {
    1024
}

fn default_max_request_mb() -> u64 {
    32
}

fn default_max_connections() -> usize {
    1024
}

fn default_max_connections_per_client() -> usize {
    128
}

fn default_request_timeout() -> u64 {
    60
}

fn default_header_timeout() -> u64 {
    10
}

impl Default for LimitsConfig {
    fn default() -> Self {
        LimitsConfig {
            max_connections: default_max_connections(),
            max_connections_per_client: default_max_connections_per_client(),
            request_timeout_seconds: default_request_timeout(),
            header_timeout_seconds: default_header_timeout(),
            max_document_kb: default_max_document_kb(),
            max_request_mb: default_max_request_mb(),
            sql_max_rows: default_sql_max_rows(),
            sql_max_mb: default_sql_max_mb(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CompressionConfig {
    pub compression_level: i32,
}

/// IP to location (see `crate::geoip`): DB-IP's free databases, read on this hex.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GeoipConfig {
    /// Download DB-IP's free City Lite and ASN Lite databases into the data directory,
    /// and again each month. Off: only the files below are used.
    #[serde(default = "default_true")]
    pub update: bool,
    /// A city database file (`.mmdb`: DB-IP City Lite, or MaxMind GeoLite2 City) to use
    /// instead of downloading one.
    #[serde(default)]
    pub city_database: String,
    /// An ASN database file (`.mmdb`: DB-IP ASN Lite, or MaxMind GeoLite2 ASN).
    #[serde(default)]
    pub asn_database: String,
}

impl Default for GeoipConfig {
    fn default() -> Self {
        GeoipConfig { update: true, city_database: String::new(), asn_database: String::new() }
    }
}

/// Checking for new HexDB releases (see `crate::updates`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UpdatesConfig {
    /// Email administrators once when a newer release is out (needs outbound email).
    #[serde(default = "default_true")]
    pub notify: bool,
    /// Let a rolling update replace this hex's binaries and restart it (a binary under
    /// systemd, the Windows service or `hexdb supervise`). Off for operators who deploy
    /// through their own pipelines.
    #[serde(default = "default_true")]
    pub self_update: bool,
    /// Roll out an emergency release (marked so in its signed manifest) on its own, 30
    /// minutes after emailing administrators. Off: the email only.
    #[serde(default = "default_true")]
    pub emergency_auto: bool,
    /// Ask `url` for the newest release a minute after starting, then daily.
    #[serde(default = "default_true")]
    pub check: bool,
    /// Where to ask: an endpoint answering like GitHub's latest-release API (`tag_name`, `html_url`).
    #[serde(default = "default_updates_url")]
    pub url: String,
    /// Hosted lattices (HexDB Enterprise): the service that replaces a hex's machine with a new
    /// release, for rolling updates from the admin UI. Empty: updates are installed by hand.
    #[serde(default)]
    pub control_url: String,
    /// The lattice's token for `control_url`. Never shown or logged.
    #[serde(default, skip_serializing)]
    pub control_token: String,
}

impl UpdatesConfig {
    /// True for a hosted lattice that can update its hexes itself.
    pub fn hosted(&self) -> bool {
        !self.control_url.trim().is_empty() && !self.control_token.trim().is_empty()
    }
}

fn default_updates_url() -> String {
    "https://api.github.com/repos/dreaminhex/hexdb/releases/latest".into()
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        UpdatesConfig { check: true, notify: true, self_update: true, emergency_auto: true, url: default_updates_url(), control_url: String::new(), control_token: String::new() }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UiConfig {
    /// Built admin UI (Vite `dist`) directory. Relative paths are resolved against the config file's directory.
    pub path: String,
    /// A short notice the admin UI shows above every page and on the sign-in
    /// screen, for example that a shared demo resets every hour. Empty: none.
    #[serde(default)]
    pub notice: String,
}

fn default_multicast_group() -> String {
    "239.255.70.2:7702".into()
}

fn default_discovery_interval() -> u64 {
    5
}

/// Who this hex is: its name and which lattice role it may take.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct IdentityConfig {
    /// `auto` (elected), `overseer` (prefer leading), `harvester` or `replicant` (never lead).
    #[serde(default = "default_role")]
    pub role: String,
    /// The hex's name, shown in logs, the dashboard and to other hexes. When
    /// empty, HexDB picks a name on the first start and keeps it.
    #[serde(default)]
    pub name: String,
    /// Where the hex runs (a cloud region or data center, e.g. `iad`), shown
    /// with it on the dashboard. Empty: Fly.io's `FLY_REGION`, else none.
    #[serde(default)]
    pub region: String,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        IdentityConfig { role: default_role(), name: String::new(), region: String::new() }
    }
}

impl IdentityConfig {
    /// The hex's region: `identity.region`, or Fly.io's `FLY_REGION`, or empty.
    pub fn effective_region(&self) -> String {
        let configured = self.region.trim();
        if !configured.is_empty() {
            return configured.chars().take(64).collect();
        }
        std::env::var("FLY_REGION").map(|r| r.trim().chars().take(64).collect()).unwrap_or_default()
    }
}

/// Longest hex name accepted.
pub const MAX_HEX_NAME_LEN: usize = 64;

/// Check a configured hex name: trimmed, 1 to 64 characters, printable.
pub fn validate_hex_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("identity.name must not be blank.".into());
    }
    if name.chars().count() > MAX_HEX_NAME_LEN {
        return Err(format!("identity.name must be at most {} characters.", MAX_HEX_NAME_LEN));
    }
    if name.chars().any(char::is_control) {
        return Err("identity.name must not contain control characters.".into());
    }
    Ok(name.to_string())
}

fn default_role() -> String {
    "auto".into()
}

/// Plugins that consume the change feed (see `hexdb_core::plugins`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PluginsConfig {
    /// Load plugins at startup.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The plugin registry: absolute, or relative to the config file's folder
    /// (the working directory when there's no config file).
    #[serde(default = "default_registry")]
    pub registry: String,
    /// Refuse to start a sandboxed plugin on a host that can't restrict its file
    /// access (Linux without Landlock, macOS) instead of starting it with less.
    #[serde(default)]
    pub require_full_sandbox: bool,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        PluginsConfig { enabled: true, registry: default_registry(), require_full_sandbox: false }
    }
}

fn default_registry() -> String {
    "plugins.json".into()
}

fn default_true() -> bool {
    true
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            path: "../hexdb_admin/dist".into(),
            notice: String::new(),
        }
    }
}

impl Default for HexConfig {
    fn default() -> Self {
        Self {
            network: NetworkConfig {
                api_endpoint: "127.0.0.1:7700".into(),
                query_endpoint: None,
                discovery_endpoint: "127.0.0.1:7702".into(),
                // Empty: use the name saved in the data directory, or generate one.
                lattice_name: String::new(),
                peers: Vec::new(),
                scan_local_ports: true,
                discovery_interval_seconds: default_discovery_interval(),
                multicast: false,
                multicast_group: default_multicast_group(),
                lattice_secret: String::new(),
                previous_lattice_secrets: Vec::new(),
                trusted_proxies: Vec::new(),
                advertise_host: None,
                public_url: String::new(),
            },
            security: SecurityConfig {
                admin_login: "hexdbadmin".into(),
                admin_password: String::new(),
                admin_email: "admin@hexdb".into(),
                change_first_password: true,
                session_hours: default_session_hours(),
                max_failed_logins: default_max_failed_logins(),
                lockout_minutes: default_lockout_minutes(),
                audit_retention_days: default_audit_retention_days(),
                access_log_days: default_access_log_days(),
                demo_mode: false,
                core_dumps: false,
            },
            memory: MemoryConfig {
                ram_mb: 1024,
                ttl_scan_frequency: 600, // 10 minutes
                vertex_integrity_check_frequency: 300, // 5 minutes
            },
            storage: StorageConfig {
                path: "./.hexdb".into(),
                disk_mb: 8192,
                encryption_key: String::new(), // must be supplied by config or environment
                previous_encryption_keys: Vec::new(),
                key: Default::default(),
                require_managed_key: false,
                compaction_frequency: 1800, // 30 minutes
                wal_flush_check_frequency: 60, // 1 minute
                wal_sync: true,
                change_history_hours: default_change_history_hours(),
                change_history_mb: default_change_history_mb(),
                backup_path: String::new(),
                trash_days: default_trash_days(),
                delete_history_days: default_delete_history_days(),
            },
            compression: CompressionConfig {
                compression_level: 0,
            },
            ui: UiConfig::default(),
            identity: IdentityConfig::default(),
            plugins: PluginsConfig::default(),
            tls: TlsConfig::default(),
            limits: LimitsConfig::default(),
            replication: ReplicationConfig::default(),
            partitioning: PartitioningConfig::default(),
            files: FilesConfig::default(),
            analyzers: Default::default(),
            ai: Default::default(),
            functions: Default::default(),
            updates: UpdatesConfig::default(),
            geoip: GeoipConfig::default(),
            integrations: IntegrationsConfig::default(),
            source: None,
        }
    }
}

impl HexConfig {
    /// The resolved data directory.
    pub fn storage_dir(&self) -> PathBuf {
        PathBuf::from(&self.storage.path)
    }

    /// The resolved backup directory (see `storage.backup_path`).
    pub fn backup_dir(&self) -> PathBuf {
        if !self.storage.backup_path.is_empty() {
            return PathBuf::from(&self.storage.backup_path);
        }
        let data = crate::config::absolute(&self.storage_dir());
        data.parent().map(|p| p.join("backups")).unwrap_or_else(|| PathBuf::from("backups"))
    }

    /// The six vertex directories of the chunk store.
    pub fn blob_dirs(&self) -> Vec<PathBuf> {
        if self.files.vertex_paths.len() == crate::hex::VERTEX_COUNT {
            return self.files.vertex_paths.iter().map(PathBuf::from).collect();
        }
        let blobs = self.storage_dir().join("blobs");
        (0..crate::hex::VERTEX_COUNT).map(|v| blobs.join(format!("vertex-{}", v))).collect()
    }

    /// The resolved admin UI directory.
    pub fn ui_dir(&self) -> PathBuf {
        PathBuf::from(&self.ui.path)
    }

    /// The storage key ring: `storage.encryption_key` plus `previous_encryption_keys`.
    pub fn key_ring(&self) -> anyhow::Result<crate::crypt::KeyRing> {
        let current = crate::crypt::decode_encryption_key(&self.storage.encryption_key)?;
        let previous = self
            .storage
            .previous_encryption_keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                crate::crypt::decode_encryption_key(k)
                    .map_err(|e| anyhow::anyhow!("storage.previous_encryption_keys[{}]: {}", i, e))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(crate::crypt::KeyRing::new(&current, &previous))
    }

    /// The key hexes use to authenticate each other: `network.lattice_secret`,
    /// or a key derived from `storage.encryption_key` when that is empty.
    pub fn lattice_key(&self) -> anyhow::Result<[u8; 32]> {
        if !self.network.lattice_secret.trim().is_empty() {
            return crate::crypt::decode_encryption_key(&self.network.lattice_secret)
                .map_err(|e| anyhow::anyhow!("network.lattice_secret: {}", e.to_string().replace("storage.encryption_key", "network.lattice_secret")));
        }
        let storage = crate::crypt::decode_encryption_key(&self.storage.encryption_key)?;
        Ok(blake3::derive_key("HexDB 2026 lattice key v1", &storage))
    }

    /// Every lattice key this hex accepts, the current one first:
    /// `lattice_key()`, then `previous_lattice_secrets` (the word "derived"
    /// stands for the key derived from `storage.encryption_key`, to move from
    /// it to an explicit secret), then, without a `lattice_secret`, the keys
    /// derived from `storage.previous_encryption_keys`.
    pub fn lattice_keys(&self) -> anyhow::Result<Vec<[u8; 32]>> {
        let derive = |key: &[u8; 32]| blake3::derive_key("HexDB 2026 lattice key v1", key);
        let mut keys = vec![self.lattice_key()?];
        let add = |key: [u8; 32], keys: &mut Vec<[u8; 32]>| {
            if !keys.contains(&key) {
                keys.push(key);
            }
        };
        for (i, secret) in self.network.previous_lattice_secrets.iter().enumerate() {
            let key = if secret.trim() == "derived" {
                derive(&crate::crypt::decode_encryption_key(&self.storage.encryption_key)?)
            } else {
                crate::crypt::decode_encryption_key(secret)
                    .map_err(|e| anyhow::anyhow!("network.previous_lattice_secrets[{}]: {}", i, e.to_string().replace("storage.encryption_key", "the secret")))?
            };
            add(key, &mut keys);
        }
        if self.network.lattice_secret.trim().is_empty() {
            for previous in &self.storage.previous_encryption_keys {
                add(derive(&crate::crypt::decode_encryption_key(previous)?), &mut keys);
            }
        }
        Ok(keys)
    }

    /// The key that signs session tokens. Derived from the lattice key, so a
    /// session works on every hex of the lattice.
    pub fn session_key(&self) -> anyhow::Result<[u8; 32]> {
        Ok(blake3::derive_key("HexDB 2026 session signing key v1", &self.lattice_key()?))
    }

    /// Session keys accepted when verifying (one per lattice key, current first).
    pub fn session_keys(&self) -> anyhow::Result<Vec<[u8; 32]>> {
        Ok(self.lattice_keys()?.iter().map(|k| blake3::derive_key("HexDB 2026 session signing key v1", k)).collect())
    }
}

/// Load configuration using the default search order (see [`load_config_from`]).
pub fn load_config() -> Result<HexConfig, config::ConfigError> {
    load_config_from(None)
}

/// Load configuration.
///
/// The config file is chosen in this order:
/// 1. `explicit` (e.g. a `--config` argument)
/// 2. the `HEXDB_CONFIG` environment variable
/// 3. `./hexdb.toml` in the working directory
/// 4. `hexdb.toml` next to the running executable
/// 5. `hexdb.toml` in the user's HexDB folder (see [`user_config_dir`]), which
///    `hexdb init` creates and installed copies of HexDB use
///
/// If none is found, built-in defaults are used. An explicitly named file that
/// does not exist is an error. Environment variables override file values.
pub fn load_config_from(explicit: Option<&Path>) -> Result<HexConfig, config::ConfigError> {
    let file = find_config_file(explicit)?;

    let mut builder = config::Config::builder()
        .add_source(config::Config::try_from(&HexConfig::default())?);

    if let Some(path) = &file {
        builder = builder.add_source(config::File::from(path.as_path()).required(true));
        // Secrets live in an optional, git-ignored `hexdb.local.toml` beside the config file.
        if let Some(local) = local_config_path(path) {
            builder = builder.add_source(config::File::from(local.as_path()).required(true));
        }
    }

    let cfg = builder
        .add_source(
            config::Environment::with_prefix("HEXDB")
                .prefix_separator("_")
                .separator("__")
                .try_parsing(true)
                // Lists from the environment are comma-separated.
                .list_separator(",")
                .with_list_parse_key("network.peers")
                .with_list_parse_key("network.trusted_proxies")
                .with_list_parse_key("network.previous_lattice_secrets")
                .with_list_parse_key("storage.previous_encryption_keys"),
        )
        .build()?;

    let mut hex_config: HexConfig = cfg.try_deserialize()?;

    // Resolve relative paths against the config file's directory (or the working directory).
    let base = match &file {
        Some(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
        None => std::env::current_dir().map_err(|e| config::ConfigError::Foreign(Box::new(e)))?,
    };
    hex_config.storage.path = resolve_path(&base, &hex_config.storage.path);
    hex_config.ui.path = resolve_path(&base, &hex_config.ui.path);
    if !hex_config.storage.backup_path.is_empty() {
        hex_config.storage.backup_path = resolve_path(&base, &hex_config.storage.backup_path);
    }
    for path in hex_config.files.vertex_paths.iter_mut() {
        *path = resolve_path(&base, path);
    }
    for path in [&mut hex_config.tls.cert_file, &mut hex_config.tls.key_file, &mut hex_config.tls.ca_file] {
        if !path.is_empty() {
            *path = resolve_path(&base, path);
        }
    }
    hex_config.source = file;

    Ok(hex_config)
}

/// Name of the optional secrets file read after the main config file.
pub const LOCAL_CONFIG_FILE_NAME: &str = "hexdb.local.toml";

/// `hexdb.local.toml` next to a config file, if it exists.
pub fn local_config_path(config_file: &Path) -> Option<PathBuf> {
    let candidate = config_file.parent()?.join(LOCAL_CONFIG_FILE_NAME);
    candidate.is_file().then_some(candidate)
}

/// Locate the config file according to the search order documented on [`load_config_from`].
fn find_config_file(explicit: Option<&Path>) -> Result<Option<PathBuf>, config::ConfigError> {
    let named = explicit
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os(CONFIG_ENV_VAR).filter(|v| !v.is_empty()).map(PathBuf::from));

    if let Some(path) = named {
        if !path.is_file() {
            return Err(config::ConfigError::Message(format!(
                "Config file not found: {}",
                path.display()
            )));
        }
        return Ok(Some(absolute(&path)));
    }

    let cwd_candidate = PathBuf::from(CONFIG_FILE_NAME);
    if cwd_candidate.is_file() {
        return Ok(Some(absolute(&cwd_candidate)));
    }

    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let candidate = exe_dir.join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
    }

    if let Some(candidate) = user_config_dir().map(|dir| dir.join(CONFIG_FILE_NAME)) {
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
    }

    Ok(None)
}

/// The user's own HexDB folder, where `hexdb init` writes `hexdb.toml`, the
/// secrets file and (by default) the data. Only the user can read it:
/// - Windows: `%LOCALAPPDATA%\HexDB`
/// - macOS: `~/Library/Application Support/HexDB`
/// - Linux and others: `$XDG_CONFIG_HOME/hexdb`, else `~/.config/hexdb`
///
/// `HEXDB_HOME` overrides it everywhere. `None` when no home folder is known.
pub fn user_config_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var("HEXDB_HOME") {
        return Some(dir);
    }
    if cfg!(windows) {
        var("LOCALAPPDATA").map(|d| d.join("HexDB"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library").join("Application Support").join("HexDB"))
    } else {
        var("XDG_CONFIG_HOME")
            .map(|d| d.join("hexdb"))
            .or_else(|| var("HOME").map(|h| h.join(".config").join("hexdb")))
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_path(base: &Path, value: &str) -> String {
    let path = Path::new(value);
    let joined = if path.is_absolute() { path.to_path_buf() } else { base.join(path) };
    absolute(&joined).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn relative_paths_resolve_against_config_dir() {
        let dir = std::env::temp_dir().join(format!("hexdb-config-test-{}", ulid::Ulid::generate()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hexdb.toml");
        fs::write(
            &file,
            "[storage]\npath = \"./data\"\nencryption_key = \"base64:abc\"\n[ui]\npath = \"../ui\"\n",
        )
        .unwrap();

        let cfg = load_config_from(Some(&file)).unwrap();

        assert_eq!(cfg.storage_dir(), absolute(&dir.join("./data")));
        assert_eq!(cfg.ui_dir(), absolute(&dir.join("../ui")));
        // Values missing from the file fall back to defaults.
        assert_eq!(cfg.network.api_endpoint, "127.0.0.1:7700");
        assert_eq!(cfg.storage.encryption_key, "base64:abc");
        assert_eq!(cfg.source.as_deref(), Some(absolute(&file).as_path()));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn local_file_overrides_secrets() {
        let dir = std::env::temp_dir().join(format!("hexdb-config-test-{}", ulid::Ulid::generate()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hexdb.toml");
        fs::write(&file, "[storage]
path = \"./data\"
encryption_key = \"\"
[security]
admin_login = \"root\"
admin_email = \"r@x\"
").unwrap();
        fs::write(dir.join(LOCAL_CONFIG_FILE_NAME), "[storage]
encryption_key = \"base64:secret\"
").unwrap();

        let cfg = load_config_from(Some(&file)).unwrap();
        assert_eq!(cfg.storage.encryption_key, "base64:secret");
        assert_eq!(cfg.security.admin_login, "root", "the main file still applies");
        assert!(cfg.security.admin_password.is_empty(), "no built-in default password");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn retired_query_endpoint_still_loads() {
        let dir = std::env::temp_dir().join(format!("hexdb-config-test-{}", ulid::Ulid::generate()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hexdb.toml");
        fs::write(&file, "[network]\nquery_endpoint = \"127.0.0.1:7701\"\n").unwrap();

        let cfg = load_config_from(Some(&file)).unwrap();
        assert_eq!(cfg.network.query_endpoint.as_deref(), Some("127.0.0.1:7701"));
        assert_eq!(cfg.network.api_endpoint, "127.0.0.1:7700");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_explicit_file_is_an_error() {
        let missing = std::env::temp_dir().join("hexdb-definitely-missing.toml");
        assert!(load_config_from(Some(&missing)).is_err());
    }
}
