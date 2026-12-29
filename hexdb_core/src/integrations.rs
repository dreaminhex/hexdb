//! Configuration, authorization and durable delivery for integrations.
//!
//! Capture. A committed creation in a tessellation an enabled rule watches writes an
//! outbox record in the same commit ([`HexDBEngine::capture_integration_events`]): one
//! WAL record, one acknowledgement, nothing for an aborted or refused write. The record
//! holds only the fields the watching rules and their principals' row filters need,
//! sealed, plus the rule revisions it was captured for (the rule's activation: a revision
//! applies to the writes a partition commits after it has that revision). Nothing is
//! written for a tessellation no enabled rule watches.
//!
//! Delivery. Each partition's Overseer runs a worker ([`spawn_delivery_worker`]). It turns
//! outbox records into delivery intents, one per event, rule and destination, in one
//! commit that also deletes the records, then sends due intents through the provider's
//! adapter after checking the rule, the connection and the principal's current
//! permissions against the captured fields; outside partition 0 it first confirms its
//! copy of that configuration is current. A send is recorded as in flight before the
//! provider is called: one interrupted or timed out after that is "outcome unknown" and is
//! never repeated without an operator's replay. Finished intents move to the delivery
//! history without their fields, and are deleted after `integrations.retention_days`.
//!
//! Placement. Records and intents are partition-local and stay where they were captured:
//! a slice move doesn't carry them, and nothing needs the source document again. A
//! partition is removed only once its delivery work is finished. A restored or cloned
//! lattice holds dispatch until an administrator reconciles it.

use crate::{
    access::Scope,
    auth::{Action, Permission, Principal},
    document::{infer_fields_from_json, project, Document},
    engine::{writes::BatchItem, EngineError, HexDBEngine},
    filter::Filter,
    hex::DocKey,
    lattice_config::Secret,
    users,
    wal::WalOp,
};
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub mod hubspot;
pub mod imports;
mod manage;
pub mod slack;
use ulid::Ulid;
use zeroize::Zeroizing;

pub const CONNECTIONS_TESSELLATION: &str = "_integrations_connections";
pub const RULES_TESSELLATION: &str = "_integrations_rules";
pub const IMPORT_JOBS_TESSELLATION: &str = "_integrations_import_jobs";
/// The field of an imported document that says where it came from (see `imports`).
pub const IMPORT_FIELD: &str = "import";
/// Captured events not yet turned into intents (partition-local).
pub const OUTBOX_TESSELLATION: &str = "_integration_outbox";
/// Unfinished deliveries (partition-local).
pub const DELIVERY_INTENTS_TESSELLATION: &str = "_integration_delivery_intents";
/// Finished deliveries, without their fields, until the retention period ends (partition-local).
pub const DELIVERY_HISTORY_TESSELLATION: &str = "_integration_delivery_history";
/// Every send attempt (partition-local).
pub const DELIVERY_ATTEMPTS_TESSELLATION: &str = "_integration_delivery_attempts";
/// The partition's restore hold and capture overflow (partition-local).
pub const DELIVERY_CONTROL_TESSELLATION: &str = "_integration_delivery_control";
const SNAPSHOT_FIELD: &str = "snapshot";
const PAYLOAD_FIELD: &str = "payload";
const MAX_SECRET: usize = 16 * 1024;
const MAX_FIELDS: usize = 100;
const PAGE: usize = 100;
/// Attempts in one round (from capture or a replay) before a retryable failure is a dead letter.
const MAX_INTEGRATION_ATTEMPTS: u32 = 10;
/// Attempts an intent can ever have (they're numbered in the low bits of their IDs).
const ATTEMPT_BITS: u32 = 20;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long after a send's timeout another worker may call it interrupted.
const LEASE_GRACE_MS: i64 = 5_000;
/// The longest retry delay a provider may ask for.
const MAX_RETRY_AFTER_MS: u64 = 24 * 60 * 60 * 1000;
/// How long a confirmation that partition 0's configuration is current is trusted.
const FRESHNESS: Duration = Duration::from_secs(2);
const WORKER_ACTOR: &str = "integration-worker";

