pub mod access;
pub mod clock;
pub mod profile;
pub mod cloud_identity;
pub mod config;
pub mod logging;
pub mod engine;
pub mod hex;
pub mod document;
pub mod wal;
pub mod sst;
pub mod catalog;
pub mod filter;
pub mod index;
pub mod aggregate;
pub mod changes;
pub mod replication;
pub mod plugins;
pub mod auth;
pub mod metrics;
pub mod crypt;
pub mod vertex;
pub mod tasks;
pub mod runtime;
pub mod crashes;
pub mod users;
pub mod recovery;
pub mod sealed;
pub mod vector;
pub mod tokens;
pub mod oauth;
pub mod jws;
pub mod audit;
pub mod access_log;
pub mod audit_archive;
pub mod audit_chain;
pub mod digest;
pub mod email_layout;
pub mod geoip;
pub mod release_sig;
pub mod self_update;
pub mod mfa;
pub mod settings;
pub mod lattice_config;
pub mod ai;
pub mod email;
pub mod tools;
pub mod alerts;
pub mod retire;
pub mod review;
pub mod shares;
pub mod blocklist;
pub mod queues;
pub mod scan;
pub mod process;
pub mod sandbox;
pub mod analysis;
pub mod advisor;
pub mod schema;
pub mod streams;
pub mod egress;
pub mod functions;
pub mod triggers;
pub mod integrations;
pub mod mcp_client;
pub mod sql;
pub mod slicing;
pub mod partitioning;
pub mod updates;
pub mod compress;
pub mod erasure;
pub mod blobs;
pub mod objstore;
pub mod system_follower;
pub mod sigv4;
pub mod kms;
pub mod drill;
pub mod restore;
pub mod verify;
pub mod files;
pub mod extract;
pub mod network {
    pub mod discovery;
    pub mod lattice_auth;
    pub mod multicast;
}

pub use config::{load_config, load_config_from, user_config_dir, HexConfig, CONFIG_FILE_NAME, LOCAL_CONFIG_FILE_NAME};
pub use runtime::{RuntimeInfo, local_base_url, SHUTDOWN_TOKEN_HEADER};
pub use logging::{init_logging, log_buffer, parse_level, LogQuery, LogRecord, LOG_CAPACITY};
pub use engine::{
    DocumentQuery, EngineError, EngineStats, FlushStats, HexDBEngine, HexIdentity, IdempotencyKey, ListPage, Outcome,
    QueryPage, TessellationStats, UpsertSummary,
    UpdateSummary, IDEMPOTENCY_TESSELLATION, MAX_BULK_ITEMS,
    parse_transaction, TransactionResult, TxOpKind, TxOperation, TxResult, MAX_TRANSACTION_OPS,
};
pub use document::{project, Document, FieldValue};
pub use hex::Hex;
pub use vertex::Vertex;
pub use wal::{WalOp, WalRecord};
pub use metrics::{HexMeta, HexMetrics, VertexMeta, TessMetrics, NetworkMetrics, LatticeMetrics, StorageMetrics, collect};
pub use crypt::{constant_time_eq, create_hash, decode_encryption_key, random_bytes, read_sealed_file, verify_hash, write_sealed_file, KeyRing};
pub use sst::{SstFile, SstStore};
pub use catalog::{validate_tessellation_name, TessellationInfo};
pub use filter::{tokenize, Filter, SortKey};
pub use index::{IndexDef, IndexInfo, IndexKind};
pub use engine::REPLICATION_TESSELLATION;
pub use plugins::{spawn_plugins, PluginStatus};
pub use audit::{AuditEvent, AuditQuery, AUDIT_TESSELLATION};
pub use auth::{Action, Permission, Principal, RoleDefinitions, SESSION_COOKIE};
pub use replication::{spawn_replication_task, ReplicationStatus, LATTICE_SIGNATURE_HEADER};
pub use changes::{Change, ChangeFeed, ChangeKind, HistoryExpired, CHANGE_HISTORY};
pub use sql::{SqlColumn, SqlColumnInfo, SqlDelete, SqlPage, SqlQuery, SqlResult, SqlStatement, DEFAULT_SQL_PAGE_SIZE, MAX_SQL_PAGE_SIZE};
pub use aggregate::{parse_aggregates, AggregateOp, AggregateResult, AggregateSpec, Aggregation};
pub use tasks::{spawn_vertex_monitoring_task, spawn_ttl_sweep_task, spawn_flush_task, spawn_compaction_task, spawn_metrics_task, spawn_scrub_task, spawn_extraction_task};
pub use network::discovery::{
    discover_peers, discovery_round, elect, local_identity, parse_preference, resolve_hex_identity, spawn_discovery_task, start_discovery_listener, bind_discovery, NameSource,
    LatticeMember, PeerHex, ROLE_HARVESTER, ROLE_ORACLE, ROLE_OVERSEER, ROLE_REPLICANT,
};