/// The field of an integration document that is always sealed at rest.
pub fn sealed_field(tessellation: &str) -> Option<&'static str> {
    match tessellation {
        OUTBOX_TESSELLATION => Some(SNAPSHOT_FIELD),
        DELIVERY_INTENTS_TESSELLATION => Some(PAYLOAD_FIELD),
        _ => None,
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn hashed_id(context: &str, input: &str) -> Ulid {
    let hash = blake3::derive_key(context, input.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
}

fn doc_id(kind: &str, id: &str) -> Ulid {
    hashed_id("HexDB 2026 integration id v1", &format!("{kind}\0{id}"))
}

/// A committed change's stable identity: its partition, history, sequence, document and operation.
pub fn integration_event_id(partition: u32, history_id: &str, commit_seq: u64, tessellation: &str, source_id: &Ulid, operation: &str) -> String {
    let input = format!("{partition}\0{history_id}\0{commit_seq}\0{tessellation}\0{source_id}\0{operation}");
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

/// One intent per event, rule and destination, whichever worker creates it.
fn intent_id(event_id: &str, rule_id: &str, destination: &str) -> Ulid {
    hashed_id("HexDB 2026 integration intent id v1", &format!("{event_id}\0{rule_id}\0{destination}"))
}

/// An intent's attempts sort together, numbered from 1.
fn attempt_id(intent: Ulid, attempt: u32) -> Ulid {
    Ulid::from((u128::from(intent) & !((1u128 << ATTEMPT_BITS) - 1)) | u128::from(attempt))
}

/// Outbox records sort by capture time, then commit sequence; random bits keep two
/// Overseers' records apart.
fn outbox_doc_id(now: i64, seq: u64, index: usize) -> Ulid {
    let bytes = crate::crypt::random_bytes(2);
    let random = u128::from(seq) << 16 | u128::from(u16::from_be_bytes([bytes[0], bytes[1]]) ^ index as u16);
    Ulid::from_parts(u64::try_from(now).unwrap_or(0), random)
}

fn control_id() -> Ulid {
    doc_id("delivery-control", "partition")
}

fn invalid(message: &'static str) -> anyhow::Error {
    EngineError::Invalid(message.into()).into()
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
}

fn validate_fields(fields: &[String]) -> Result<()> {
    if fields.is_empty() || fields.len() > MAX_FIELDS {
        bail!(invalid("Specify 1 to 100 fields."));
    }
    let mut seen = BTreeSet::new();
    if fields.iter().any(|field| {
        field.len() > 256 || !field.split('.').all(identifier) || !seen.insert(field)
    }) {
        bail!(invalid("Field paths must be unique dotted identifiers."));
    }
    Ok(())
}

fn validate_names(values: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    if values.len() > MAX_FIELDS || values.iter().any(|value| !identifier(value) || !seen.insert(value)) {
        bail!(invalid("Names must be unique identifiers, with at most 100 entries."));
    }
    Ok(())
}

fn read_stored<T: DeserializeOwned>(doc: &Document) -> Result<T> {
    serde_json::from_value(doc.data_json()).map_err(|_| invalid("Stored integration configuration is invalid."))
}

fn contains_envelope(value: &Value) -> bool {
    crate::sealed::is_envelope(value)
        || match value {
            Value::Array(values) => values.iter().any(contains_envelope),
            Value::Object(values) => values.values().any(contains_envelope),
            _ => false,
        }
}

fn stored_document(tessellation: &str, id: Ulid, value: &impl Serialize) -> Result<Document> {
    let json = serde_json::to_value(value)?;
    let doc = Document { id, tessellation: tessellation.into(), data: infer_fields_from_json(&json), ttl: None };
    crate::sealed::wipe(json);
    Ok(doc)
}

/// Management representation. Credentials are accepted on writes but never serialized.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrationConnection {
    pub id: String,
    pub provider: String,
    pub account_id: String,
    pub name: String,
    pub owner: String,
    /// An existing, non-admin user, whose current permissions govern background work.
    pub principal_user_id: String,
    #[serde(default, skip_serializing)]
    pub credential: Option<String>,
    #[serde(default)]
    pub credential_ref: Option<String>,
    #[serde(default)]
    pub destination_tessellations: Vec<String>,
    /// Operator-approved, opaque destination references; never webhook URLs.
    #[serde(default)]
    pub allowed_destinations: Vec<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub checkpoint_namespace: String,
    #[serde(default)]
    pub created: i64,
    #[serde(default)]
    pub updated: i64,
}

impl IntegrationConnection {
    fn validate(&self) -> Result<()> {
        if !identifier(&self.id) || !identifier(&self.account_id) || self.name.is_empty() || self.name.len() > 128 {
            bail!(invalid("Connection id, account id and name are invalid."));
        }
        if !matches!(self.provider.as_str(), "slack" | "hubspot") {
            bail!(invalid("Provider must be slack or hubspot."));
        }
        if Ulid::from_string(&self.owner).is_err() || Ulid::from_string(&self.principal_user_id).is_err() {
            bail!(invalid("Connection owner and principal are required."));
        }
        if self.credential.as_ref().is_some_and(|s| s.is_empty() || s.len() > MAX_SECRET) {
            bail!(invalid("Credential must be 1 to 16384 bytes."));
        }
        validate_names(&self.destination_tessellations)?;
        validate_names(&self.allowed_destinations)?;
        Ok(())
    }

    fn same_grants(&self, other: &Self) -> bool {
        self.id == other.id
            && self.provider == other.provider
            && self.account_id == other.account_id
            && self.name == other.name
            && self.owner == other.owner
            && self.principal_user_id == other.principal_user_id
            && self.destination_tessellations == other.destination_tessellations
            && self.allowed_destinations == other.allowed_destinations
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredConnection {
    connection: IntegrationConnection,
    /// Ciphertext bound to the immutable checkpoint namespace.
    sealed_credential: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationRule {
    pub id: String,
    pub name: String,
    pub connection_id: String,
    pub event: String,
    pub tessellations: Vec<String>,
    #[serde(default)]
    pub filter: Value,
    pub fields: Vec<String>,
    pub destination: String,
    /// Add a link to the document in the admin UI, which needs a normal sign-in to open.
    #[serde(default)]
    pub link: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub created: i64,
    #[serde(default)]
    pub updated: i64,
}

impl NotificationRule {
    fn validate(&self) -> Result<()> {
        if !identifier(&self.id) || !identifier(&self.connection_id) || !identifier(&self.destination) || self.name.is_empty() || self.name.len() > 128 {
            bail!(invalid("Rule identifiers or name are invalid."));
        }
        if self.event != "document.created" {
            bail!(invalid("The supported event is document.created."));
        }
        validate_names(&self.tessellations)?;
        if self.tessellations.is_empty() {
            bail!(invalid("A rule needs at least one tessellation."));
        }
        validate_fields(&self.fields)?;
        Filter::parse(&self.filter).map_err(|_| invalid("Rule filter is invalid."))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportJob {
    pub id: String,
    pub name: String,
    pub source_connection_id: String,
    /// The provider's properties to import (for HubSpot, contact property names).
    pub fields: Vec<String>,
    /// A document field for a property, where it isn't the property's own name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename: BTreeMap<String, String>,
    /// Hours between full reconciliations (archives, merges, missed changes); 0 never.
    #[serde(default = "default_reconcile_hours")]
    pub reconcile_hours: u32,
    pub destination_tessellation: String,
    /// A five-field cron expression or supported cron alias.
    pub schedule: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub created: i64,
    #[serde(default)]
    pub updated: i64,
}

fn default_reconcile_hours() -> u32 {
    24
}

impl ImportJob {
    /// The document field a property is imported into.
    pub fn target<'a>(&'a self, property: &'a str) -> &'a str {
        self.rename.get(property).map_or(property, String::as_str)
    }

    fn validate(&self) -> Result<()> {
        if !identifier(&self.id) || !identifier(&self.source_connection_id) || !identifier(&self.destination_tessellation) || self.name.is_empty() || self.name.len() > 128 {
            bail!(invalid("Import job identifiers or name are invalid."));
        }
        validate_fields(&self.fields)?;
        if self.fields.iter().any(|f| f.contains('.')) || self.rename.keys().any(|p| !self.fields.contains(p)) {
            bail!(invalid("Import fields are property names, and rename only names imported properties."));
        }
        let mut targets = BTreeSet::new();
        if self.fields.iter().map(|p| self.target(p)).any(|t| !identifier(t) || t.contains('.') || t == IMPORT_FIELD || t.starts_with('_') || !targets.insert(t)) {
            bail!(invalid("Each imported property needs its own document field, not 'import' or one starting with '_'."));
        }
        if self.reconcile_hours > 24 * 365 {
            bail!(invalid("Reconcile at least once a year, or set reconcile_hours to 0."));
        }
        if self.schedule.len() > 128 || crate::functions::Cron::parse(&self.schedule).is_err() {
            bail!(invalid("Import schedule must be a valid cron expression."));
        }
        Ok(())
    }
}


/// Only already-authorized fields may be put in an adapter input.
#[derive(Clone, Serialize, Deserialize)]
pub struct AdapterInput {
    pub event_id: String,
    pub connection_id: String,
    pub connection_revision: u64,
    pub rule_id: String,
    pub rule_revision: u64,
    pub operation: String,
    /// The rule's name, shown as the message's heading.
    pub title: String,
    /// The document in the admin UI, when the rule asks for a link and the lattice has a
    /// public address. Opening it needs a normal sign-in.
    pub link: Option<String>,
    pub fields: Value,
    pub destination_ref: String,
}

impl Drop for AdapterInput {
    fn drop(&mut self) {
        crate::sealed::wipe(std::mem::take(&mut self.fields));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationEventKind {
    Created,
    Updated,
    Deleted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AdapterOutcome {
    /// `receipt` is a non-secret provider identifier, never a response body.
    Delivered { receipt: Option<String> },
    Retry { error_code: String, retry_after_ms: u64 },
    OutcomeUnknown { error_code: String },
    DeadLetter { error_code: String },
}

fn valid_adapter_outcome(outcome: &AdapterOutcome) -> bool {
    let valid_code = |code: &str| {
        matches!(code, "timeout" | "interrupted" | "network_error" | "invalid_response" | "unavailable" | "provider_rejected")
            || slack::is_error_code(code)
            || (code.len() == 3 && code.bytes().all(|c| c.is_ascii_digit()) && code.parse::<u16>().is_ok_and(|n| (100..=599).contains(&n)))
    };
    match outcome {
        AdapterOutcome::Delivered { receipt } => receipt.as_deref().is_none_or(identifier),
        AdapterOutcome::Retry { error_code, .. }
        | AdapterOutcome::OutcomeUnknown { error_code }
        | AdapterOutcome::DeadLetter { error_code } => valid_code(error_code),
    }
}

/// A provider's transport. It gets only the approved projection and the connection's
/// credential, and must return `OutcomeUnknown` when the provider may have accepted a
/// message it can't confirm.
pub trait DeliveryAdapter: Send + Sync {
    fn deliver<'a>(&'a self, input: &'a AdapterInput, credential: &'a Secret) -> Pin<Box<dyn Future<Output = AdapterOutcome> + Send + 'a>>;
}

/// A rule an event was captured for, at the revision current when it was committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedRule {
    pub rule_id: String,
    pub revision: u64,
}

/// Which fields of a document were captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapturedFields {
    /// Every field (a filter searches all text).
    All,
    Paths(BTreeSet<String>),
}

impl CapturedFields {
    fn none() -> Self {
        CapturedFields::Paths(BTreeSet::new())
    }

    fn add(&mut self, other: CapturedFields) {
        match (&mut *self, other) {
            (CapturedFields::All, _) => {}
            (_, CapturedFields::All) => *self = CapturedFields::All,
            (CapturedFields::Paths(mine), CapturedFields::Paths(theirs)) => mine.extend(theirs),
        }
    }

    /// True if everything `needed` names was captured (a path inside a captured one is).
    fn covers(&self, needed: &CapturedFields) -> bool {
        match (self, needed) {
            (CapturedFields::All, _) => true,
            (CapturedFields::Paths(_), CapturedFields::All) => false,
            (CapturedFields::Paths(have), CapturedFields::Paths(want)) => {
                want.iter().all(|path| have.iter().any(|captured| crate::access::is_within(path, captured)))
            }
        }
    }

    fn project(&self, json: &Value) -> Value {
        match self {
            CapturedFields::All => json.clone(),
            CapturedFields::Paths(paths) => project(json, &paths.iter().cloned().collect::<Vec<_>>()),
        }
    }
}

/// The fields a rule's decision and projection need for a principal: the rule's filter
/// and fields, and the row filters that decide what the principal may read.
fn needed_fields(rule: &NotificationRule, scope: &Scope) -> Result<CapturedFields> {
    let filter = Filter::parse(&rule.filter).map_err(|_| invalid("Stored rule filter is invalid."))?;
    let (mut paths, all_text) = filter.referenced_paths();
    let (row_paths, row_all_text) = scope.referenced_paths();
    if all_text || row_all_text {
        return Ok(CapturedFields::All);
    }
    paths.extend(row_paths);
    paths.extend(rule.fields.iter().cloned());
    // The ID is the document's own, not a captured field.
    Ok(CapturedFields::Paths(paths.into_iter().filter(|p| p != "_id").collect()))
}

/// An event captured with the write that caused it, until the worker turns it into intents.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutboxRecord {
    pub event_id: String,
    pub partition: u32,
    pub history_id: String,
    pub commit_seq: u64,
    pub source_tessellation: String,
    pub source_id: String,
    pub operation: String,
    /// The trigger whose write this was, if one.
    #[serde(default)]
    pub origin: Option<String>,
    pub rules: Vec<CapturedRule>,
    pub fields: CapturedFields,
    /// The captured fields (sealed at rest).
    pub snapshot: Value,
    pub created: i64,
}

impl Drop for OutboxRecord {
    fn drop(&mut self) {
        crate::sealed::wipe(std::mem::take(&mut self.snapshot));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Waiting to be sent (or waiting for its rule, connection or a hold).
    Pending,
    /// Failed in a way worth trying again, at `next_attempt_ms`.
    Retry,
    /// Handed to the provider; the outcome isn't recorded yet.
    Sending,
    /// Held by an operator.
    Paused,
    /// The provider may have accepted it: sent again only by an operator's replay.
    OutcomeUnknown,
    /// Can't be sent as things are: retries ran out, or the provider or HexDB refused it.
    DeadLetter,
    /// Finished: the provider confirmed it.
    Delivered,
    /// Finished: its rule was deleted, or the event no longer matches it.
    Skipped,
    /// Finished: an operator gave it up.
    Discarded,
}

impl DeliveryState {
    pub fn finished(self) -> bool {
        matches!(self, DeliveryState::Delivered | DeliveryState::Skipped | DeliveryState::Discarded)
    }
}

/// One event's delivery for one rule and destination.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryIntent {
    pub id: String,
    pub event_id: String,
    pub partition: u32,
    pub source_tessellation: String,
    pub source_id: String,
    pub operation: String,
    /// When the event was committed.
    pub event_created: i64,
    pub rule_id: String,
    pub rule_revision: u64,
    pub connection_id: String,
    pub connection_revision: u64,
    pub destination: String,
    pub state: DeliveryState,
    pub attempts: u32,
    /// `attempts` when the current round began (capture or the last replay).
    pub attempts_at_replay: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_token: Option<String>,
    /// When it's due; while sending, when another worker may call the send interrupted.
    pub next_attempt_ms: i64,
    pub last_error_code: Option<String>,
    pub last_attempt_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    pub fields: CapturedFields,
    /// The captured fields (sealed at rest; removed once finished).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    pub created: i64,
    pub updated: i64,
}

impl Drop for DeliveryIntent {
    fn drop(&mut self) {
        if let Some(payload) = self.payload.take() {
            crate::sealed::wipe(payload);
        }
    }
}

impl DeliveryIntent {
    /// The management view: no captured fields, send token or source document ID.
    pub fn summary(&self) -> Value {
        json!({
            "id": self.id, "event_id": self.event_id, "partition": self.partition,
            "source_tessellation": self.source_tessellation, "operation": self.operation,
            "event_created": self.event_created, "rule_id": self.rule_id, "rule_revision": self.rule_revision,
            "connection_id": self.connection_id, "connection_revision": self.connection_revision,
            "destination": self.destination, "state": self.state, "attempts": self.attempts,
            "next_attempt_ms": (!self.state.finished() && self.next_attempt_ms != i64::MAX).then_some(self.next_attempt_ms),
            "last_error_code": self.last_error_code, "last_attempt_ms": self.last_attempt_ms,
            "receipt": self.receipt, "created": self.created, "updated": self.updated,
            "recovery": self.recovery(),
        })
    }

    /// What an operator can do about this delivery, if anything.
    pub fn recovery(&self) -> Option<&'static str> {
        let code = self.last_error_code.as_deref().unwrap_or_default();
        match self.state {
            DeliveryState::OutcomeUnknown => Some(
                "The provider may have posted this message. Check the destination: replay only if it's missing (a replay can post it twice), otherwise discard.",
            ),
            DeliveryState::DeadLetter => Some(slack::recovery(code).unwrap_or(
                "Delivery stopped after repeated failures. Fix the cause shown in the attempts, then replay, or discard.",
            )),
            DeliveryState::Paused => Some("Paused by an operator. Replay to send it, or discard."),
            DeliveryState::Retry if code == "429" => Some("The provider is rate limiting this connection; it is retried when the provider allows."),
            _ => None,
        }
    }

    fn doc_id(&self) -> Result<Ulid> {
        Ulid::from_string(&self.id).map_err(|_| invalid("Stored delivery intent id is invalid."))
    }

    /// The captured document, if its fields are readable.
    fn document(&self) -> Option<Document> {
        let payload = self.payload.as_ref().filter(|p| !contains_envelope(p))?;
        Some(Document {
            id: Ulid::from_string(&self.source_id).ok()?,
            tessellation: self.source_tessellation.clone(),
            data: infer_fields_from_json(payload),
            ttl: None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryAttempt {
    pub id: String,
    pub intent_id: String,
    pub event_id: String,
    pub attempt: u32,
    pub outcome: AdapterOutcome,
    pub rule_revision: u64,
    pub at: i64,
    pub actor: String,
}

/// Restored or cloned data: dispatch waits until an administrator reconciles it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryHold {
    pub reason: String,
    pub since: i64,
}

/// The backlog reached `integrations.max_backlog`: capture stopped, events since are missed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureOverflow {
    pub since: i64,
    pub backlog: usize,
    /// Events not captured since (counted while this Overseer ran).
    pub missed: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryControl {
    #[serde(default)]
    pub hold: Option<DeliveryHold>,
    #[serde(default)]
    pub overflow: Option<CaptureOverflow>,
    #[serde(default)]
    pub updated: i64,
}

/// What a restored lattice does with the deliveries it restored, when its hold is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoredWork {
    /// Send them: any the original lattice sent after the restore point goes again.
    Resume,
    /// Mark them outcome unknown, for an operator to replay or discard each.
    MarkUnknown,
}

/// Which tessellations a partition captures, and for which rules.
#[derive(Default)]
pub(crate) struct CaptureIndex {
    tessellations: HashMap<String, CaptureEntry>,
    /// Capture overflowed: nothing is captured until an administrator resumes it.
    stopped: bool,
    /// This partition's position when the index was built: the rules apply after it.
    activated_seq: u64,
}

struct CaptureEntry {
    /// Each rule with its filter: a creation no rule's filter matches can never be
    /// delivered, so it isn't captured at all.
    rules: Vec<(CapturedRule, Filter)>,
    fields: CapturedFields,
}

/// Whether a delivery may go ahead now.
enum Decision {
    Send(Box<AdapterInput>),
    /// The event doesn't match the rule.
    NoMatch,
    /// Not now: the rule or connection is paused.
    Wait,
    /// Not as things are: a grant was revoked, or the captured fields don't suffice.
    Refused(&'static str),
}

/// A partition's delivery state, for the management API.
#[derive(Serialize)]
pub struct DeliveryStatus {
    pub partition: u32,
    pub control: DeliveryControl,
    pub outbox: usize,
    pub active: usize,
    pub finished: usize,
    pub max_backlog: usize,
    pub capturing: Vec<CaptureSummary>,
    pub activated_seq: u64,
    pub adapters: Vec<String>,
    /// Unfinished deliveries by state (pending, retry, sending, paused, outcome_unknown,
    /// dead_letter), as this Overseer last counted them.
    pub by_state: BTreeMap<String, usize>,
}

#[derive(Serialize)]
pub struct CaptureSummary {
    pub tessellation: String,
    pub rules: Vec<CapturedRule>,
}

impl HexDBEngine {
    async fn stored_connection(&self, id: &str) -> Result<Option<StoredConnection>> {
        self.get_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", id)).await?
            .map(|doc| read_stored(&doc)).transpose()
    }

    async fn list_integration_records<T: DeserializeOwned>(&self, tess: &str) -> Result<Vec<T>> {
        if !self.tessellation_exists(tess) {
            return Ok(Vec::new());
        }
        self.list_documents(tess, None, usize::MAX).await?.documents.iter().map(read_stored).collect()
    }

    pub async fn list_integration_connections(&self) -> Result<Vec<IntegrationConnection>> {
        let mut list: Vec<IntegrationConnection> = self.list_integration_records::<StoredConnection>(CONNECTIONS_TESSELLATION).await?
            .into_iter().map(|stored| stored.connection).collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_integration_connection(&self, id: &str) -> Result<Option<IntegrationConnection>> {
        Ok(self.stored_connection(id).await?.map(|stored| stored.connection))
    }

    /// Admins approve principals, grants and credentials. An integration operator
    /// may pause/resume, but cannot widen an approved configuration.
    pub async fn save_integration_connection(&self, mut connection: IntegrationConnection, actor: &Principal, create: bool) -> Result<IntegrationConnection> {
        actor.require_action(Action::Integrations)?;
        self.ensure_writable()?;
        connection.validate()?;
        if connection.destination_tessellations.iter().any(|name| self.is_system_tessellation(name)) {
            bail!(invalid("Integration destinations cannot be system tessellations."));
        }
        let _lock = self.integrations_lock.lock().await;
        let old = self.stored_connection(&connection.id).await?;
        match (&old, create) {
            (Some(_), true) => bail!(EngineError::Conflict("Integration connection already exists.".into())),
            (None, false) => bail!(EngineError::NotFound("Integration connection not found.".into())),
            _ => {}
        }
        if create || connection.credential.is_some() || old.as_ref().is_some_and(|old| !connection.same_grants(&old.connection)) {
            actor.require_admin()?;
        }
        let principal = users::principal_for(self, &connection.principal_user_id, "integration").await
            .map_err(|_| invalid("Integration principal is unavailable."))?;
        if users::get_user(self, &connection.owner).await?.is_none() {
            bail!(invalid("Connection owner is unavailable."));
        }
        if principal.is_admin() {
            bail!(invalid("An integration principal must not be an administrator."));
        }
        let now = jiff::Timestamp::now().as_millisecond();
        let mut sealed_credential = None;
        if let Some(old) = &old {
            connection.created = old.connection.created;
            connection.revision = old.connection.revision.checked_add(1).ok_or_else(|| invalid("Connection revision exhausted."))?;
            connection.checkpoint_namespace.clone_from(&old.connection.checkpoint_namespace);
            connection.credential_ref.clone_from(&old.connection.credential_ref);
            sealed_credential.clone_from(&old.sealed_credential);
        } else {
            connection.created = now;
            connection.revision = 1;
            connection.checkpoint_namespace = format!("integration:{}", Ulid::generate());
            connection.credential_ref = None;
        }
        if old.as_ref().is_some_and(|old| old.connection.provider != connection.provider) && connection.credential.is_none() {
            bail!(invalid("Changing a connection's provider needs a new credential."));
        }
        if let Some(secret) = connection.credential.take() {
            let secret = Zeroizing::new(secret);
            if connection.provider == "slack" {
                slack::check_webhook(&secret, &self.config.integrations).map_err(invalid)?;
            }
            let aad = format!("hexdb-integration-credential:{}", connection.checkpoint_namespace);
            sealed_credential = Some(STANDARD.encode(self.lattice_keys.seal(secret.as_bytes(), aad.as_bytes())));
            connection.credential_ref = Some(self.lattice_keys.fingerprint(secret.as_bytes()));
        }
        if sealed_credential.is_none() {
            bail!(invalid("A credential is required."));
        }
        connection.updated = now;
        let stored = StoredConnection { connection: connection.clone(), sealed_credential };
        self.put_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", &connection.id), serde_json::to_value(stored)?, None).await?;
        Ok(connection)
    }

    /// Open a connection's credential for an adapter, after its operation has
    /// been authorized. This must never be serialized or returned by an API.
    async fn integration_credential(&self, id: &str) -> Result<crate::lattice_config::Secret> {
        let stored = self.stored_connection(id).await?.ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?;
        if !stored.connection.enabled {
            bail!(EngineError::Forbidden("Integration connection is paused.".into()));
        }
        let principal = users::principal_for(self, &stored.connection.principal_user_id, "integration").await?;
        if principal.is_admin() {
            bail!(EngineError::Forbidden("An integration principal must not be an administrator.".into()));
        }
        Self::open_integration_credential(self, stored)
    }

    /// A stored connection's credential, paused or not: for an operator's connection test.
    fn open_integration_credential(&self, stored: StoredConnection) -> Result<crate::lattice_config::Secret> {
        let sealed = stored.sealed_credential.ok_or_else(|| invalid("Integration credential is missing."))?;
        let bytes = STANDARD.decode(sealed).map_err(|_| invalid("Integration credential is unreadable."))?;
        let aad = format!("hexdb-integration-credential:{}", stored.connection.checkpoint_namespace);
        let plain = self.lattice_keys.open(&bytes, aad.as_bytes()).ok_or_else(|| invalid("Integration credential is unreadable."))?;
        let text = String::from_utf8(plain).map_err(|_| invalid("Integration credential is unreadable."))?;
        Ok(crate::lattice_config::Secret::from_env(&text))
    }

    pub async fn delete_integration_connection(&self, id: &str, actor: &Principal) -> Result<bool> {
        actor.require_admin()?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        if self.stored_connection(id).await?.is_none() {
            return Ok(false);
        }
        if self.list_notification_rules().await?.iter().any(|r| r.connection_id == id)
            || self.list_import_jobs().await?.iter().any(|j| j.source_connection_id == id)
        {
            bail!(EngineError::Conflict("Connection is used by a rule or import job.".into()));
        }
        self.delete_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", id)).await?;
        Ok(true)
    }

    pub async fn list_notification_rules(&self) -> Result<Vec<NotificationRule>> {
        let mut list: Vec<NotificationRule> = self.list_integration_records(RULES_TESSELLATION).await?;
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_notification_rule(&self, id: &str) -> Result<Option<NotificationRule>> {
        self.get_system_document(RULES_TESSELLATION, doc_id("rule", id)).await?.map(|doc| read_stored(&doc)).transpose()
    }

    pub async fn save_notification_rule(&self, mut rule: NotificationRule, actor: &Principal, create: bool) -> Result<NotificationRule> {
        actor.require_admin()?;
        self.ensure_writable()?;
        rule.validate()?;
        let _lock = self.integrations_lock.lock().await;
        let connection = self.stored_connection(&rule.connection_id).await?
            .ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?.connection;
        if connection.provider != "slack" || !connection.allowed_destinations.contains(&rule.destination) {
            bail!(EngineError::Forbidden("Destination is not granted to the connection.".into()));
        }
        let principal = users::principal_for(self, &connection.principal_user_id, "integration").await?;
        if principal.is_admin() {
            bail!(EngineError::Forbidden("An integration principal must not be an administrator.".into()));
        }
        for tessellation in &rule.tessellations {
            if self.is_system_tessellation(tessellation) {
                bail!(invalid("Integration rules cannot read system tessellations."));
            }
            principal.require(Permission::Read, tessellation)?;
        }
        let old = self.get_notification_rule(&rule.id).await?;
        match (&old, create) {
            (Some(_), true) => bail!(EngineError::Conflict("Integration rule already exists.".into())),
            (None, false) => bail!(EngineError::NotFound("Integration rule not found.".into())),
            _ => {}
        }
        let now = jiff::Timestamp::now().as_millisecond();
        rule.created = old.as_ref().map_or(now, |r| r.created);
        rule.revision = old.as_ref().map_or(Some(1), |r| r.revision.checked_add(1)).ok_or_else(|| invalid("Rule revision exhausted."))?;
        rule.updated = now;
        self.put_system_document(RULES_TESSELLATION, doc_id("rule", &rule.id), serde_json::to_value(&rule)?, None).await?;
        Ok(rule)
    }

    pub async fn delete_notification_rule(&self, id: &str, actor: &Principal) -> Result<bool> {
        actor.require_admin()?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        if self.get_notification_rule(id).await?.is_none() {
            return Ok(false);
        }
        self.delete_system_document(RULES_TESSELLATION, doc_id("rule", id)).await?;
        Ok(true)
    }

    pub async fn list_import_jobs(&self) -> Result<Vec<ImportJob>> {
        let mut list: Vec<ImportJob> = self.list_integration_records(IMPORT_JOBS_TESSELLATION).await?;
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_import_job(&self, id: &str) -> Result<Option<ImportJob>> {
        self.get_system_document(IMPORT_JOBS_TESSELLATION, doc_id("import", id)).await?.map(|doc| read_stored(&doc)).transpose()
    }

    pub async fn save_import_job(&self, mut job: ImportJob, actor: &Principal, create: bool) -> Result<ImportJob> {
        actor.require_admin()?;
        self.ensure_writable()?;
        job.validate()?;
        imports::check_job(&job)?;
        let _lock = self.integrations_lock.lock().await;
        let connection = self.stored_connection(&job.source_connection_id).await?
            .ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?.connection;
        if self.is_system_tessellation(&job.destination_tessellation)
            || connection.provider != "hubspot" || !connection.destination_tessellations.contains(&job.destination_tessellation) {
            bail!(EngineError::Forbidden("Destination is not granted to the connection.".into()));
        }
        let principal = users::principal_for(self, &connection.principal_user_id, "integration").await?;
        if principal.is_admin() {
            bail!(EngineError::Forbidden("An integration principal must not be an administrator.".into()));
        }
        principal.require(Permission::Write, &job.destination_tessellation)?;
        let old = self.get_import_job(&job.id).await?;
        match (&old, create) {
            (Some(_), true) => bail!(EngineError::Conflict("Import job already exists.".into())),
            (None, false) => bail!(EngineError::NotFound("Import job not found.".into())),
            _ => {}
        }
        let now = jiff::Timestamp::now().as_millisecond();
        job.created = old.as_ref().map_or(now, |j| j.created);
        job.revision = old.as_ref().map_or(Some(1), |j| j.revision.checked_add(1)).ok_or_else(|| invalid("Import job revision exhausted."))?;
        job.updated = now;
        self.put_system_document(IMPORT_JOBS_TESSELLATION, doc_id("import", &job.id), serde_json::to_value(&job)?, None).await?;
        Ok(job)
    }

    pub async fn delete_import_job(&self, id: &str, actor: &Principal) -> Result<bool> {
        actor.require_admin()?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        if self.get_import_job(id).await?.is_none() {
            return Ok(false);
        }
        self.delete_system_document(IMPORT_JOBS_TESSELLATION, doc_id("import", id)).await?;
        self.forget_import(id).await?;
        Ok(true)
    }

    /// Obtain a credential only for an import that currently passes all grants.
    pub async fn authorize_integration_import_with_credential(
        &self, job_id: &str, doc: &Document, old: Option<&Document>,
    ) -> Result<(Principal, crate::lattice_config::Secret)> {
        let _lock = self.integrations_lock.lock().await;
        let principal = self.authorize_integration_import(job_id, doc, old).await?;
        let job = self.get_import_job(job_id).await?.ok_or_else(|| EngineError::NotFound("Import job not found.".into()))?;
        let secret = self.integration_credential(&job.source_connection_id).await?;
        Ok((principal, secret))
    }

    /// Check a mapped import against the job's field allowlist and current write policy.
    /// The caller must perform the write using the returned principal's normal write path.
    pub async fn authorize_integration_import(&self, job_id: &str, doc: &Document, old: Option<&Document>) -> Result<Principal> {
        let job = self.get_import_job(job_id).await?.ok_or_else(|| EngineError::NotFound("Import job not found.".into()))?;
        let connection = self.stored_connection(&job.source_connection_id).await?
            .ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?.connection;
        if !job.enabled || !connection.enabled {
            bail!(EngineError::Forbidden("Import job or connection is paused.".into()));
        }
        if self.is_system_tessellation(&doc.tessellation)
            || connection.provider != "hubspot"
            || doc.tessellation != job.destination_tessellation
            || !connection.destination_tessellations.contains(&doc.tessellation)
        {
            bail!(EngineError::Forbidden("Destination is not granted to the import job.".into()));
        }
        if old.is_some_and(|old| old.id != doc.id || old.tessellation != doc.tessellation) {
            bail!(invalid("The old import document does not match the new document."));
        }
        let data = doc.data_json();
        // The approved fields, and the import's own provenance.
        let granted: BTreeSet<&str> = job.fields.iter().map(|p| job.target(p)).chain([IMPORT_FIELD]).collect();
        if data.as_object().is_none_or(|fields| fields.keys().any(|k| !granted.contains(k.as_str()))) {
            bail!(EngineError::Forbidden("Import contains a field not granted to the job.".into()));
        }
        let principal = users::principal_for(self, &connection.principal_user_id, "integration").await?;
        if principal.is_admin() {
            bail!(EngineError::Forbidden("An integration principal must not be an administrator.".into()));
        }
        principal.require(Permission::Write, &doc.tessellation)?;
        let scope = principal.scope(&doc.tessellation, Action::Write);
        if !scope.allows(doc) || old.is_some_and(|old| !scope.allows(old)) {
            bail!(EngineError::Forbidden("The integration principal cannot write this row.".into()));
        }
        scope.check_replace(&data, old)?;
        Ok(principal)
    }
}

/// How a due intent stands after the worker looked at it.
enum Begin {
    Send { token: String, input: Box<AdapterInput>, credential: Secret, adapter: Arc<dyn DeliveryAdapter> },
    /// Look again at this time.
    Later(i64),
    /// Nothing to send (finished, dead-lettered, waiting for an operator, or gone).
    Done,
}

impl HexDBEngine {
    /// Send this provider's deliveries with `adapter`.
    pub fn register_integration_adapter(&self, provider: &str, adapter: Arc<dyn DeliveryAdapter>) {
        self.integration_adapters.write().unwrap().insert(provider.to_string(), adapter);
        self.integration_dispatch.notify_one();
    }

    fn integration_adapter(&self, provider: &str) -> Option<Arc<dyn DeliveryAdapter>> {
        self.integration_adapters.read().unwrap().get(provider).cloned()
    }

    fn max_integration_backlog(&self) -> usize {
        self.config.integrations.max_backlog.max(1)
    }

    // -----------------------------------------------------------------------
    // Capture
    // -----------------------------------------------------------------------

    /// Rebuild which tessellations this hex captures, from the rules, connections and
    /// principals it has. Runs at startup, after every write to those (here or
    /// replicated), and on the worker's timer. A failure keeps the previous index.
    pub async fn refresh_integration_capture(&self) {
        match self.build_capture_index().await {
            Ok(index) => *self.integration_capture.write().unwrap() = Arc::new(index),
            Err(e) => tracing::warn!("⚠️ Couldn't read the integration rules to decide what to capture: {:#}", e),
        }
    }

    async fn build_capture_index(&self) -> Result<CaptureIndex> {
        let mut index = CaptureIndex { activated_seq: self.changes.published_seq(), ..Default::default() };
        index.stopped = self.integration_delivery_control().await?.overflow.is_some();
        for rule in self.list_notification_rules().await? {
            if !rule.enabled || rule.event != "document.created" {
                continue;
            }
            let Some(stored) = self.stored_connection(&rule.connection_id).await? else { continue };
            // A principal that's gone still captures: its deliveries are refused where an operator sees them.
            let principal = users::principal_for(self, &stored.connection.principal_user_id, "integration").await.ok();
            for tessellation in &rule.tessellations {
                let scope = principal.as_ref().map(|p| p.scope(tessellation, Action::Read)).unwrap_or_default();
                let (fields, filter) = match (needed_fields(&rule, &scope), Filter::parse(&rule.filter)) {
                    (Ok(fields), Ok(filter)) => (fields, filter),
                    _ => {
                        tracing::warn!("⚠️ Integration rule '{}' has an invalid filter; it captures nothing.", rule.id);
                        continue;
                    }
                };
                let entry = index.tessellations.entry(tessellation.clone()).or_insert_with(|| CaptureEntry { rules: Vec::new(), fields: CapturedFields::none() });
                entry.rules.push((CapturedRule { rule_id: rule.id.clone(), revision: rule.revision }, filter));
                entry.fields.add(fields);
            }
        }
        Ok(index)
    }

    /// Add an outbox record, to the commit that creates it, for each created document of a
    /// tessellation an enabled rule watches. Called under the commit lock: `created` indexes
    /// `items`, and item `i` is committed at `first + i`.
    pub(crate) fn capture_integration_events(&self, items: &mut Vec<BatchItem>, created: &[usize], first: u64, origin: Option<&str>) -> Result<()> {
        let index = self.integration_capture.read().unwrap().clone();
        // A document restored from the trash isn't a new one.
        if index.tessellations.is_empty() || crate::engine::deletes::is_restoring() {
            return Ok(());
        }
        let partition = self.my_partition().unwrap_or(0);
        let history = self.history_id();
        let now = now_ms();
        let mut outbox = Vec::new();
        for &i in created {
            let Some(item) = items.get(i) else { continue };
            let WalOp::Put(document) = &item.op else { continue };
            let Some(entry) = index.tessellations.get(&item.key.tessellation) else { continue };
            if index.stopped {
                self.integration_missed.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let seq = first + i as u64;
            let operation = "document.created";
            let unsealed = crate::sealed::unsealed(document);
            // Only the rules whose filter the new document matches; none, nothing to capture.
            let rules: Vec<CapturedRule> = entry.rules.iter().filter(|(_, filter)| filter.matches(&unsealed)).map(|(rule, _)| rule.clone()).collect();
            if rules.is_empty() {
                continue;
            }
            let full = unsealed.data_json();
            drop(unsealed);
            // A backfilled or reconciled import is a copy of what exists elsewhere, not a
            // new record: only a live import counts (and only HexDB's own, signed).
            if imports::ImportMeta::verify(self, &item.key.tessellation, document.id, &full).is_some_and(|meta| meta.origin != "live") {
                crate::sealed::wipe(full);
                continue;
            }
            let snapshot = entry.fields.project(&full);
            crate::sealed::wipe(full);
            let record = OutboxRecord {
                event_id: integration_event_id(partition, &history, seq, &item.key.tessellation, &document.id, operation),
                partition,
                history_id: history.clone(),
                commit_seq: seq,
                source_tessellation: item.key.tessellation.clone(),
                source_id: document.id.to_string(),
                operation: operation.into(),
                origin: origin.map(str::to_string),
                rules,
                fields: entry.fields.clone(),
                snapshot,
                created: now,
            };
            let id = outbox_doc_id(now, seq, i);
            let doc = stored_document(OUTBOX_TESSELLATION, id, &record)?;
            let doc = self.sealer.seal_document(&doc, &[SNAPSHOT_FIELD.to_string()]);
            outbox.push(BatchItem { key: DocKey::new(OUTBOX_TESSELLATION, id), op: WalOp::Put(doc), expected_seq: None });
        }
        if !outbox.is_empty() {
            self.ensure_system_tessellation(OUTBOX_TESSELLATION)?;
            items.extend(outbox);
            self.integration_captured.notify_one();
        }
        Ok(())
    }

    /// Turn up to a page of outbox records into intents, in one commit that deletes them.
    /// Returns how many records it took.
    pub async fn capture_integration_outbox(&self) -> Result<usize> {
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        self.capture_outbox_page().await
    }

    async fn capture_outbox_page(&self) -> Result<usize> {
        if !self.tessellation_exists(OUTBOX_TESSELLATION) {
            return Ok(0);
        }
        let page = self.list_documents(OUTBOX_TESSELLATION, None, PAGE).await?;
        if page.documents.is_empty() {
            return Ok(0);
        }
        let rules: HashMap<String, NotificationRule> = self.list_notification_rules().await?.into_iter().map(|r| (r.id.clone(), r)).collect();
        let now = now_ms();
        let (mut puts, mut deletes, mut scheduled, mut states) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for doc in &page.documents {
            // Bounded commits however many rules watch a tessellation.
            if puts.len() >= 5 * PAGE {
                break;
            }
            deletes.push((OUTBOX_TESSELLATION.to_string(), doc.id));
            let record: OutboxRecord = match read_stored(doc) {
                Ok(record) => record,
                Err(_) => {
                    tracing::error!("❌ Integration outbox record {} is unreadable; nothing can be delivered from it.", doc.id);
                    self.audit(WORKER_ACTOR, "integration.capture.unreadable", &doc.id.to_string(), json!({})).await;
                    continue;
                }
            };
            for intent in self.intents_for_record(&record, &rules, now).await? {
                let id = intent.doc_id()?;
                // One intent per event, rule and destination: one that exists stands.
                if self.get_system_document(DELIVERY_INTENTS_TESSELLATION, id).await?.is_some()
                    || self.get_system_document(DELIVERY_HISTORY_TESSELLATION, id).await?.is_some()
                {
                    continue;
                }
                if matches!(intent.state, DeliveryState::Pending) {
                    scheduled.push((id, intent.next_attempt_ms));
                }
                states.push((id, intent.state));
                puts.push(stored_document(DELIVERY_INTENTS_TESSELLATION, id, &intent)?);
            }
        }
        let taken = deletes.len();
        self.commit_system(puts, deletes).await?;
        self.integration_states.lock().unwrap().extend(states);
        if !scheduled.is_empty() {
            self.integration_schedule.lock().unwrap().extend(scheduled);
            self.integration_dispatch.notify_one();
        }
        Ok(taken)
    }

    /// The intents an event makes: one per rule it was captured for that still exists and
    /// matches. A refusal is a dead letter an operator sees; a pause leaves it pending.
    async fn intents_for_record(&self, record: &OutboxRecord, rules: &HashMap<String, NotificationRule>, now: i64) -> Result<Vec<DeliveryIntent>> {
        let readable = !contains_envelope(&record.snapshot);
        let source = Ulid::from_string(&record.source_id).map_err(|_| invalid("Stored outbox source id is invalid."))?;
        let document = Document { id: source, tessellation: record.source_tessellation.clone(), data: infer_fields_from_json(&record.snapshot), ttl: None };
        let mut intents = Vec::new();
        for captured in &record.rules {
            // A rule deleted since the write delivers nothing.
            let Some(rule) = rules.get(&captured.rule_id) else { continue };
            let refused = if readable {
                match self.authorize_rule(rule, &record.event_id, &document, &record.fields).await? {
                    Decision::NoMatch => continue,
                    Decision::Send(_) | Decision::Wait => None,
                    Decision::Refused(code) => Some(code),
                }
            } else {
                Some("snapshot_unreadable")
            };
            let connection_revision = self.stored_connection(&rule.connection_id).await?.map_or(0, |s| s.connection.revision);
            intents.push(DeliveryIntent {
                id: intent_id(&record.event_id, &rule.id, &rule.destination).to_string(),
                event_id: record.event_id.clone(),
                partition: record.partition,
                source_tessellation: record.source_tessellation.clone(),
                source_id: record.source_id.clone(),
                operation: record.operation.clone(),
                event_created: record.created,
                rule_id: rule.id.clone(),
                rule_revision: rule.revision,
                connection_id: rule.connection_id.clone(),
                connection_revision,
                destination: rule.destination.clone(),
                state: if refused.is_some() { DeliveryState::DeadLetter } else { DeliveryState::Pending },
                attempts: 0,
                attempts_at_replay: 0,
                send_token: None,
                next_attempt_ms: if refused.is_some() { i64::MAX } else { now },
                last_error_code: refused.map(str::to_string),
                last_attempt_ms: None,
                receipt: None,
                fields: record.fields.clone(),
                payload: readable.then(|| record.snapshot.clone()),
                created: now,
                updated: now,
            });
        }
        Ok(intents)
    }

    // -----------------------------------------------------------------------
    // Authorization
    // -----------------------------------------------------------------------

    /// Whether `rule` delivers this captured document now, under the current rule,
    /// connection and principal permissions, using only fields that were captured.
    async fn authorize_rule(&self, rule: &NotificationRule, event_id: &str, doc: &Document, captured: &CapturedFields) -> Result<Decision> {
        let Some(stored) = self.stored_connection(&rule.connection_id).await? else { return Ok(Decision::Refused("connection_missing")) };
        let connection = &stored.connection;
        if connection.provider != "slack" || !connection.allowed_destinations.contains(&rule.destination) {
            return Ok(Decision::Refused("destination_revoked"));
        }
        if self.is_system_tessellation(&doc.tessellation) || !rule.tessellations.contains(&doc.tessellation) {
            return Ok(Decision::Refused("tessellation_revoked"));
        }
        let Ok(principal) = users::principal_for(self, &connection.principal_user_id, "integration").await else {
            return Ok(Decision::Refused("principal_unavailable"));
        };
        if principal.is_admin() {
            return Ok(Decision::Refused("principal_is_admin"));
        }
        if principal.require(Permission::Read, &doc.tessellation).is_err() {
            return Ok(Decision::Refused("forbidden"));
        }
        let scope = principal.scope(&doc.tessellation, Action::Read);
        let Ok(needed) = needed_fields(rule, &scope) else { return Ok(Decision::Refused("rule_invalid")) };
        // Deciding with a field that wasn't captured would guess: refuse instead.
        if !captured.covers(&needed) {
            return Ok(Decision::Refused("fields_not_captured"));
        }
        let filter = Filter::parse(&rule.filter).map_err(|_| invalid("Stored rule filter is invalid."))?;
        let (paths, all_text) = filter.referenced_paths();
        if (all_text && scope.protects_fields()) || scope.check_fields(paths.iter().map(String::as_str)).is_err() {
            return Ok(Decision::Refused("filter_uses_protected_field"));
        }
        // A row the principal can't read isn't for its rules.
        if !scope.allows(doc) || !filter.matches(doc) {
            return Ok(Decision::NoMatch);
        }
        if !rule.enabled || !connection.enabled {
            return Ok(Decision::Wait);
        }
        // A field the connection user may only see masked, or not at all, is never sent.
        if scope.for_document(doc).check_fields(rule.fields.iter().map(String::as_str)).is_err() {
            return Ok(Decision::Refused("field_protected"));
        }
        let masked = scope.mask(doc.clone());
        let json = masked.data_json();
        let fields = project(&json, &rule.fields);
        crate::sealed::wipe(json);
        Ok(Decision::Send(Box::new(AdapterInput {
            event_id: event_id.to_string(),
            connection_id: connection.id.clone(),
            connection_revision: connection.revision,
            rule_id: rule.id.clone(),
            rule_revision: rule.revision,
            operation: rule.event.clone(),
            title: rule.name.clone(),
            link: rule.link.then(|| self.integration_document_link(&doc.tessellation, &doc.id)).flatten(),
            fields,
            destination_ref: rule.destination.clone(),
        })))
    }

    /// The admin UI's view of a document, at the lattice's public address.
    fn integration_document_link(&self, tessellation: &str, id: &Ulid) -> Option<String> {
        let query: String = reqwest::Url::parse_with_params("http://x/", [("tessellation", tessellation), ("id", &id.to_string())]).ok()?.query()?.to_string();
        Some(format!("{}?{}", crate::alerts::ui_link(self, "documents")?, query))
    }

    /// Evaluate a committed creation against a rule with current grants and return only
    /// the approved projection. `None` means the rule doesn't match (or the principal
    /// can't read the row); a pause or a revoked grant is an error.
    pub async fn prepare_integration_notification(&self, rule_id: &str, event_id: &str, kind: IntegrationEventKind, doc: &Document) -> Result<Option<AdapterInput>> {
        let rule = self.get_notification_rule(rule_id).await?.ok_or_else(|| EngineError::NotFound("Integration rule not found.".into()))?;
        if kind != IntegrationEventKind::Created {
            return Ok(None);
        }
        match self.authorize_rule(&rule, event_id, doc, &CapturedFields::All).await? {
            Decision::Send(input) => Ok(Some(*input)),
            Decision::NoMatch => Ok(None),
            Decision::Wait => bail!(EngineError::Forbidden("Integration rule or connection is paused.".into())),
            Decision::Refused(code) => bail!(EngineError::Forbidden(format!("Integration delivery is refused ({code})."))),
        }
    }

    // -----------------------------------------------------------------------
    // Control: restore hold and capture overflow
    // -----------------------------------------------------------------------

    pub async fn integration_delivery_control(&self) -> Result<DeliveryControl> {
        Ok(self.get_system_document(DELIVERY_CONTROL_TESSELLATION, control_id()).await?.map(|d| read_stored(&d)).transpose()?.unwrap_or_default())
    }

    async fn put_delivery_control(&self, control: &DeliveryControl) -> Result<()> {
        self.put_system_document(DELIVERY_CONTROL_TESSELLATION, control_id(), serde_json::to_value(control)?, None).await
    }

    /// On a restored or cloned copy's first start as a server, before it talks to any other
    /// hex: record the hold in its data, so its replicas and any later Overseer keep it, then
    /// clear the catalog's mark. (Until then the mark holds dispatch on this hex.) Offline
    /// opens, such as a backup check, leave the data as it is.
    pub async fn apply_restore_hold(&self) -> Result<()> {
        if !self.is_outbound_dispatch_held() {
            return Ok(());
        }
        let put = |doc: Document| BatchItem { key: DocKey::new(&doc.tessellation, doc.id), op: WalOp::Put(doc), expected_seq: None };
        // A copy taken during a hold brings the hold along; its MCP connections still go off.
        let mut items: Vec<BatchItem> = self.mcp_records_after_restore().await?.into_iter().map(put).collect();
        let mut control = self.integration_delivery_control().await?;
        if control.hold.is_none() {
            let now = now_ms();
            control.hold = Some(DeliveryHold {
                reason: "This data was restored or cloned. Reconcile delivery history before integrations send again.".into(),
                since: now,
            });
            control.updated = now;
            self.ensure_system_tessellation(DELIVERY_CONTROL_TESSELLATION)?;
            items.push(put(stored_document(DELIVERY_CONTROL_TESSELLATION, control_id(), &control)?));
            tracing::warn!("⏸️ This data was restored or cloned: integration deliveries wait until an administrator releases the hold.");
        }
        if !items.is_empty() {
            // Not a client write: this hex may not lead yet, and the hold must be in its
            // history before it does.
            self.commit_replicated(items).await?;
        }
        self.clear_outbound_dispatch_hold()
    }

    /// An administrator has reconciled a restored lattice's delivery history: send again.
    /// Deliveries restored from before the hold are sent, or marked outcome unknown.
    pub async fn release_integration_hold(&self, restored: RestoredWork, actor: &Principal) -> Result<DeliveryControl> {
        actor.require_admin()?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let mut control = self.integration_delivery_control().await?;
        let Some(hold) = control.hold.clone() else {
            bail!(EngineError::Conflict("Integration delivery is not held.".into()));
        };
        // Everything captured so far becomes an intent first, so the choice covers it.
        while self.capture_outbox_page().await? > 0 {}
        let now = now_ms();
        let mut marked = 0usize;
        if restored == RestoredWork::MarkUnknown && self.tessellation_exists(DELIVERY_INTENTS_TESSELLATION) {
            let mut after = None;
            loop {
                let page = self.list_documents(DELIVERY_INTENTS_TESSELLATION, after, PAGE).await?;
                let mut puts = Vec::new();
                for doc in &page.documents {
                    let mut intent: DeliveryIntent = read_stored(doc)?;
                    if intent.event_created < hold.since && matches!(intent.state, DeliveryState::Pending | DeliveryState::Retry | DeliveryState::Sending) {
                        intent.state = DeliveryState::OutcomeUnknown;
                        intent.last_error_code = Some("restored".into());
                        intent.send_token = None;
                        intent.next_attempt_ms = i64::MAX;
                        intent.updated = now;
                        puts.push(stored_document(DELIVERY_INTENTS_TESSELLATION, intent.doc_id()?, &intent)?);
                        marked += 1;
                    }
                }
                if !puts.is_empty() {
                    self.commit_system(puts, Vec::new()).await?;
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        control.hold = None;
        control.updated = now;
        self.put_delivery_control(&control).await?;
        self.audit(&actor.login, "integration.delivery.release_hold", &self.my_partition().unwrap_or(0).to_string(), json!({
            "restored": if restored == RestoredWork::Resume { "resume" } else { "mark_unknown" },
            "marked_unknown": marked, "held_since": hold.since,
        })).await;
        self.integration_schedule.lock().unwrap().clear();
        self.integration_rescan.store(true, Ordering::Release);
        self.integration_dispatch.notify_one();
        Ok(control)
    }

    /// Captured events plus unfinished deliveries.
    pub async fn integration_backlog(&self) -> Result<(usize, usize)> {
        Ok((self.count_documents(OUTBOX_TESSELLATION).await?, self.count_documents(DELIVERY_INTENTS_TESSELLATION).await?))
    }

    /// Stop capture at the backlog limit, saying so; count what's missed while stopped.
    async fn check_integration_backlog(&self) -> Result<()> {
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let (outbox, active) = self.integration_backlog().await?;
        let missed = self.integration_missed.swap(0, Ordering::Relaxed);
        let mut control = self.integration_delivery_control().await?;
        let now = now_ms();
        match control.overflow.as_mut() {
            Some(overflow) => {
                if missed > 0 {
                    overflow.missed = overflow.missed.saturating_add(missed);
                    control.updated = now;
                    self.put_delivery_control(&control).await?;
                }
            }
            None if outbox + active >= self.max_integration_backlog() => {
                control.overflow = Some(CaptureOverflow { since: now, backlog: outbox + active, missed });
                control.updated = now;
                self.put_delivery_control(&control).await?;
                tracing::error!("❌ Integration backlog reached {} (integrations.max_backlog): capture stopped. New events are missed until an administrator resumes capture.", outbox + active);
                self.audit(WORKER_ACTOR, "integration.capture.overflow", &self.my_partition().unwrap_or(0).to_string(), json!({ "backlog": outbox + active })).await;
            }
            None => {}
        }
        Ok(())
    }

    /// An administrator accepts the events missed while capture was stopped and starts it again.
    pub async fn resume_integration_capture(&self, actor: &Principal) -> Result<DeliveryControl> {
        actor.require_admin()?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let mut control = self.integration_delivery_control().await?;
        let Some(overflow) = control.overflow.clone() else {
            bail!(EngineError::Conflict("Integration capture is not stopped.".into()));
        };
        let (outbox, active) = self.integration_backlog().await?;
        if outbox + active >= self.max_integration_backlog() {
            bail!(EngineError::Conflict("The integration backlog is still at its limit. Let it drain, discard deliveries, or raise integrations.max_backlog first.".into()));
        }
        let missed = overflow.missed.saturating_add(self.integration_missed.swap(0, Ordering::Relaxed));
        control.overflow = None;
        control.updated = now_ms();
        self.put_delivery_control(&control).await?;
        self.audit(&actor.login, "integration.capture.resume", &self.my_partition().unwrap_or(0).to_string(), json!({
            "stopped_since": overflow.since, "missed": missed,
        })).await;
        Ok(control)
    }

    // -----------------------------------------------------------------------
    // Dispatch
    // -----------------------------------------------------------------------

    /// Rebuild the worker's schedule of sendable intents from storage.
    async fn rescan_integration_schedule(&self) -> Result<()> {
        let (mut schedule, mut states, mut paced) = (HashMap::new(), HashMap::new(), HashMap::<String, i64>::new());
        let now = now_ms();
        if self.tessellation_exists(DELIVERY_INTENTS_TESSELLATION) {
            let mut after = None;
            loop {
                let page = self.list_documents(DELIVERY_INTENTS_TESSELLATION, after, PAGE).await?;
                for doc in &page.documents {
                    let intent: DeliveryIntent = read_stored(doc)?;
                    if matches!(intent.state, DeliveryState::Pending | DeliveryState::Retry | DeliveryState::Sending) {
                        schedule.insert(doc.id, intent.next_attempt_ms);
                    }
                    // A delivery waiting to retry keeps its whole connection waiting, also
                    // on a new Overseer: the provider limits the connection, not one message.
                    if intent.state == DeliveryState::Retry && intent.next_attempt_ms > now && intent.next_attempt_ms != i64::MAX {
                        let at = paced.entry(intent.connection_id.clone()).or_insert(intent.next_attempt_ms);
                        *at = (*at).min(intent.next_attempt_ms);
                    }
                    states.insert(doc.id, intent.state);
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        *self.integration_schedule.lock().unwrap() = schedule;
        *self.integration_states.lock().unwrap() = states;
        *self.integration_paced.lock().unwrap() = paced;
        Ok(())
    }

    /// Claim the intents due by `now`, oldest first, each with its connection; claimed ones
    /// aren't handed out again until rescheduled.
    async fn take_due_integration_intents(&self, now: i64) -> Vec<(String, Ulid)> {
        let due: Vec<(i64, Ulid)> = {
            let mut schedule = self.integration_schedule.lock().unwrap();
            let mut due: Vec<(i64, Ulid)> = schedule.iter().filter(|(_, at)| **at <= now).map(|(id, at)| (*at, *id)).collect();
            due.sort();
            due.truncate(10 * PAGE);
            for (_, id) in &due {
                schedule.insert(*id, i64::MAX);
            }
            due
        };
        let mut claimed = Vec::with_capacity(due.len());
        for (_, id) in due {
            match self.get_system_document(DELIVERY_INTENTS_TESSELLATION, id).await {
                Ok(Some(doc)) => match read_stored::<DeliveryIntent>(&doc) {
                    Ok(intent) => claimed.push((intent.connection_id.clone(), id)),
                    Err(_) => self.unschedule(id),
                },
                Ok(None) => self.unschedule(id),
                Err(_) => self.reschedule(id, now + 5_000),
            }
        }
        claimed
    }

    fn reschedule(&self, id: Ulid, at: i64) {
        self.integration_schedule.lock().unwrap().insert(id, at);
    }

    fn unschedule(&self, id: Ulid) {
        self.integration_schedule.lock().unwrap().remove(&id);
    }

    fn next_integration_due(&self) -> Option<i64> {
        self.integration_schedule.lock().unwrap().values().copied().filter(|at| *at != i64::MAX).min()
    }

    /// Outside partition 0, confirm this hex has partition 0's current rules, connections,
    /// users and roles before acting on them (trusted for `FRESHNESS`).
    async fn ensure_integration_config_current(&self) -> Result<()> {
        if self.partition_map().is_single() || self.my_partition().is_none_or(|p| p == 0) {
            return Ok(());
        }
        if self.integration_fresh.lock().unwrap().is_some_and(|at| at.elapsed() < FRESHNESS) {
            return Ok(());
        }
        let started = std::time::Instant::now();
        crate::system_follower::verify_system_current(self).await?;
        *self.integration_fresh.lock().unwrap() = Some(started);
        Ok(())
    }

    /// Look at one due intent: call an expired send interrupted, or record a send as in
    /// flight and return what to send. Held, paused and adapter-less deliveries wait.
    async fn begin_delivery_send(&self, id: Ulid, timeout: Duration) -> Result<Begin> {
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let Some(doc) = self.get_system_document(DELIVERY_INTENTS_TESSELLATION, id).await? else { return Ok(Begin::Done) };
        let mut intent: DeliveryIntent = read_stored(&doc)?;
        let now = now_ms();
        if intent.state == DeliveryState::Sending {
            if intent.next_attempt_ms > now {
                return Ok(Begin::Later(intent.next_attempt_ms));
            }
            self.finish_delivery_attempt(&mut intent, AdapterOutcome::OutcomeUnknown { error_code: "interrupted".into() }, WORKER_ACTOR).await?;
            return Ok(Begin::Done);
        }
        if !matches!(intent.state, DeliveryState::Pending | DeliveryState::Retry) {
            return Ok(Begin::Done);
        }
        if intent.next_attempt_ms > now {
            return Ok(Begin::Later(intent.next_attempt_ms));
        }
        if self.is_outbound_dispatch_held() || self.integration_delivery_control().await?.hold.is_some() {
            return Ok(Begin::Later(now + 30_000));
        }
        let Some(rule) = self.get_notification_rule(&intent.rule_id).await? else {
            self.settle_intent(&mut intent, DeliveryState::Skipped, "rule_deleted", WORKER_ACTOR).await?;
            return Ok(Begin::Done);
        };
        let Some(document) = intent.document() else {
            self.settle_intent(&mut intent, DeliveryState::DeadLetter, "payload_unreadable", WORKER_ACTOR).await?;
            return Ok(Begin::Done);
        };
        let input = match self.authorize_rule(&rule, &intent.event_id, &document, &intent.fields).await? {
            Decision::Send(input) => input,
            Decision::Wait => return Ok(Begin::Later(now + 30_000)),
            Decision::NoMatch => {
                self.settle_intent(&mut intent, DeliveryState::Skipped, "no_longer_matches", WORKER_ACTOR).await?;
                return Ok(Begin::Done);
            }
            Decision::Refused(code) => {
                self.settle_intent(&mut intent, DeliveryState::DeadLetter, code, WORKER_ACTOR).await?;
                return Ok(Begin::Done);
            }
        };
        if input.connection_id != intent.connection_id || input.destination_ref != intent.destination {
            self.settle_intent(&mut intent, DeliveryState::DeadLetter, "destination_changed", WORKER_ACTOR).await?;
            return Ok(Begin::Done);
        }
        let provider = self.stored_connection(&intent.connection_id).await?.map(|s| s.connection.provider).unwrap_or_default();
        let Some(adapter) = self.integration_adapter(&provider) else { return Ok(Begin::Later(now + 60_000)) };
        let credential = self.integration_credential(&input.connection_id).await?;
        let token = Ulid::generate().to_string();
        intent.state = DeliveryState::Sending;
        intent.send_token = Some(token.clone());
        intent.rule_revision = input.rule_revision;
        intent.connection_revision = input.connection_revision;
        intent.next_attempt_ms = now.saturating_add(i64::try_from(timeout.as_millis()).unwrap_or(i64::MAX)).saturating_add(LEASE_GRACE_MS);
        intent.updated = now;
        self.save_intent(&mut intent, Vec::new()).await?;
        self.audit(WORKER_ACTOR, "integration.delivery.send", &intent.id, json!({
            "event": intent.event_id, "rule": intent.rule_id, "rule_revision": intent.rule_revision,
            "connection": intent.connection_id, "destination": intent.destination, "attempt": intent.attempts + 1,
        })).await;
        Ok(Begin::Send { token, input, credential, adapter })
    }

    async fn complete_delivery_send(&self, id: Ulid, token: &str, outcome: AdapterOutcome) -> Result<DeliveryIntent> {
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let doc = self.get_system_document(DELIVERY_INTENTS_TESSELLATION, id).await?
            .ok_or_else(|| EngineError::Conflict("The integration delivery send is no longer current.".into()))?;
        let mut intent: DeliveryIntent = read_stored(&doc)?;
        if intent.state != DeliveryState::Sending || intent.send_token.as_deref() != Some(token) {
            bail!(EngineError::Conflict("The integration delivery send is no longer current.".into()));
        }
        self.finish_delivery_attempt(&mut intent, outcome, WORKER_ACTOR).await?;
        Ok(intent)
    }

    /// Send one intent if it's due and may go. Returns when to look at it again (None: not
    /// scheduled any more).
    async fn dispatch_integration_intent(&self, id: Ulid, timeout: Duration) -> Result<Option<i64>> {
        let _permit = self.integration_sends.acquire().await.map_err(|_| EngineError::Unavailable("Integration dispatch is shutting down.".into()))?;
        let (token, input, credential, adapter) = match self.begin_delivery_send(id, timeout).await? {
            Begin::Done => return Ok(None),
            Begin::Later(at) => return Ok(Some(at)),
            Begin::Send { token, input, credential, adapter } => (token, input, credential, adapter),
        };
        let outcome = match tokio::time::timeout(timeout, adapter.deliver(&input, &credential)).await {
            Ok(outcome) if valid_adapter_outcome(&outcome) => outcome,
            Ok(_) => {
                tracing::warn!("⚠️ An integration adapter returned an invalid outcome; the delivery needs reconciling.");
                AdapterOutcome::OutcomeUnknown { error_code: "invalid_response".into() }
            }
            Err(_) => AdapterOutcome::OutcomeUnknown { error_code: "timeout".into() },
        };
        drop((input, credential));
        // The provider has answered: record it, trying a little while if this hex can't
        // commit just now (otherwise the send would wrongly become outcome unknown).
        let mut tries = 0;
        let intent = loop {
            match self.complete_delivery_send(id, &token, outcome.clone()).await {
                Ok(intent) => break intent,
                Err(e) if tries < 3 && e.downcast_ref::<EngineError>().is_none_or(|e| !matches!(e, EngineError::Conflict(_))) => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e),
            }
        };
        if intent.state != DeliveryState::Retry {
            return Ok(None);
        }
        // The provider answered "later": the whole connection waits that long (a paused
        // rule or a hold, above, delays only its own deliveries).
        if intent.next_attempt_ms > now_ms() {
            self.integration_paced.lock().unwrap().insert(intent.connection_id.clone(), intent.next_attempt_ms);
        }
        Ok(Some(intent.next_attempt_ms))
    }

    /// Record an attempt's outcome and the intent's new state in one commit.
    async fn finish_delivery_attempt(&self, intent: &mut DeliveryIntent, outcome: AdapterOutcome, actor: &str) -> Result<()> {
        let id = intent.doc_id()?;
        let now = now_ms();
        if intent.attempts >= (1 << ATTEMPT_BITS) - 1 {
            bail!(invalid("Delivery attempt count exhausted."));
        }
        intent.attempts += 1;
        intent.last_attempt_ms = Some(now);
        let round = intent.attempts.checked_sub(intent.attempts_at_replay).ok_or_else(|| invalid("Stored delivery attempt count is invalid."))?;
        let outcome = match outcome {
            AdapterOutcome::Retry { error_code, .. } if round >= MAX_INTEGRATION_ATTEMPTS => AdapterOutcome::DeadLetter { error_code },
            other => other,
        };
        let (state, next, error) = match &outcome {
            AdapterOutcome::Delivered { receipt } => {
                intent.receipt.clone_from(receipt);
                (DeliveryState::Delivered, i64::MAX, None)
            }
            AdapterOutcome::Retry { error_code, retry_after_ms } => {
                let backoff = 1000u64 << round.saturating_sub(1).min(10);
                let delay = (*retry_after_ms).min(MAX_RETRY_AFTER_MS).max(backoff);
                (DeliveryState::Retry, now.saturating_add(i64::try_from(delay).unwrap_or(i64::MAX)), Some(error_code.clone()))
            }
            AdapterOutcome::OutcomeUnknown { error_code } => (DeliveryState::OutcomeUnknown, i64::MAX, Some(error_code.clone())),
            AdapterOutcome::DeadLetter { error_code } => (DeliveryState::DeadLetter, i64::MAX, Some(error_code.clone())),
        };
        intent.state = state;
        intent.next_attempt_ms = next;
        intent.last_error_code = error;
        intent.send_token = None;
        intent.updated = now;
        let attempt = DeliveryAttempt {
            id: attempt_id(id, intent.attempts).to_string(),
            intent_id: intent.id.clone(),
            event_id: intent.event_id.clone(),
            attempt: intent.attempts,
            outcome,
            rule_revision: intent.rule_revision,
            at: now,
            actor: actor.to_string(),
        };
        let attempt_doc = stored_document(DELIVERY_ATTEMPTS_TESSELLATION, attempt_id(id, intent.attempts), &attempt)?;
        self.save_intent(intent, vec![attempt_doc]).await?;
        self.audit(actor, "integration.delivery.attempt", &intent.id, json!({
            "event": intent.event_id, "rule": intent.rule_id, "rule_revision": intent.rule_revision,
            "destination": intent.destination, "state": intent.state, "attempt": intent.attempts,
            "error": intent.last_error_code,
        })).await;
        Ok(())
    }

    /// Change an intent's state without an attempt (a refusal found before sending, or an
    /// operator's action), with the reason.
    async fn settle_intent(&self, intent: &mut DeliveryIntent, state: DeliveryState, code: &str, actor: &str) -> Result<()> {
        let previous = intent.state;
        let now = now_ms();
        intent.state = state;
        intent.send_token = None;
        intent.last_error_code = Some(code.to_string());
        intent.next_attempt_ms = i64::MAX;
        intent.updated = now;
        self.save_intent(intent, Vec::new()).await?;
        self.audit(actor, "integration.delivery.state", &intent.id, json!({
            "event": intent.event_id, "rule": intent.rule_id, "destination": intent.destination,
            "from": previous, "to": state, "reason": code,
        })).await;
        Ok(())
    }

    /// Store an intent (with `extra` documents, in one commit): a finished one moves to the
    /// history without its captured fields.
    async fn save_intent(&self, intent: &mut DeliveryIntent, mut puts: Vec<Document>) -> Result<()> {
        let id = intent.doc_id()?;
        let mut deletes = Vec::new();
        if intent.state.finished() {
            if let Some(payload) = intent.payload.take() {
                crate::sealed::wipe(payload);
            }
            intent.send_token = None;
            puts.push(stored_document(DELIVERY_HISTORY_TESSELLATION, id, intent)?);
            deletes.push((DELIVERY_INTENTS_TESSELLATION.to_string(), id));
        } else {
            puts.push(stored_document(DELIVERY_INTENTS_TESSELLATION, id, intent)?);
        }
        self.commit_system(puts, deletes).await?;
        if intent.state.finished() {
            self.integration_states.lock().unwrap().remove(&id);
        } else {
            self.integration_states.lock().unwrap().insert(id, intent.state);
        }
        if matches!(intent.state, DeliveryState::Pending | DeliveryState::Retry | DeliveryState::Sending) {
            self.reschedule(id, intent.next_attempt_ms);
        } else {
            self.unschedule(id);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Operator actions
    // -----------------------------------------------------------------------

    async fn active_intent(&self, id: &str) -> Result<DeliveryIntent> {
        let doc_id = Ulid::from_string(id).map_err(|_| invalid("Delivery intent id is invalid."))?;
        if self.get_system_document(DELIVERY_HISTORY_TESSELLATION, doc_id).await?.is_some() {
            bail!(EngineError::Conflict("This delivery is finished.".into()));
        }
        let doc = self.get_system_document(DELIVERY_INTENTS_TESSELLATION, doc_id).await?
            .ok_or_else(|| EngineError::NotFound("Integration delivery not found.".into()))?;
        read_stored(&doc)
    }

    /// Hold a waiting delivery until it's replayed.
    pub async fn pause_integration_delivery(&self, id: &str, actor: &Principal) -> Result<DeliveryIntent> {
        actor.require_action(Action::Integrations)?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let mut intent = self.active_intent(id).await?;
        if !matches!(intent.state, DeliveryState::Pending | DeliveryState::Retry) {
            bail!(EngineError::Conflict("Only a waiting delivery can be paused.".into()));
        }
        self.settle_intent(&mut intent, DeliveryState::Paused, "paused", &actor.login).await?;
        Ok(intent)
    }

    /// Send a paused, dead-lettered or outcome-unknown delivery again, with a new round of
    /// retries. Replaying an outcome-unknown delivery can duplicate a message the provider
    /// accepted.
    pub async fn replay_integration_delivery(&self, id: &str, actor: &Principal) -> Result<DeliveryIntent> {
        actor.require_action(Action::Integrations)?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let mut intent = self.active_intent(id).await?;
        if !matches!(intent.state, DeliveryState::Paused | DeliveryState::DeadLetter | DeliveryState::OutcomeUnknown) {
            bail!(EngineError::Conflict("Only a paused, dead-lettered or outcome-unknown delivery can be replayed.".into()));
        }
        if intent.document().is_none() {
            bail!(EngineError::Conflict("This delivery's captured fields can't be read; it can only be discarded.".into()));
        }
        let previous = intent.state;
        let now = now_ms();
        intent.state = DeliveryState::Pending;
        intent.attempts_at_replay = intent.attempts;
        intent.next_attempt_ms = now;
        intent.updated = now;
        self.save_intent(&mut intent, Vec::new()).await?;
        // An operator's replay means now: it ends the connection's wait for the provider.
        self.integration_paced.lock().unwrap().remove(&intent.connection_id);
        self.audit(&actor.login, "integration.delivery.replay", &intent.id, json!({
            "event": intent.event_id, "rule": intent.rule_id, "destination": intent.destination,
            "from": previous, "may_duplicate": previous == DeliveryState::OutcomeUnknown,
        })).await;
        self.integration_dispatch.notify_one();
        Ok(intent)
    }

    /// Give up a delivery that isn't being sent: it's finished, without being sent.
    pub async fn discard_integration_delivery(&self, id: &str, actor: &Principal) -> Result<DeliveryIntent> {
        actor.require_action(Action::Integrations)?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let mut intent = self.active_intent(id).await?;
        if intent.state == DeliveryState::Sending {
            bail!(EngineError::Conflict("This delivery is being sent; wait for its outcome.".into()));
        }
        self.settle_intent(&mut intent, DeliveryState::Discarded, "discarded", &actor.login).await?;
        Ok(intent)
    }

    // -----------------------------------------------------------------------
    // Listings and retention
    // -----------------------------------------------------------------------

    /// A partition's delivery state.
    pub async fn integration_delivery_status(&self) -> Result<DeliveryStatus> {
        let (capturing, activated_seq) = {
            let index = self.integration_capture.read().unwrap().clone();
            let mut capturing: Vec<CaptureSummary> = index.tessellations.iter()
                .map(|(t, e)| CaptureSummary { tessellation: t.clone(), rules: e.rules.iter().map(|(rule, _)| rule.clone()).collect() }).collect();
            capturing.sort_by(|a, b| a.tessellation.cmp(&b.tessellation));
            (capturing, index.activated_seq)
        };
        let (outbox, active) = self.integration_backlog().await?;
        let mut adapters: Vec<String> = self.integration_adapters.read().unwrap().keys().cloned().collect();
        adapters.sort();
        Ok(DeliveryStatus {
            partition: self.my_partition().unwrap_or(0),
            control: self.integration_delivery_control().await?,
            outbox,
            active,
            finished: self.count_documents(DELIVERY_HISTORY_TESSELLATION).await?,
            max_backlog: self.max_integration_backlog(),
            capturing,
            activated_seq,
            adapters,
            by_state: {
                let mut counts = BTreeMap::new();
                for state in self.integration_states.lock().unwrap().values() {
                    let name = serde_json::to_value(state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                    *counts.entry(name).or_insert(0) += 1;
                }
                counts
            },
        })
    }

    /// A page of unfinished (or, with `finished`, finished) deliveries, in ID order.
    pub async fn integration_delivery_page(&self, finished: bool, after: Option<Ulid>) -> Result<(Vec<DeliveryIntent>, Option<Ulid>)> {
        let tess = if finished { DELIVERY_HISTORY_TESSELLATION } else { DELIVERY_INTENTS_TESSELLATION };
        if !self.tessellation_exists(tess) {
            return Ok((Vec::new(), None));
        }
        let page = self.list_documents(tess, after, PAGE).await?;
        Ok((page.documents.iter().map(read_stored).collect::<Result<_>>()?, page.next))
    }

    /// One delivery, finished or not.
    pub async fn get_integration_delivery_intent(&self, id: &str) -> Result<Option<DeliveryIntent>> {
        let doc_id = Ulid::from_string(id).map_err(|_| invalid("Delivery intent id is invalid."))?;
        for tess in [DELIVERY_INTENTS_TESSELLATION, DELIVERY_HISTORY_TESSELLATION] {
            if let Some(doc) = self.get_system_document(tess, doc_id).await? {
                return Ok(Some(read_stored(&doc)?));
            }
        }
        Ok(None)
    }

    /// A page of one delivery's attempts, oldest first.
    pub async fn integration_delivery_attempts_page(&self, intent_id: &str, after: Option<Ulid>) -> Result<(Vec<DeliveryAttempt>, Option<Ulid>)> {
        let intent = Ulid::from_string(intent_id).map_err(|_| invalid("Delivery intent id is invalid."))?;
        if !self.tessellation_exists(DELIVERY_ATTEMPTS_TESSELLATION) {
            return Ok((Vec::new(), None));
        }
        let (first, last) = (attempt_id(intent, 0), attempt_id(intent, (1 << ATTEMPT_BITS) - 1));
        let start = after.filter(|a| *a > first && *a < last).unwrap_or(first);
        let page = self.list_documents(DELIVERY_ATTEMPTS_TESSELLATION, Some(start), PAGE).await?;
        let mut attempts = Vec::new();
        let mut beyond = false;
        for doc in &page.documents {
            if doc.id > last {
                beyond = true;
                break;
            }
            attempts.push(read_stored(doc)?);
        }
        Ok((attempts, if beyond { None } else { page.next.filter(|n| *n < last) }))
    }

    /// Delete finished deliveries and attempts older than `integrations.retention_days`
    /// (an unfinished delivery's attempts are kept with it). Returns how many went.
    pub async fn purge_integration_history(&self) -> Result<usize> {
        self.ensure_writable()?;
        let days = i64::from(self.config.integrations.retention_days.max(1));
        let cutoff = now_ms().saturating_sub(days.saturating_mul(86_400_000));
        let mut purged = 0;
        for tess in [DELIVERY_HISTORY_TESSELLATION, DELIVERY_ATTEMPTS_TESSELLATION] {
            if !self.tessellation_exists(tess) {
                continue;
            }
            let mut after = None;
            loop {
                let page = self.list_documents(tess, after, PAGE).await?;
                let mut deletes = Vec::new();
                for doc in &page.documents {
                    let data = doc.data_json();
                    let at = if tess == DELIVERY_HISTORY_TESSELLATION { data["updated"].as_i64() } else { data["at"].as_i64() };
                    if at.is_none_or(|at| at >= cutoff) {
                        continue;
                    }
                    if tess == DELIVERY_ATTEMPTS_TESSELLATION {
                        let intent = data["intent_id"].as_str().and_then(|s| Ulid::from_string(s).ok());
                        if let Some(intent) = intent {
                            if self.get_system_document(DELIVERY_INTENTS_TESSELLATION, intent).await?.is_some() {
                                continue;
                            }
                        }
                    }
                    deletes.push((tess.to_string(), doc.id));
                }
                purged += deletes.len();
                if !deletes.is_empty() {
                    self.commit_system(Vec::new(), deletes).await?;
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        Ok(purged)
    }

    /// Whether this partition has delivery work left (captured events or unfinished
    /// deliveries), which must finish before the partition is removed.
    pub(crate) async fn integration_work_left(&self) -> Result<usize> {
        let (outbox, active) = self.integration_backlog().await?;
        Ok(outbox + active)
    }
}

/// Run integration capture and delivery on whichever hex leads this partition.
pub fn spawn_delivery_worker(engine: Arc<HexDBEngine>, shutdown: tokio::sync::watch::Receiver<()>) {
    let (capturing, capture_shutdown) = (engine.clone(), shutdown.clone());
    crate::tasks::supervise("integration capture", shutdown.clone(), move || {
        let (engine, mut shutdown) = (capturing.clone(), capture_shutdown.clone());
        async move {
            let mut refreshed = std::time::Instant::now();
            let mut purged: Option<std::time::Instant> = None;
            loop {
                if engine.is_writable() {
                    if refreshed.elapsed() >= Duration::from_secs(30) {
                        engine.refresh_integration_capture().await;
                        refreshed = std::time::Instant::now();
                    }
                    for _ in 0..10 {
                        match engine.capture_integration_outbox().await {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!("⚠️ Integration capture failed: {:#}", e);
                                break;
                            }
                        }
                    }
                    if engine.tessellation_exists(OUTBOX_TESSELLATION) || engine.tessellation_exists(DELIVERY_INTENTS_TESSELLATION) {
                        if let Err(e) = engine.check_integration_backlog().await {
                            tracing::debug!("Integration backlog check failed: {:#}", e);
                        }
                        if purged.is_none_or(|at| at.elapsed() >= Duration::from_secs(3600)) {
                            match engine.purge_integration_history().await {
                                Ok(_) => purged = Some(std::time::Instant::now()),
                                Err(e) => tracing::debug!("Integration history cleanup failed: {:#}", e),
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = engine.integration_captured.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    });
    crate::tasks::supervise("integration delivery", shutdown.clone(), move || {
        let (engine, mut shutdown) = (engine.clone(), shutdown.clone());
        async move {
            let mut scanned: Option<std::time::Instant> = None;
            let mut connections = tokio::task::JoinSet::new();
            loop {
                while connections.try_join_next().is_some() {}
                if !engine.is_writable() {
                    scanned = None;
                } else {
                    let rescan = engine.integration_rescan.swap(false, Ordering::AcqRel);
                    if rescan || scanned.is_none_or(|at| at.elapsed() >= Duration::from_secs(300)) {
                        match engine.rescan_integration_schedule().await {
                            Ok(()) => scanned = Some(std::time::Instant::now()),
                            Err(e) => tracing::warn!("⚠️ Couldn't read the integration deliveries: {:#}", e),
                        }
                    }
                    if scanned.is_some() {
                        dispatch_due(&engine, &mut connections).await;
                    }
                }
                let wait = engine.next_integration_due()
                    .map(|at| Duration::from_millis(u64::try_from(at.saturating_sub(now_ms())).unwrap_or(0)))
                    .unwrap_or(Duration::from_secs(5))
                    .clamp(Duration::from_millis(50), Duration::from_secs(5));
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = engine.integration_dispatch.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            connections.shutdown().await;
        }
    });
}

/// Start sending what's due: each connection's deliveries one at a time, a task per
/// connection not already sending or told by its provider to wait.
async fn dispatch_due(engine: &Arc<HexDBEngine>, connections: &mut tokio::task::JoinSet<()>) {
    let now = now_ms();
    let due = engine.take_due_integration_intents(now).await;
    if due.is_empty() {
        return;
    }
    let mut groups: BTreeMap<String, Vec<Ulid>> = BTreeMap::new();
    for (connection, id) in due {
        groups.entry(connection).or_default().push(id);
    }
    for (connection, ids) in groups {
        // The provider asked this connection to wait: everything it has waits as long,
        // including deliveries captured since.
        let paced = engine.integration_paced.lock().unwrap().get(&connection).copied().filter(|at| *at > now);
        if let Some(at) = paced {
            for id in ids {
                engine.reschedule(id, at);
            }
            continue;
        }
        let busy = !engine.integration_sending.lock().unwrap().insert(connection.clone());
        if busy {
            for id in ids {
                engine.reschedule(id, now);
            }
            continue;
        }
        let engine = engine.clone();
        connections.spawn(async move {
            let mut ids = ids.into_iter();
            while let Some(id) = ids.next() {
                if let Err(e) = engine.ensure_integration_config_current().await {
                    tracing::debug!("Integration delivery waits for current configuration: {:#}", e);
                    let later = now_ms() + 5_000;
                    engine.reschedule(id, later);
                    ids.by_ref().for_each(|id| engine.reschedule(id, later));
                    break;
                }
                match engine.dispatch_integration_intent(id, DELIVERY_TIMEOUT).await {
                    Ok(None) => {}
                    Ok(Some(at)) => {
                        engine.reschedule(id, at);
                        // The provider asked to wait (or this delivery must): the rest of the
                        // connection's deliveries wait as long.
                        if at > now_ms() {
                            ids.by_ref().for_each(|id| engine.reschedule(id, at));
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("⚠️ Integration delivery {} failed: {:#}", id, e);
                        engine.reschedule(id, now_ms() + 5_000);
                    }
                }
            }
            engine.integration_sending.lock().unwrap().remove(&connection);
            engine.integration_dispatch.notify_one();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::{Credential, RoleDefinitions}, users::{RoleGrant, RoleInput}};

    fn admin() -> Principal {
        Principal::new(
            "admin".into(), "admin".into(), String::new(),
            vec![RoleGrant { name: "admin".into(), tessellations: vec![] }],
            Credential::ApiKey { key_id: String::new() }, &RoleDefinitions::builtin(),
        )
    }

    fn doc(tessellation: &str, data: Value) -> Document {
        Document { id: Ulid::generate(), tessellation: tessellation.into(), data: infer_fields_from_json(&data), ttl: None }
    }

    const SLACK_WEBHOOK: &str = "https://hooks.slack.com/services/T0/B0/webhook-secret";

    fn connection(id: &str, provider: &str, principal: &str, credential: &str) -> IntegrationConnection {
        IntegrationConnection {
            id: id.into(), provider: provider.into(), account_id: format!("account-{id}"), name: id.into(),
            owner: principal.into(), principal_user_id: principal.into(), credential: Some(credential.into()),
            credential_ref: None, destination_tessellations: vec!["crm".into()],
            allowed_destinations: vec![format!("channel-{id}")], enabled: true, revision: 0,
            checkpoint_namespace: String::new(), created: 0, updated: 0,
        }
    }

    async fn setup() -> (HexDBEngine, std::path::PathBuf, String) {
        setup_with(|_| {}).await
    }

    async fn setup_with(change: impl FnOnce(&mut crate::HexConfig)) -> (HexDBEngine, std::path::PathBuf, String) {
        let (engine, dir) = crate::engine::test_engine_with(change).await;
        // No real provider is called from a test: each registers the simulated one it needs.
        engine.integration_adapters.write().unwrap().clear();
        engine.create_tessellation(users::USERS_TESSELLATION, "system").unwrap();
        engine.create_tessellation(users::ROLES_TESSELLATION, "system").unwrap();
        users::create_role(&engine, RoleInput {
            name: Some("integration-test".into()), description: None,
            permissions: Some(vec!["read".into(), "write".into()]),
            restrictions: Some(serde_json::from_value(json!({
                "crm": { "filter": {"region":"east"}, "mask": {"secret": {}} }
            })).unwrap()),
        }).await.unwrap();
        let (id, _) = users::ensure_service_user(&engine, "integration-test-user", vec![
            RoleGrant { name: "integration-test".into(), tessellations: vec!["crm".into()] }
        ]).await.unwrap();
        (engine, dir, id)
    }

    #[tokio::test]
    async fn connections_are_isolated_and_credentials_are_sealed() {
        let (engine, dir, _principal) = setup().await;
        let admin = admin();
        let secrets = [
            "https://hooks.slack.com/services/T0/B1/first",
            "https://hooks.slack.com/services/T0/B2/second",
            "hubspot-secret-first", "hubspot-secret-second",
        ];
        let mut saved = Vec::new();
        for (i, secret) in secrets.iter().enumerate() {
            let provider = if i < 2 { "slack" } else { "hubspot" };
            let tessellation = format!("crm{i}");
            let (account_principal, _) = users::ensure_service_user(&engine, &format!("account-user-{i}"), vec![
                RoleGrant { name: "integration-test".into(), tessellations: vec![tessellation.clone()] }
            ]).await.unwrap();
            let mut config = connection(&format!("c{i}"), provider, &account_principal, secret);
            config.destination_tessellations = vec![tessellation];
            saved.push(engine.save_integration_connection(config, &admin, true).await.unwrap());
        }
        // A Slack credential must be a Slack webhook; the refusal doesn't repeat it.
        let mut not_a_webhook = connection("c9", "slack", &saved[0].principal_user_id, "https://evil.example/services/T/B/leak");
        not_a_webhook.destination_tessellations = vec!["crm0".into()];
        let error = engine.save_integration_connection(not_a_webhook, &admin, true).await.err().unwrap().to_string();
        assert!(error.contains("allowed host") && !error.contains("leak") && !error.contains("evil"), "{error}");
        // Nor can a connection keep its credential while changing provider.
        let mut switched = saved[2].clone();
        switched.provider = "slack".into();
        assert!(engine.save_integration_connection(switched, &admin, false).await.is_err());
        let namespaces: BTreeSet<_> = saved.iter().map(|c| &c.checkpoint_namespace).collect();
        assert_eq!(namespaces.len(), 4);
        assert_eq!(saved.iter().map(|c| &c.principal_user_id).collect::<BTreeSet<_>>().len(), 4);
        assert_eq!(saved.iter().map(|c| &c.destination_tessellations).collect::<BTreeSet<_>>().len(), 4);
        for (i, c) in saved.iter().enumerate() {
            assert_eq!(c.revision, 1);
            assert!(!serde_json::to_string(c).unwrap().contains(secrets[i]));
            let stored = engine.get_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", &c.id)).await.unwrap().unwrap();
            assert!(!stored.data_json().to_string().contains(secrets[i]));
            assert_eq!(engine.integration_credential(&c.id).await.unwrap().expose(), secrets[i]);
        }
        let (snapshot, _) = engine.snapshot_page(CONNECTIONS_TESSELLATION, None, 100, crate::slicing::ALL_SLICES).await.unwrap();
        let exported = serde_json::to_string(&snapshot).unwrap();
        for secret in secrets {
            assert!(!exported.contains(secret));
        }
        let before = saved[1].credential_ref.clone();
        let mut changed = saved[0].clone();
        changed.credential = Some("https://hooks.slack.com/services/T0/B1/rotated".into());
        changed.enabled = false;
        let changed = engine.save_integration_connection(changed, &admin, false).await.unwrap();
        assert_eq!(changed.revision, 2);
        assert!(engine.integration_credential("c0").await.is_err());
        let untouched = engine.get_integration_connection("c1").await.unwrap().unwrap();
        assert_eq!(untouched.revision, 1);
        assert_eq!(untouched.credential_ref, before);
        assert_eq!(engine.integration_credential("c1").await.unwrap().expose(), secrets[1]);
        assert!(!serde_json::to_string(&engine.list_integration_connections().await.unwrap()).unwrap().contains("hooks.slack"));
        engine.shutdown().await.unwrap();
        drop(engine);
        let mut config = crate::HexConfig::default();
        config.storage.path = dir.join("data").to_string_lossy().into_owned();
        config.storage.encryption_key = "base64:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into();
        let keys = std::sync::Arc::new(crate::crypt::KeyRing::new(&[7u8; 32], &[]));
        let identity = crate::engine::HexIdentity { id: Ulid::generate(), name: "Test".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
        let engine = HexDBEngine::open(config, identity, keys).await.unwrap();
        assert_eq!(engine.integration_credential("c1").await.unwrap().expose(), secrets[1]);
        assert_eq!(engine.get_integration_connection("c0").await.unwrap().unwrap().revision, 2);
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn adapter_enforces_current_row_field_destination_and_write_grants() {
        let (engine, dir, principal) = setup().await;
        let admin = admin();
        engine.save_integration_connection(connection("slack", "slack", &principal, SLACK_WEBHOOK), &admin, true).await.unwrap();
        engine.save_integration_connection(connection("hubspot", "hubspot", &principal, "access-secret"), &admin, true).await.unwrap();
        let rule = NotificationRule {
            id: "rule".into(), name: "rule".into(), connection_id: "slack".into(), event: "document.created".into(),
            tessellations: vec!["crm".into()], filter: json!({"status":"lead"}), fields: vec!["company".into(), "secret".into()],
            destination: "channel-slack".into(), link: false, enabled: true, revision: 0, created: 0, updated: 0,
        };
        let mut denied = rule.clone();
        denied.destination = "other-channel".into();
        assert!(engine.save_notification_rule(denied, &admin, true).await.is_err());
        engine.save_notification_rule(rule.clone(), &admin, true).await.unwrap();
        let matching = doc("crm", json!({"region":"east","status":"lead","company":"A","secret":"private","extra":"do-not-send"}));
        // A field the principal sees only masked is never sent, not even masked: the rule is refused.
        let refused = engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Created, &matching).await.err().unwrap().to_string();
        assert!(refused.contains("field_protected") && !refused.contains("private"), "{refused}");
        let mut rule = rule;
        rule.fields = vec!["company".into()];
        rule.link = true;
        engine.save_notification_rule(rule, &admin, false).await.unwrap();
        let input = engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Created, &matching).await.unwrap().unwrap();
        assert_eq!(input.fields, json!({"company": "A"}));
        // No public address is configured, so there's no link to give.
        assert_eq!((input.title.as_str(), input.link.as_deref()), ("rule", None));
        assert!(engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Updated, &matching).await.unwrap().is_none());
        assert!(engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Created, &doc("crm", json!({"region":"east","status":"other"}))).await.unwrap().is_none());
        // A row the principal can't read isn't for its rules.
        let wrong_row = doc("crm", json!({"region":"west","status":"lead"}));
        assert!(engine.prepare_integration_notification("rule", "event-2", IntegrationEventKind::Created, &wrong_row).await.unwrap().is_none());
        assert!(engine.prepare_integration_notification("rule", "event-3", IntegrationEventKind::Created, &doc("other", json!({}))).await.is_err());
        let job = ImportJob {
            id: "job".into(), name: "job".into(), source_connection_id: "hubspot".into(),
            fields: vec!["region".into(), "company".into(), "secret".into()], rename: Default::default(), reconcile_hours: 24,
            destination_tessellation: "crm".into(), schedule: "@daily".into(), enabled: true,
            revision: 0, created: 0, updated: 0,
        };
        engine.save_import_job(job, &admin, true).await.unwrap();
        assert!(engine.authorize_integration_import("job", &doc("crm", json!({"region":"east","company":"A"})), None).await.is_ok());
        assert!(engine.authorize_integration_import("job", &doc("crm", json!({"region":"east","secret":"private"})), None).await.is_err());
        assert!(engine.authorize_integration_import("job", &doc("crm", json!({"region":"east","extra":"private"})), None).await.is_err());
        assert!(engine.authorize_integration_import("job", &doc("crm", json!({"region":"west","company":"A"})), None).await.is_err());
        let mut revoked_destination = engine.get_integration_connection("slack").await.unwrap().unwrap();
        revoked_destination.allowed_destinations.clear();
        engine.save_integration_connection(revoked_destination, &admin, false).await.unwrap();
        assert!(engine.prepare_integration_notification("rule", "event-4", IntegrationEventKind::Created, &matching).await.is_err());
        users::ensure_service_user(&engine, "integration-test-user", vec![]).await.unwrap();
        assert!(engine.prepare_integration_notification("rule", "event-4", IntegrationEventKind::Created, &matching).await.is_err());
        assert!(engine.authorize_integration_import("job", &doc("crm", json!({"region":"east","company":"A"})), None).await.is_err());
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A provider that records what it was sent and answers from a script (then "delivered").
    #[derive(Default)]
    struct FakeAdapter {
        outcomes: std::sync::Mutex<std::collections::VecDeque<AdapterOutcome>>,
        sent: std::sync::Mutex<Vec<Value>>,
        hang: bool,
    }

    impl DeliveryAdapter for FakeAdapter {
        fn deliver<'a>(&'a self, input: &'a AdapterInput, credential: &'a Secret) -> Pin<Box<dyn Future<Output = AdapterOutcome> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(credential.expose(), SLACK_WEBHOOK);
                self.sent.lock().unwrap().push(input.fields.clone());
                if self.hang {
                    std::future::pending::<()>().await;
                }
                self.outcomes.lock().unwrap().pop_front().unwrap_or(AdapterOutcome::Delivered { receipt: Some("ts-1".into()) })
            })
        }
    }

    fn adapter(outcomes: Vec<AdapterOutcome>) -> Arc<FakeAdapter> {
        Arc::new(FakeAdapter { outcomes: std::sync::Mutex::new(outcomes.into()), ..Default::default() })
    }

    fn rule(filter: Value, fields: &[&str]) -> NotificationRule {
        NotificationRule {
            id: "rule".into(), name: "rule".into(), connection_id: "slack".into(), event: "document.created".into(),
            tessellations: vec!["crm".into()], filter, fields: fields.iter().map(|f| f.to_string()).collect(),
            destination: "channel-slack".into(), link: false, enabled: true, revision: 0, created: 0, updated: 0,
        }
    }

    /// A Slack connection and a rule for new leads in `crm`, sending `company`.
    async fn watch_leads(engine: &HexDBEngine, principal: &str) {
        engine.create_tessellation("crm", "user").unwrap();
        let mut slack = connection("slack", "slack", principal, SLACK_WEBHOOK);
        slack.destination_tessellations.clear();
        engine.save_integration_connection(slack, &admin(), true).await.unwrap();
        engine.save_notification_rule(rule(json!({"status": "lead"}), &["company"]), &admin(), true).await.unwrap();
    }

    async fn outbox(engine: &HexDBEngine) -> Vec<OutboxRecord> {
        if !engine.tessellation_exists(OUTBOX_TESSELLATION) {
            return Vec::new();
        }
        engine.list_documents(OUTBOX_TESSELLATION, None, 1000).await.unwrap().documents.iter().map(|d| read_stored(d).unwrap()).collect()
    }

    async fn active(engine: &HexDBEngine) -> Vec<DeliveryIntent> {
        engine.integration_delivery_page(false, None).await.unwrap().0
    }

    async fn reopen(dir: &std::path::Path, edit: impl FnOnce(&mut crate::HexConfig)) -> HexDBEngine {
        let mut config = crate::HexConfig::default();
        config.storage.path = dir.join("data").to_string_lossy().into_owned();
        config.storage.encryption_key = "base64:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into();
        edit(&mut config);
        let keys = std::sync::Arc::new(crate::crypt::KeyRing::new(&[7u8; 32], &[]));
        let identity = crate::engine::HexIdentity { id: Ulid::generate(), name: "Test".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
        HexDBEngine::open(config, identity, keys).await.unwrap()
    }

    /// What the hex holds for a document, as stored (sealed values stay sealed).
    async fn stored_bytes(engine: &HexDBEngine, tessellation: &str) -> String {
        let ids = engine.list_documents(tessellation, None, 1000).await.unwrap().documents.iter().map(|d| d.id).collect::<Vec<_>>();
        let mut held = String::new();
        for id in ids {
            held.push_str(&String::from_utf8_lossy(&engine.held_bytes(&DocKey::new(tessellation, id)).await.unwrap()));
        }
        held
    }

    async fn dispatch(engine: &HexDBEngine, intent: &DeliveryIntent) -> Option<i64> {
        engine.dispatch_integration_intent(intent.doc_id().unwrap(), DELIVERY_TIMEOUT).await.unwrap()
    }

    #[tokio::test]
    async fn only_watched_creations_are_captured_with_the_write_and_only_the_needed_fields() {
        let (engine, dir, principal) = setup().await;
        engine.create_tessellation("crm", "user").unwrap();
        // No rule: a write captures nothing.
        engine.insert_json("crm", json!({"region": "east", "status": "lead"}), None).await.unwrap();
        assert!(outbox(&engine).await.is_empty());
        assert!(!engine.tessellation_exists(OUTBOX_TESSELLATION));

        watch_leads(&engine, &principal).await;
        let created = engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "Acme-Corp", "secret": "s3cr3t", "phone": "555-0100"}), None).await.unwrap();
        let records = outbox(&engine).await;
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.source_id, created.id.to_string());
        assert_eq!(record.rules, vec![CapturedRule { rule_id: "rule".into(), revision: 1 }]);
        // The rule's filter and fields, and the principal's row filter; nothing else.
        assert_eq!(record.snapshot, json!({"region": "east", "status": "lead", "company": "Acme-Corp"}));
        // Sealed at rest and in the change feed.
        let stored = stored_bytes(&engine, OUTBOX_TESSELLATION).await;
        assert!(stored.contains("snapshot") && !stored.contains("Acme-Corp"));
        let feed = engine.changes.since(0, 1000).unwrap();
        assert!(feed.iter().filter(|c| c.tessellation == OUTBOX_TESSELLATION).all(|c| !serde_json::to_string(&**c).unwrap().contains("Acme-Corp")));
        // The same commit: one sequence range, source then record.
        let source = feed.iter().find(|c| c.id == Some(created.id)).unwrap();
        let captured = feed.iter().find(|c| c.tessellation == OUTBOX_TESSELLATION).unwrap();
        assert_eq!(source.commit_end(), captured.commit_end());
        assert_eq!(record.commit_seq, source.seq);

        // An update isn't a creation; an aborted write captures nothing.
        engine.patch_document("crm", &created.id.to_string(), json!({"company": "B"}), None, None).await.unwrap();
        let item = BatchItem { key: DocKey::new("crm", Ulid::generate()), op: WalOp::Put(doc("crm", json!({"region": "east", "status": "lead"}))), expected_seq: None };
        let stale = (DocKey::new("crm", Ulid::generate()), 5);
        assert!(engine.commit_checked(vec![item], &[stale]).await.unwrap().is_none());
        assert_eq!(outbox(&engine).await.len(), 1);

        // A paused rule stops capture.
        let mut paused = engine.get_notification_rule("rule").await.unwrap().unwrap();
        paused.enabled = false;
        engine.save_notification_rule(paused, &admin(), false).await.unwrap();
        engine.insert_json("crm", json!({"region": "east", "status": "lead"}), None).await.unwrap();
        assert_eq!(outbox(&engine).await.len(), 1);
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn captured_events_become_one_intent_and_deliver_only_approved_fields() {
        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        let fake = adapter(Vec::new());
        engine.register_integration_adapter("slack", fake.clone());
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "A", "secret": "s3cr3t"}), None).await.unwrap();
        engine.insert_json("crm", json!({"region": "east", "status": "customer", "company": "B"}), None).await.unwrap();
        // A row the principal can't read isn't for its rules.
        engine.insert_json("crm", json!({"region": "west", "status": "lead", "company": "C"}), None).await.unwrap();
        // The customer matches no rule's filter, so it was never captured; the west lead
        // was (its row is decided at send time, as the connection user is then).
        assert_eq!(engine.capture_integration_outbox().await.unwrap(), 2);
        assert!(outbox(&engine).await.is_empty(), "captured records are consumed in the same commit");
        let intents = active(&engine).await;
        assert_eq!(intents.len(), 1);
        let intent = &intents[0];
        assert_eq!(intent.state, DeliveryState::Pending);
        assert!(!intent.summary().to_string().contains("s3cr3t"));
        assert!(intent.summary().get("source_id").is_none());
        let stored = stored_bytes(&engine, DELIVERY_INTENTS_TESSELLATION).await;
        assert!(stored.contains("payload") && !stored.contains("s3cr3t"), "the captured fields stay sealed in the intent");

        assert_eq!(dispatch(&engine, intent).await, None);
        let sent = fake.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["company"], "A");
        assert_ne!(sent[0]["secret"], "s3cr3t", "the principal's mask applies");
        assert!(sent[0].get("region").is_none() && sent[0].get("status").is_none());
        assert!(active(&engine).await.is_empty());
        let finished = engine.get_integration_delivery_intent(&intent.id).await.unwrap().unwrap();
        assert_eq!(finished.state, DeliveryState::Delivered);
        assert_eq!(finished.receipt.as_deref(), Some("ts-1"));
        assert!(finished.payload.is_none(), "a finished delivery keeps no captured fields");
        let (attempts, next) = engine.integration_delivery_attempts_page(&intent.id, None).await.unwrap();
        assert_eq!((attempts.len(), next), (1, None));
        assert!(engine.replay_integration_delivery(&intent.id, &admin()).await.is_err(), "a delivered message isn't sent again");
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sends_are_recorded_before_the_provider_and_an_unknown_outcome_is_never_repeated() {
        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "A"}), None).await.unwrap();
        engine.capture_integration_outbox().await.unwrap();
        let intent = active(&engine).await.pop().unwrap();
        let id = intent.doc_id().unwrap();

        // No adapter yet: it waits, untouched.
        assert!(dispatch(&engine, &intent).await.is_some());
        assert_eq!(active(&engine).await[0].attempts, 0);

        let fake = adapter(vec![AdapterOutcome::Retry { error_code: "429".into(), retry_after_ms: 60_000 }]);
        engine.register_integration_adapter("slack", fake.clone());
        let before = now_ms();
        let next = dispatch(&engine, &intent).await.unwrap();
        assert!(next >= before + 60_000, "the provider's retry timing is honored");
        assert_eq!(active(&engine).await[0].state, DeliveryState::Retry);
        assert!(dispatch(&engine, &intent).await.is_some_and(|at| at >= before + 60_000), "not before then");
        assert_eq!(fake.sent.lock().unwrap().len(), 1);

        // A send that times out may have been accepted: outcome unknown, not retried.
        engine.pause_integration_delivery(&intent.id, &admin()).await.unwrap();
        engine.replay_integration_delivery(&intent.id, &admin()).await.unwrap();
        let hanging = Arc::new(FakeAdapter { hang: true, ..Default::default() });
        engine.register_integration_adapter("slack", hanging);
        assert_eq!(engine.dispatch_integration_intent(id, Duration::from_millis(10)).await.unwrap(), None);
        let unknown = active(&engine).await.pop().unwrap();
        assert_eq!((unknown.state, unknown.last_error_code.as_deref()), (DeliveryState::OutcomeUnknown, Some("timeout")));
        engine.register_integration_adapter("slack", fake.clone());
        assert_eq!(dispatch(&engine, &intent).await, None);
        assert_eq!(fake.sent.lock().unwrap().len(), 1, "only an operator's replay sends it again");
        let hint = active(&engine).await.pop().unwrap().summary()["recovery"].as_str().unwrap_or_default().to_string();
        assert!(hint.contains("replay only if it's missing"), "{hint}");

        // A field masked since capture isn't sent on a replay either: refused, with the reason.
        let restrict = |mask: Value| RoleInput {
            name: Some("integration-test".into()), description: None,
            permissions: Some(vec!["read".into(), "write".into()]),
            restrictions: Some(serde_json::from_value(json!({ "crm": { "filter": {"region":"east"}, "mask": mask } })).unwrap()),
        };
        users::update_role(&engine, "integration-test", restrict(json!({"secret": {}, "company": {}}))).await.unwrap();
        engine.replay_integration_delivery(&intent.id, &admin()).await.unwrap();
        assert_eq!(dispatch(&engine, &intent).await, None);
        let refused = active(&engine).await.pop().unwrap();
        assert_eq!((refused.state, refused.last_error_code.as_deref()), (DeliveryState::DeadLetter, Some("field_protected")));
        assert_eq!(fake.sent.lock().unwrap().len(), 1, "nothing masked reaches the provider");
        users::update_role(&engine, "integration-test", restrict(json!({"secret": {}}))).await.unwrap();

        // A send in flight when its worker stopped: interrupted once its lease runs out.
        engine.replay_integration_delivery(&intent.id, &admin()).await.unwrap();
        let Begin::Send { token, .. } = engine.begin_delivery_send(id, Duration::from_secs(30)).await.unwrap() else { panic!("ready to send") };
        let mut sending = active(&engine).await.pop().unwrap();
        assert_eq!(sending.state, DeliveryState::Sending);
        assert!(engine.discard_integration_delivery(&intent.id, &admin()).await.is_err());
        sending.next_attempt_ms = 0;
        engine.put_system_documents(DELIVERY_INTENTS_TESSELLATION, vec![stored_document(DELIVERY_INTENTS_TESSELLATION, id, &sending).unwrap()]).await.unwrap();
        assert_eq!(dispatch(&engine, &intent).await, None);
        assert_eq!(active(&engine).await[0].state, DeliveryState::OutcomeUnknown);
        assert!(engine.complete_delivery_send(id, &token, AdapterOutcome::Delivered { receipt: None }).await.is_err(), "a stale send can't finish it");

        engine.discard_integration_delivery(&intent.id, &admin()).await.unwrap();
        let discarded = engine.get_integration_delivery_intent(&intent.id).await.unwrap().unwrap();
        assert_eq!(discarded.state, DeliveryState::Discarded);
        assert!(discarded.payload.is_none());
        let (attempts, _) = engine.integration_delivery_attempts_page(&intent.id, None).await.unwrap();
        assert_eq!(attempts.iter().map(|a| a.attempt).collect::<Vec<_>>(), vec![1, 2, 3]);
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retries_are_bounded_and_dead_letters_can_be_replayed() {
        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        let retry = || AdapterOutcome::Retry { error_code: "503".into(), retry_after_ms: 0 };
        let fake = adapter((0..MAX_INTEGRATION_ATTEMPTS).map(|_| retry()).collect());
        engine.register_integration_adapter("slack", fake.clone());
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "A"}), None).await.unwrap();
        engine.capture_integration_outbox().await.unwrap();
        let intent = active(&engine).await.pop().unwrap();
        let id = intent.doc_id().unwrap();
        for attempt in 1..=MAX_INTEGRATION_ATTEMPTS {
            let mut current = active(&engine).await.pop().unwrap();
            current.next_attempt_ms = 0;
            engine.put_system_documents(DELIVERY_INTENTS_TESSELLATION, vec![stored_document(DELIVERY_INTENTS_TESSELLATION, id, &current).unwrap()]).await.unwrap();
            let next = dispatch(&engine, &intent).await;
            if attempt < MAX_INTEGRATION_ATTEMPTS {
                let delay = next.unwrap() - now_ms();
                assert!(delay >= (1000i64 << (attempt - 1).min(10)) - 1000, "attempt {attempt} backs off");
            }
        }
        let dead = active(&engine).await.pop().unwrap();
        assert_eq!((dead.state, dead.attempts), (DeliveryState::DeadLetter, MAX_INTEGRATION_ATTEMPTS));
        engine.replay_integration_delivery(&intent.id, &admin()).await.unwrap();
        assert_eq!(dispatch(&engine, &intent).await, None);
        assert_eq!(engine.get_integration_delivery_intent(&intent.id).await.unwrap().unwrap().state, DeliveryState::Delivered);
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dispatch_rechecks_the_rule_connection_and_permissions_as_they_are_now() {
        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        let fake = adapter(Vec::new());
        engine.register_integration_adapter("slack", fake.clone());
        let mut intents = Vec::new();
        for company in ["A", "B", "C", "D"] {
            engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": company}), None).await.unwrap();
        }
        engine.capture_integration_outbox().await.unwrap();
        intents.extend(active(&engine).await);
        assert_eq!(intents.len(), 4);

        // A paused connection holds its deliveries without an attempt.
        let mut slack = engine.get_integration_connection("slack").await.unwrap().unwrap();
        slack.enabled = false;
        engine.save_integration_connection(slack.clone(), &admin(), false).await.unwrap();
        assert!(dispatch(&engine, &intents[0]).await.is_some());
        assert_eq!(engine.get_integration_delivery_intent(&intents[0].id).await.unwrap().unwrap().state, DeliveryState::Pending);
        slack.enabled = true;
        engine.save_integration_connection(slack, &admin(), false).await.unwrap();

        // A rule that now needs a field that wasn't captured can't decide: refused, visibly.
        engine.save_notification_rule(rule(json!({"status": "lead"}), &["company", "phone"]), &admin(), false).await.unwrap();
        assert_eq!(dispatch(&engine, &intents[0]).await, None);
        let refused = engine.get_integration_delivery_intent(&intents[0].id).await.unwrap().unwrap();
        assert_eq!((refused.state, refused.last_error_code.as_deref()), (DeliveryState::DeadLetter, Some("fields_not_captured")));

        // A filter the event no longer matches: skipped, finished.
        engine.save_notification_rule(rule(json!({"status": "customer"}), &["company"]), &admin(), false).await.unwrap();
        assert_eq!(dispatch(&engine, &intents[1]).await, None);
        assert_eq!(engine.get_integration_delivery_intent(&intents[1].id).await.unwrap().unwrap().state, DeliveryState::Skipped);

        // A principal whose read grant is gone: refused.
        engine.save_notification_rule(rule(json!({"status": "lead"}), &["company"]), &admin(), false).await.unwrap();
        users::ensure_service_user(&engine, "integration-test-user", vec![]).await.unwrap();
        assert_eq!(dispatch(&engine, &intents[2]).await, None);
        let forbidden = engine.get_integration_delivery_intent(&intents[2].id).await.unwrap().unwrap();
        assert_eq!((forbidden.state, forbidden.last_error_code.as_deref()), (DeliveryState::DeadLetter, Some("forbidden")));

        // A deleted rule delivers nothing more.
        engine.delete_notification_rule("rule", &admin()).await.unwrap();
        assert_eq!(dispatch(&engine, &intents[3]).await, None);
        assert_eq!(engine.get_integration_delivery_intent(&intents[3].id).await.unwrap().unwrap().state, DeliveryState::Skipped);
        assert!(fake.sent.lock().unwrap().is_empty());
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn restored_data_holds_dispatch_until_an_administrator_reconciles_it() {
        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "A"}), None).await.unwrap();
        engine.capture_integration_outbox().await.unwrap();
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "B"}), None).await.unwrap();
        let backup = engine.backup(Some("held"), crate::engine::BackupScope::Lattice).await.unwrap();
        engine.shutdown().await.unwrap();
        drop(engine);

        let restored_dir = std::path::PathBuf::from(&backup.path);
        let open_restored = || async {
            let mut config = crate::HexConfig::default();
            config.storage.path = restored_dir.to_string_lossy().into_owned();
            config.storage.encryption_key = "base64:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into();
            let keys = std::sync::Arc::new(crate::crypt::KeyRing::new(&[7u8; 32], &[]));
            let identity = crate::engine::HexIdentity { id: Ulid::generate(), name: "Test".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
            HexDBEngine::open(config, identity, keys).await.unwrap()
        };
        let restored = open_restored().await;
        assert!(restored.is_outbound_dispatch_held(), "the catalog marks restored data");
        restored.register_integration_adapter("slack", adapter(Vec::new()));
        restored.capture_integration_outbox().await.unwrap();
        assert!(dispatch(&restored, &active(&restored).await[0]).await.is_some(), "the mark alone holds dispatch");
        restored.apply_restore_hold().await.unwrap();
        // The hold is in the data now (replicas and later Overseers keep it), not just the catalog.
        assert!(!restored.is_outbound_dispatch_held());
        let hold = restored.integration_delivery_control().await.unwrap().hold.unwrap();
        let intents = active(&restored).await;
        assert_eq!(intents.len(), 2);
        for intent in &intents {
            assert!(intent.event_created < hold.since);
            assert!(dispatch(&restored, intent).await.is_some(), "held");
        }
        restored.shutdown().await.unwrap();
        drop(restored);
        let restored = open_restored().await;
        assert!(restored.integration_delivery_control().await.unwrap().hold.is_some(), "the hold survives a restart");
        let operator = Principal::new(
            "operator".into(), "operator".into(), String::new(),
            vec![RoleGrant { name: "reader".into(), tessellations: vec![] }],
            Credential::ApiKey { key_id: String::new() }, &RoleDefinitions::builtin(),
        );
        assert!(restored.release_integration_hold(RestoredWork::MarkUnknown, &operator).await.is_err());
        restored.release_integration_hold(RestoredWork::MarkUnknown, &admin()).await.unwrap();
        assert!(active(&restored).await.iter().all(|i| i.state == DeliveryState::OutcomeUnknown && i.last_error_code.as_deref() == Some("restored")));
        assert!(restored.release_integration_hold(RestoredWork::Resume, &admin()).await.is_err(), "not held any more");
        restored.shutdown().await.unwrap();
        drop(restored);
        std::fs::remove_dir_all(dir).unwrap();
        let _ = std::fs::remove_dir_all(restored_dir);
    }

    #[tokio::test]
    async fn a_full_backlog_stops_capture_visibly_until_an_administrator_resumes_it() {
        let (engine, dir, principal) = setup().await;
        engine.shutdown().await.unwrap();
        drop(engine);
        let engine = reopen(&dir, |config| config.integrations.max_backlog = 2).await;
        watch_leads(&engine, &principal).await;
        for company in ["A", "B"] {
            engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": company}), None).await.unwrap();
        }
        engine.check_integration_backlog().await.unwrap();
        let overflow = engine.integration_delivery_control().await.unwrap().overflow.unwrap();
        assert_eq!(overflow.backlog, 2);
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "C"}), None).await.unwrap();
        assert_eq!(outbox(&engine).await.len(), 2, "capture stopped at the limit");
        engine.check_integration_backlog().await.unwrap();
        assert_eq!(engine.integration_delivery_control().await.unwrap().overflow.unwrap().missed, 1);
        assert!(engine.resume_integration_capture(&admin()).await.is_err(), "still at the limit");
        engine.capture_integration_outbox().await.unwrap();
        let first = active(&engine).await.remove(0);
        engine.discard_integration_delivery(&first.id, &admin()).await.unwrap();
        engine.resume_integration_capture(&admin()).await.unwrap();
        assert!(engine.integration_delivery_control().await.unwrap().overflow.is_none());
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "D"}), None).await.unwrap();
        assert_eq!(outbox(&engine).await.len(), 1, "capturing again");
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn finished_deliveries_are_deleted_after_the_retention_period() {
        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        engine.register_integration_adapter("slack", adapter(Vec::new()));
        for company in ["A", "B"] {
            engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": company}), None).await.unwrap();
        }
        engine.capture_integration_outbox().await.unwrap();
        let intents = active(&engine).await;
        dispatch(&engine, &intents[0]).await;
        assert_eq!(engine.purge_integration_history().await.unwrap(), 0, "nothing is old yet");
        let old = now_ms() - 31 * 86_400_000;
        let mut finished = engine.get_integration_delivery_intent(&intents[0].id).await.unwrap().unwrap();
        finished.updated = old;
        engine.put_system_documents(DELIVERY_HISTORY_TESSELLATION, vec![stored_document(DELIVERY_HISTORY_TESSELLATION, finished.doc_id().unwrap(), &finished).unwrap()]).await.unwrap();
        let (mut attempts, _) = engine.integration_delivery_attempts_page(&intents[0].id, None).await.unwrap();
        attempts[0].at = old;
        engine.put_system_documents(DELIVERY_ATTEMPTS_TESSELLATION, vec![stored_document(DELIVERY_ATTEMPTS_TESSELLATION, Ulid::from_string(&attempts[0].id).unwrap(), &attempts[0]).unwrap()]).await.unwrap();
        assert_eq!(engine.purge_integration_history().await.unwrap(), 2);
        assert!(engine.get_integration_delivery_intent(&intents[0].id).await.unwrap().is_none());
        assert_eq!(active(&engine).await.len(), 1, "unfinished deliveries stay");
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn delivery_survives_process_death_at_capture_and_send_boundaries() {
        if let Ok(mode) = std::env::var("HEXDB_DELIVERY_CRASH_TEST") {
            let dir = std::path::PathBuf::from(std::env::var_os("HEXDB_DELIVERY_CRASH_DIR").unwrap());
            let engine = reopen(&dir, |_| {}).await;
            match mode.as_str() {
                "before-capture" => {}
                "after-capture" => {
                    engine.capture_integration_outbox().await.unwrap();
                }
                "before-send" | "after-send" => {
                    let id = Ulid::from_string(&std::env::var("HEXDB_DELIVERY_CRASH_INTENT").unwrap()).unwrap();
                    engine.register_integration_adapter("slack", adapter(Vec::new()));
                    let Begin::Send { .. } = engine.begin_delivery_send(id, Duration::from_secs(30)).await.unwrap() else { panic!("ready to send") };
                    if mode == "after-send" {
                        std::fs::write(dir.join("provider-accepted"), b"accepted").unwrap();
                    }
                }
                _ => panic!("invalid crash test mode"),
            }
            std::fs::write(dir.join(format!("ready-{mode}")), b"ready").unwrap();
            tokio::time::sleep(Duration::from_secs(120)).await;
            panic!("crash test child was not stopped");
        }

        fn kill_at(dir: &std::path::Path, mode: &str, intent: Option<&str>) {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "integrations::tests::delivery_survives_process_death_at_capture_and_send_boundaries", "--nocapture"])
                .env("HEXDB_DELIVERY_CRASH_TEST", mode)
                .env("HEXDB_DELIVERY_CRASH_DIR", dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(intent) = intent {
                cmd.env("HEXDB_DELIVERY_CRASH_INTENT", intent);
            }
            let mut child = cmd.spawn().unwrap();
            let ready = dir.join(format!("ready-{mode}"));
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !ready.exists() && std::time::Instant::now() < deadline {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let reached = ready.exists();
            if child.try_wait().unwrap().is_none() {
                child.kill().unwrap();
            }
            child.wait().unwrap();
            assert!(reached, "child did not reach {mode}");
        }

        let (engine, dir, principal) = setup().await;
        watch_leads(&engine, &principal).await;
        engine.insert_json("crm", json!({"region": "east", "status": "lead", "company": "A"}), None).await.unwrap();
        engine.shutdown().await.unwrap();
        drop(engine);

        // Killed before capture: the event is still in the outbox, committed with its write.
        kill_at(&dir, "before-capture", None);
        let engine = reopen(&dir, |_| {}).await;
        assert_eq!(outbox(&engine).await.len(), 1);
        assert!(active(&engine).await.is_empty());
        engine.shutdown().await.unwrap();
        drop(engine);

        // Killed after capture: one intent, and the record is gone with the same commit.
        kill_at(&dir, "after-capture", None);
        let engine = reopen(&dir, |_| {}).await;
        assert!(outbox(&engine).await.is_empty());
        let first = active(&engine).await.pop().unwrap();
        assert_eq!(engine.capture_integration_outbox().await.unwrap(), 0);
        engine.shutdown().await.unwrap();
        drop(engine);

        // Killed on either side of the provider call: outcome unknown, never sent again on its own.
        for mode in ["before-send", "after-send"] {
            if mode == "after-send" {
                let engine = reopen(&dir, |_| {}).await;
                engine.replay_integration_delivery(&first.id, &admin()).await.unwrap();
                engine.shutdown().await.unwrap();
                drop(engine);
            }
            kill_at(&dir, mode, Some(&first.id));
            let engine = reopen(&dir, |_| {}).await;
            let mut sending = active(&engine).await.pop().unwrap();
            assert_eq!(sending.state, DeliveryState::Sending);
            sending.next_attempt_ms = 0;
            let id = sending.doc_id().unwrap();
            engine.put_system_documents(DELIVERY_INTENTS_TESSELLATION, vec![stored_document(DELIVERY_INTENTS_TESSELLATION, id, &sending).unwrap()]).await.unwrap();
            let fake = adapter(Vec::new());
            engine.register_integration_adapter("slack", fake.clone());
            assert_eq!(dispatch(&engine, &sending).await, None);
            assert_eq!(active(&engine).await[0].state, DeliveryState::OutcomeUnknown);
            assert_eq!(dispatch(&engine, &sending).await, None);
            assert!(fake.sent.lock().unwrap().is_empty(), "an ambiguous send isn't repeated");
            engine.shutdown().await.unwrap();
            drop(engine);
        }
        assert!(dir.join("provider-accepted").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn malformed_stored_configuration_does_not_expose_values() {
        let (engine, dir, principal) = setup().await;
        let saved = engine.save_integration_connection(connection("bad", "slack", &principal, "https://hooks.slack.com/services/T0/B0/secret"), &admin(), true).await.unwrap();
        let mut stored = serde_json::to_value(engine.stored_connection(&saved.id).await.unwrap().unwrap()).unwrap();
        stored["connection"]["revision"] = json!("sensitive-value");
        engine.put_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", &saved.id), stored, None).await.unwrap();
        let error = match engine.get_integration_connection(&saved.id).await {
            Ok(_) => panic!("malformed configuration was accepted"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Stored integration configuration is invalid"));
        assert!(!error.contains("sensitive-value"));
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
    // -----------------------------------------------------------------------
    // HubSpot contact imports, against a simulated HubSpot
    // -----------------------------------------------------------------------

    /// A simulated HubSpot account: contacts, archived contacts, two to a page, and
    /// scripted failures (status, Retry-After seconds) answered before the next pages.
    #[derive(Default)]
    struct FakeHub {
        contacts: Vec<Value>,
        archived: Vec<Value>,
        failures: std::collections::VecDeque<(u16, Option<u64>)>,
        /// Requests answered normally before the failures start.
        fail_after: usize,
        requests: Vec<String>,
        token: String,
    }

    fn hub_contact(id: &str, modified: i64, properties: Value) -> Value {
        let at = jiff::Timestamp::from_millisecond(modified).unwrap().to_string();
        let mut properties = properties;
        properties["lastmodifieddate"] = json!(at);
        json!({ "id": id, "properties": properties, "updatedAt": at, "archived": false })
    }

    fn hub_page(items: &[Value], after: usize) -> Value {
        let end = (after + 2).min(items.len());
        let mut body = json!({ "results": items[after.min(end)..end] });
        if end < items.len() {
            body["paging"] = json!({ "next": { "after": end.to_string() } });
        }
        body
    }

    async fn fake_hub(hub: Arc<std::sync::Mutex<FakeHub>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let hub = hub.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let (head, body) = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 { return; }
                        buffer.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buffer).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                            if buffer.len() >= end + 4 + length {
                                break (text[..end].to_string(), text[end + 4..end + 4 + length].to_string());
                            }
                        }
                    };
                    let line = head.lines().next().unwrap_or_default().to_string();
                    let authorized = head.lines().any(|l| l.eq_ignore_ascii_case(&format!("authorization: bearer {}", hub.lock().unwrap().token)));
                    let (status, retry, reply) = {
                        let mut hub = hub.lock().unwrap();
                        hub.requests.push(line.clone());
                        let target = line.split(' ').nth(1).unwrap_or_default().to_string();
                        let url = reqwest::Url::parse(&format!("http://x{target}")).unwrap();
                        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
                        let failing = hub.requests.len() > hub.fail_after;
                        if let Some((status, retry)) = failing.then(|| hub.failures.pop_front()).flatten() {
                            (status, retry, json!({ "status": "error", "message": "token hub-token-secret is wrong" }))
                        } else if !authorized {
                            (401, None, json!({ "status": "error" }))
                        } else if url.path() == "/crm/v3/objects/contacts" {
                            let after = query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
                            let items = if query.get("archived").map(String::as_str) == Some("true") { hub.archived.clone() } else { hub.contacts.clone() };
                            (200, None, hub_page(&items, after))
                        } else if url.path() == "/crm/v3/objects/contacts/search" {
                            let request: Value = serde_json::from_str(&body).unwrap();
                            let since: i64 = request["filterGroups"][0]["filters"][0]["value"].as_str().unwrap().parse().unwrap();
                            let after = request["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
                            let modified = |c: &Value| c["updatedAt"].as_str().unwrap().parse::<jiff::Timestamp>().unwrap().as_millisecond();
                            let mut items: Vec<Value> = hub.contacts.iter().filter(|c| modified(c) >= since).cloned().collect();
                            items.sort_by_key(modified);
                            (200, None, hub_page(&items, after))
                        } else {
                            (404, None, json!({}))
                        }
                    };
                    let reply = reply.to_string();
                    let retry = retry.map(|s| format!("retry-after: {s}\r\n")).unwrap_or_default();
                    let _ = stream.write_all(format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{retry}\r\n{reply}", reply.len()).as_bytes()).await;
                });
            }
        });
        base
    }

    /// An engine importing from a simulated HubSpot into `crm` (the test role's rows are
    /// region east, and its `secret` is masked), with a job for region, company and email.
    async fn import_setup() -> (HexDBEngine, std::path::PathBuf, String, Arc<std::sync::Mutex<FakeHub>>) {
        let hub = Arc::new(std::sync::Mutex::new(FakeHub { token: "hub-token-secret".into(), ..Default::default() }));
        let base = fake_hub(hub.clone()).await;
        let (engine, dir, principal) = setup_with(|config| {
            config.integrations.hubspot_api = base;
            config.integrations.private_networks = true;
        }).await;
        engine.create_tessellation("crm", "user").unwrap();
        engine.save_integration_connection(connection("hub", "hubspot", &principal, "hub-token-secret"), &admin(), true).await.unwrap();
        let job = ImportJob {
            id: "contacts".into(), name: "Contacts".into(), source_connection_id: "hub".into(),
            fields: vec!["region".into(), "company".into(), "email".into()],
            rename: BTreeMap::from([("email".into(), "contact_email".into())]), reconcile_hours: 0,
            destination_tessellation: "crm".into(), schedule: "@daily".into(), enabled: true, revision: 0, created: 0, updated: 0,
        };
        engine.save_import_job(job, &admin(), true).await.unwrap();
        (engine, dir, principal, hub)
    }

    /// Run the job until its run ends.
    async fn run_import(engine: &HexDBEngine) {
        for _ in 0..100 {
            if !engine.run_import_turn("contacts").await.unwrap() {
                return;
            }
        }
        panic!("the import didn't finish");
    }

    async fn crm(engine: &HexDBEngine) -> Vec<Value> {
        engine.list_documents("crm", None, 1000).await.unwrap().documents.iter().map(|d| d.data_json()).collect()
    }

    fn contact_doc(account: &str, id: &str) -> Ulid {
        imports::imported_id("hubspot", account, "contacts", id)
    }

    #[tokio::test]
    async fn contacts_import_once_per_identity_and_only_live_creations_notify() {
        let (engine, dir, principal, hub) = import_setup().await;
        // A rule watching every new crm document, to see what an import notifies.
        let mut slack = connection("slack", "slack", &principal, SLACK_WEBHOOK);
        slack.destination_tessellations.clear();
        engine.save_integration_connection(slack, &admin(), true).await.unwrap();
        engine.save_notification_rule(rule(json!({}), &["company"]), &admin(), true).await.unwrap();
        {
            let mut hub = hub.lock().unwrap();
            hub.contacts = vec![
                hub_contact("101", 1_000, json!({ "region": "east", "company": "A", "email": "a@x", "phone": "not-imported" })),
                hub_contact("102", 2_000, json!({ "region": "east", "company": "B", "email": "b@x" })),
                hub_contact("103", 3_000, json!({ "region": "west", "company": "C", "email": "c@x" })),
            ];
        }
        run_import(&engine).await;
        let docs = crm(&engine).await;
        assert_eq!(docs.len(), 2, "{docs:?}");
        let a = engine.read_latest(&DocKey::new("crm", contact_doc("account-hub", "101"))).await.unwrap().0.unwrap().data_json();
        assert_eq!((a["company"].as_str(), a["contact_email"].as_str(), a.get("phone"), a.get("email")), (Some("A"), Some("a@x"), None, None));
        assert_eq!((a["import"]["origin"].as_str(), a["import"]["state"].as_str(), a["import"]["id"].as_str()), (Some("backfill"), Some("active"), Some("101")));
        // The row the integration user can't write is rejected by code, nothing else.
        let status = engine.import_status("contacts", &admin()).await.unwrap();
        assert_eq!(status["last_counts"]["created"], 2);
        assert_eq!((status["rejected"][0]["source_id"].as_str(), status["rejected"][0]["code"].as_str()), (Some("103"), Some("not_permitted")), "{status}");
        assert!(!status.to_string().contains("c@x") && !status.to_string().contains("hub-token-secret"));
        // A backfill notifies nobody.
        assert!(outbox(&engine).await.is_empty(), "a backfill is quiet");

        // Live: 101's email changes and 104 is new. Same document for 101; 104 notifies.
        {
            let mut hub = hub.lock().unwrap();
            hub.contacts[0] = hub_contact("101", now_ms(), json!({ "region": "east", "company": "A", "email": "new@x" }));
            hub.contacts.push(hub_contact("104", now_ms(), json!({ "region": "east", "company": "D", "email": "d@x" })));
        }
        engine.request_import_run("contacts", false, &admin()).await.unwrap();
        run_import(&engine).await;
        assert_eq!(crm(&engine).await.len(), 3);
        let a = engine.read_latest(&DocKey::new("crm", contact_doc("account-hub", "101"))).await.unwrap().0.unwrap().data_json();
        assert_eq!((a["contact_email"].as_str(), a["import"]["origin"].as_str()), (Some("new@x"), Some("live")));
        let records = outbox(&engine).await;
        assert_eq!(records.len(), 1, "an update isn't a creation; the new contact is");
        assert_eq!(records[0].source_id, contact_doc("account-hub", "104").to_string());

        // A replay (the same window read again) writes nothing.
        let before = engine.changes.since(0, 100_000).unwrap().len();
        engine.request_import_run("contacts", false, &admin()).await.unwrap();
        run_import(&engine).await;
        let status = engine.import_status("contacts", &admin()).await.unwrap();
        assert_eq!((status["last_counts"]["created"].as_u64(), status["last_counts"]["updated"].as_u64()), (Some(0), Some(0)), "{status}");
        assert_eq!(outbox(&engine).await.len(), 1);
        let writes = engine.changes.since(0, 100_000).unwrap().into_iter().skip(before).filter(|c| c.tessellation == "crm").count();
        assert_eq!(writes, 0, "a replay adds no versions");

        // An older version is stale; equal times with different values settle on the same
        // one whichever arrives first.
        let job = engine.get_import_job("contacts").await.unwrap().unwrap();
        let stale = hubspot::Contact { id: "102".into(), modified: 1_500, properties: json!({ "region": "east", "company": "old" }).as_object().unwrap().clone(), archived: false, archived_at: None, merged: Vec::new() };
        let caller = Arc::new(users::principal_for(&engine, &principal, "t").await.unwrap());
        let upsert = |c: hubspot::Contact| {
            let (engine, job, caller) = (&engine, &job, caller.clone());
            async move { crate::access::as_caller(caller, engine.upsert_contact(job, "account-hub", &c, "live", "r")).await.unwrap() }
        };
        assert!(matches!(upsert(stale).await, imports::Upsert::Stale));
        let tie = |company: &str| hubspot::Contact { id: "102".into(), modified: 9_000, properties: json!({ "region": "east", "company": company, "email": "b@x" }).as_object().unwrap().clone(), archived: false, archived_at: None, merged: Vec::new() };
        upsert(tie("X")).await;
        upsert(tie("Y")).await;
        let first = engine.read_latest(&DocKey::new("crm", contact_doc("account-hub", "102"))).await.unwrap().0.unwrap().data_json()["company"].clone();
        upsert(tie("X")).await;
        let again = engine.read_latest(&DocKey::new("crm", contact_doc("account-hub", "102"))).await.unwrap().0.unwrap().data_json()["company"].clone();
        assert_eq!(first, again, "equal timestamps converge");

        // Equal contact IDs in two accounts are two documents.
        assert_ne!(contact_doc("account-hub", "101"), contact_doc("account-other", "101"));

        // A document someone else wrote at an import's ID, claiming a newer version without
        // the lattice's signature, is overwritten; its claim to be a backfill doesn't hide
        // its creation from rules.
        let forged_id = contact_doc("account-hub", "105");
        let forged = json!({ "region": "east", "company": "forged", "import": { "provider": "hubspot", "account": "account-hub", "object": "contacts", "id": "105", "modified": i64::MAX, "hash": "f", "origin": "backfill", "run": "r", "state": "active", "sig": "00" } });
        engine.transaction(&[crate::engine::TxOperation { kind: crate::engine::TxOpKind::Insert, tessellation: "crm".into(), id: Some(forged_id), data: Some(forged), ttl: None, if_version: None, if_match: None, filter: None, filter_source: None }], None).await.unwrap();
        assert_eq!(outbox(&engine).await.len(), 2, "an unsigned import claim is a creation like any other");
        hub.lock().unwrap().contacts.push(hub_contact("105", now_ms(), json!({ "region": "east", "company": "real", "email": "e@x" })));
        engine.request_import_run("contacts", false, &admin()).await.unwrap();
        run_import(&engine).await;
        assert_eq!(engine.read_latest(&DocKey::new("crm", forged_id)).await.unwrap().0.unwrap().data_json()["company"], "real");
        assert!(hub.lock().unwrap().requests.iter().all(|r| !r.contains("hub-token-secret")));
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_interrupted_import_resumes_from_its_checkpoint_and_says_why_it_stopped() {
        let (engine, dir, _principal, hub) = import_setup().await;
        {
            let mut hub = hub.lock().unwrap();
            hub.contacts = (1..=5).map(|i| hub_contact(&format!("{i}"), i * 1000, json!({ "region": "east", "company": format!("C{i}"), "email": format!("{i}@x") }))).collect();
            // The first page reads, then HubSpot fails: that page stays written and checkpointed.
            hub.failures = [(500, None)].into();
            hub.fail_after = 1;
        }
        assert!(!engine.run_import_turn("contacts").await.unwrap());
        let state = engine.import_state("contacts").await.unwrap().unwrap();
        assert_eq!((state.last_error.as_deref(), state.cursor.as_deref(), state.run.is_some()), (Some("unavailable"), Some("2"), true));
        assert_eq!(crm(&engine).await.len(), 2);
        // The next turn (another worker, after a restart) goes on from page 2.
        let asked = hub.lock().unwrap().requests.len();
        run_import(&engine).await;
        assert!(hub.lock().unwrap().requests[asked].contains("after=2"), "it resumed from the checkpoint");
        let state = engine.import_state("contacts").await.unwrap().unwrap();
        assert!(state.run.is_none() && state.backfill_done);
        assert_eq!(crm(&engine).await.len(), 5, "nothing twice");
        hub.lock().unwrap().fail_after = 0;

        // A throttled live run: the checkpoint stays and it comes back after Retry-After.
        hub.lock().unwrap().failures = [(429, Some(7))].into();
        engine.request_import_run("contacts", false, &admin()).await.unwrap();
        let before = now_ms();
        assert!(!engine.run_import_turn("contacts").await.unwrap());
        let state = engine.import_state("contacts").await.unwrap().unwrap();
        assert_eq!(state.last_error.as_deref(), Some("throttled"));
        assert!(state.next_run >= before + 7_000 && state.run.is_some());

        // An expired token: stopped with the recovery to rotate it, and resumed after.
        hub.lock().unwrap().token = "rotated-token".into();
        assert!(!engine.run_import_turn("contacts").await.unwrap());
        let status = engine.import_status("contacts", &admin()).await.unwrap();
        assert_eq!(status["last_error"], "credential_rejected");
        assert!(status["recovery"].as_str().unwrap().contains("Rotate"), "{status}");
        assert!(!status.to_string().contains("hub-token-secret"), "HubSpot's error body isn't kept");
        let mut rotated = engine.get_integration_connection("hub").await.unwrap().unwrap();
        rotated.credential = Some("rotated-token".into());
        engine.save_integration_connection(rotated, &admin(), false).await.unwrap();
        run_import(&engine).await;
        assert!(engine.import_status("contacts", &admin()).await.unwrap()["last_error"].is_null());

        // A reconciliation marks archived and merged contacts and keeps their values; one
        // that's simply absent keeps its last known record.
        {
            let mut hub = hub.lock().unwrap();
            let mut archived = hub.contacts.remove(1);
            archived["archived"] = json!(true);
            archived["archivedAt"] = json!("2026-12-01T00:00:00Z");
            hub.archived = vec![archived];
            hub.contacts[0]["properties"]["hs_merged_object_ids"] = json!("3");
            hub.contacts.remove(1); // 3, merged into 1
            hub.contacts.remove(1); // 4, gone without a trace
        }
        engine.request_import_run("contacts", true, &admin()).await.unwrap();
        run_import(&engine).await;
        let read = |id: &str| { let engine = &engine; let id = id.to_string(); async move { engine.read_latest(&DocKey::new("crm", contact_doc("account-hub", &id))).await.unwrap().0.unwrap().data_json() } };
        let two = read("2").await;
        assert_eq!((two["import"]["state"].as_str(), two["company"].as_str()), (Some("archived"), Some("C2")));
        let three = read("3").await;
        assert_eq!((three["import"]["state"].as_str(), three["import"]["merged_into"].as_str()), (Some("merged"), Some("1")));
        assert_eq!(read("4").await["import"]["state"], "active", "no evidence, no change");
        assert_eq!(crm(&engine).await.len(), 5);
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

}
