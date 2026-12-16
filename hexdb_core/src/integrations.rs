//! Configuration and authorization shared by integration adapters.
//!
//! This module does not run providers or capture changes. Callers must check
//! authorization again at the time of every delivery or import.

use crate::{
    auth::{Action, Permission, Principal},
    document::{infer_fields_from_json, project, Document},
    engine::{EngineError, HexDBEngine},
    filter::Filter,
    users,
};
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use ulid::Ulid;
use zeroize::Zeroizing;

pub const CONNECTIONS_TESSELLATION: &str = "_integrations_connections";
pub const RULES_TESSELLATION: &str = "_integrations_rules";
pub const IMPORT_JOBS_TESSELLATION: &str = "_integrations_import_jobs";
pub const OUTBOX_TESSELLATION: &str = "_integration_outbox";
pub const DELIVERY_INTENTS_TESSELLATION: &str = "_integration_delivery_intents";
pub const DELIVERY_ATTEMPTS_TESSELLATION: &str = "_integration_delivery_attempts";
pub const DELIVERY_CURSOR_TESSELLATION: &str = "_integration_delivery_cursors";
const MAX_SECRET: usize = 16 * 1024;
const MAX_FIELDS: usize = 100;
const MAX_INTEGRATION_ATTEMPTS: u32 = 10;
const MAX_INTEGRATION_OUTBOX_BATCH: usize = 100;

fn doc_id(kind: &str, id: &str) -> Ulid {
    let input = format!("{kind}\0{id}");
    let hash = blake3::derive_key("HexDB 2026 integration id v1", input.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
}

pub fn integration_event_id(partition: u32, history_id: &str, commit_seq: u64, tessellation: &str, source_id: &Ulid, operation: &str) -> String {
    let input = format!("{partition}\0{history_id}\0{commit_seq}\0{tessellation}\0{source_id}\0{operation}");
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

fn outbox_id(event_id: &str) -> Ulid {
    let hash = blake3::derive_key("HexDB 2026 integration outbox id v1", event_id.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
}

fn intent_id(event_id: &str, rule_id: &str, destination: &str) -> Ulid {
    let input = format!("{event_id}\0{rule_id}\0{destination}");
    let hash = blake3::derive_key("HexDB 2026 integration intent id v1", input.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
}

fn attempt_id(intent_id: &str, attempt: u32) -> Ulid {
    let input = format!("{intent_id}\0{attempt}");
    let hash = blake3::derive_key("HexDB 2026 integration attempt id v1", input.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
}

fn cursor_id(partition: u32) -> Ulid {
    let hash = blake3::derive_key("HexDB 2026 integration cursor id v1", partition.to_string().as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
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
    pub fields: Vec<String>,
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

impl ImportJob {
    fn validate(&self) -> Result<()> {
        if !identifier(&self.id) || !identifier(&self.source_connection_id) || !identifier(&self.destination_tessellation) || self.name.is_empty() || self.name.len() > 128 {
            bail!(invalid("Import job identifiers or name are invalid."));
        }
        validate_fields(&self.fields)?;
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
    pub fields: Value,
    pub destination_ref: String,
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
    Delivered { receipt: Option<String> },
    Retry { error_code: String, retry_after_ms: u64 },
    OutcomeUnknown { error_code: String },
    DeadLetter { error_code: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrationOutboxRecord {
    pub event_id: String,
    pub partition: u32,
    pub history_id: String,
    pub commit_seq: u64,
    pub source_tessellation: String,
    pub source_id: String,
    pub operation: String,
    pub committed_document: Value,
    pub slice: u32,
    pub created: i64,
}

impl Drop for IntegrationOutboxRecord {
    fn drop(&mut self) {
        crate::sealed::wipe(std::mem::take(&mut self.committed_document));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Pending,
    Retry,
    Delivered,
    OutcomeUnknown,
    Paused,
    DeadLetter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryIntent {
    pub id: String,
    pub event_id: String,
    pub rule_id: String,
    pub rule_revision: u64,
    pub connection_id: String,
    pub connection_revision: u64,
    pub destination: String,
    pub state: DeliveryState,
    pub attempts: u32,
    pub next_attempt_ms: i64,
    pub last_error_code: Option<String>,
    pub last_attempt_ms: Option<i64>,
    pub created: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryAttempt {
    pub id: String,
    pub intent_id: String,
    pub event_id: String,
    pub attempt: u32,
    pub outcome: AdapterOutcome,
    pub at: i64,
    pub actor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryCursor {
    pub partition: u32,
    pub history_id: String,
    pub seq: u64,
    #[serde(default)]
    pub resync: Option<String>,
    #[serde(default)]
    pub restore_hold: bool,
    pub updated: i64,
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
        if let Some(secret) = connection.credential.take() {
            let secret = Zeroizing::new(secret);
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
        Ok(true)
    }

    pub async fn capture_integration_event(&self, record: IntegrationOutboxRecord) -> Result<()> {
        self.ensure_writable()?;
        self.ensure_system_tessellation(OUTBOX_TESSELLATION)?;
        let id = outbox_id(&record.event_id);
        if self.get_system_document(OUTBOX_TESSELLATION, id).await?.is_some() {
            return Ok(());
        }
        self.put_system_document(OUTBOX_TESSELLATION, id, serde_json::to_value(record)?, None).await
    }

    pub async fn list_integration_outbox(&self) -> Result<Vec<IntegrationOutboxRecord>> {
        let mut list: Vec<IntegrationOutboxRecord> = self.list_integration_records(OUTBOX_TESSELLATION).await?;
        fn contains_envelope(value: &Value) -> bool {
            if crate::sealed::is_envelope(value) {
                return true;
            }
            match value {
                Value::Array(values) => values.iter().any(contains_envelope),
                Value::Object(values) => values.values().any(contains_envelope),
                _ => false,
            }
        }
        for record in &mut list {
            crate::sealed::unseal_json(&record.source_tessellation, &record.source_id, &mut record.committed_document);
            if contains_envelope(&record.committed_document) {
                bail!(invalid("Stored integration outbox snapshot could not be opened."));
            }
        }
        list.sort_by_key(|record| (record.partition, record.commit_seq));
        Ok(list)
    }

    /// Capture matching rules and create one durable delivery intent per event/rule/destination.
    /// The partition cursor advances only after every eligible intent is durable.
    pub async fn process_integration_outbox(&self, partition: u32) -> Result<usize> {
        self.ensure_writable()?;
        let now = jiff::Timestamp::now().as_millisecond();
        let cursor = self.get_integration_delivery_cursor(partition).await?;
        if cursor.as_ref().is_some_and(|c| c.restore_hold || c.resync.is_some()) {
            return Ok(0);
        }
        let after = cursor.as_ref().map_or(0, |c| c.seq);
        let mut records: Vec<IntegrationOutboxRecord> = self.list_integration_outbox().await?
            .into_iter()
            .filter(|r| r.partition == partition && r.commit_seq > after)
            .take(MAX_INTEGRATION_OUTBOX_BATCH)
            .collect();
        records.sort_by_key(|r| r.commit_seq);
        if records.is_empty() {
            return Ok(0);
        }

        let rules = self.list_notification_rules().await?;
        let mut processed = 0usize;
        let mut last_seq = after;
        for record in &records {
            let kind = match record.operation.as_str() {
                "document.created" => IntegrationEventKind::Created,
                "document.updated" => IntegrationEventKind::Updated,
                "document.deleted" => IntegrationEventKind::Deleted,
                _ => continue,
            };
            let document = Document {
                id: Ulid::from_string(&record.source_id).map_err(|_| invalid("Stored outbox source id is invalid."))?,
                tessellation: record.source_tessellation.clone(),
                data: infer_fields_from_json(&record.committed_document),
                ttl: None,
            };
            for rule in rules.iter().filter(|r| r.enabled && r.tessellations.contains(&record.source_tessellation)) {
                let Some(input) = self.prepare_integration_notification(&rule.id, &record.event_id, kind, &document).await? else {
                    continue;
                };
                self.create_integration_delivery_intent(
                    &record.event_id,
                    &rule.id,
                    rule.revision,
                    &input.connection_id,
                    input.connection_revision,
                    &input.destination_ref,
                ).await?;
                processed += 1;
            }
            last_seq = record.commit_seq;
        }
        let history_id = records.last().map_or_else(|| self.history_id(), |r| r.history_id.clone());
        self.advance_integration_delivery_cursor(DeliveryCursor {
            partition,
            history_id,
            seq: last_seq,
            resync: None,
            restore_hold: false,
            updated: now,
        }).await?;
        Ok(processed)
    }

    pub async fn get_integration_delivery_cursor(&self, partition: u32) -> Result<Option<DeliveryCursor>> {
        self.get_system_document(DELIVERY_CURSOR_TESSELLATION, cursor_id(partition)).await?
            .map(|doc| read_stored(&doc)).transpose()
    }

    pub async fn advance_integration_delivery_cursor(&self, cursor: DeliveryCursor) -> Result<()> {
        self.ensure_writable()?;
        self.ensure_system_tessellation(DELIVERY_CURSOR_TESSELLATION)?;
        self.put_system_document(
            DELIVERY_CURSOR_TESSELLATION,
            cursor_id(cursor.partition),
            serde_json::to_value(cursor)?,
            None,
        ).await
    }

    pub async fn hold_integration_dispatch_for_restore(&self, partition: u32, reason: &str) -> Result<()> {
        let now = jiff::Timestamp::now().as_millisecond();
        let mut cursor = self.get_integration_delivery_cursor(partition).await?
            .unwrap_or(DeliveryCursor {
                partition,
                history_id: self.history_id(),
                seq: 0,
                resync: None,
                restore_hold: false,
                updated: now,
            });
        cursor.restore_hold = true;
        cursor.resync = Some(reason.to_string());
        cursor.updated = now;
        self.advance_integration_delivery_cursor(cursor).await
    }

    pub async fn create_integration_delivery_intent(
        &self,
        event_id: &str,
        rule_id: &str,
        rule_revision: u64,
        connection_id: &str,
        connection_revision: u64,
        destination: &str,
    ) -> Result<DeliveryIntent> {
        self.ensure_writable()?;
        let now = jiff::Timestamp::now().as_millisecond();
        let id = intent_id(event_id, rule_id, destination);
        if let Some(doc) = self.get_system_document(DELIVERY_INTENTS_TESSELLATION, id).await? {
            let mut existing: DeliveryIntent = read_stored(&doc)?;
            let config_changed = existing.rule_revision != rule_revision
                || existing.connection_revision != connection_revision
                || existing.destination != destination;
            if config_changed {
                existing.rule_revision = rule_revision;
                existing.connection_revision = connection_revision;
                existing.destination = destination.to_string();
                existing.updated = now;
                self.put_system_document(DELIVERY_INTENTS_TESSELLATION, id, serde_json::to_value(&existing)?, None).await?;
            }
            return Ok(existing);
        }
        let intent = DeliveryIntent {
            id: id.to_string(),
            event_id: event_id.to_string(),
            rule_id: rule_id.to_string(),
            rule_revision,
            connection_id: connection_id.to_string(),
            connection_revision,
            destination: destination.to_string(),
            state: DeliveryState::Pending,
            attempts: 0,
            next_attempt_ms: now,
            last_error_code: None,
            last_attempt_ms: None,
            created: now,
            updated: now,
        };
        self.put_system_document(DELIVERY_INTENTS_TESSELLATION, id, serde_json::to_value(&intent)?, None).await?;
        Ok(intent)
    }

    pub async fn list_integration_delivery_intents(&self) -> Result<Vec<DeliveryIntent>> {
        let mut list: Vec<DeliveryIntent> = self.list_integration_records(DELIVERY_INTENTS_TESSELLATION).await?;
        list.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        Ok(list)
    }

    pub async fn get_integration_delivery_intent(&self, id: &str) -> Result<Option<DeliveryIntent>> {
        let doc_id = Ulid::from_string(id).map_err(|_| invalid("Delivery intent id is invalid."))?;
        self.get_system_document(DELIVERY_INTENTS_TESSELLATION, doc_id).await?.map(|doc| read_stored(&doc)).transpose()
    }

    pub async fn record_integration_delivery_attempt(
        &self,
        intent_id: &str,
        outcome: AdapterOutcome,
        actor: &str,
    ) -> Result<DeliveryIntent> {
        self.ensure_writable()?;
        let doc_id = if let Ok(id) = Ulid::from_string(intent_id) {
            id
        } else {
            bail!(invalid("Delivery intent id is invalid."));
        };
        let doc = self.get_system_document(DELIVERY_INTENTS_TESSELLATION, doc_id).await?
            .ok_or_else(|| EngineError::NotFound("Integration delivery intent not found.".into()))?;
        let mut intent: DeliveryIntent = read_stored(&doc)?;
        if intent.state == DeliveryState::Paused || intent.state == DeliveryState::Delivered {
            bail!(EngineError::Conflict("Integration delivery intent cannot accept an attempt in its current state.".into()));
        }
        let now = jiff::Timestamp::now().as_millisecond();
        intent.attempts = intent.attempts.checked_add(1).ok_or_else(|| invalid("Delivery attempt count exhausted."))?;
        intent.last_attempt_ms = Some(now);
        let outcome = if intent.attempts >= MAX_INTEGRATION_ATTEMPTS {
            match &outcome {
                AdapterOutcome::Retry { error_code, .. } => AdapterOutcome::DeadLetter { error_code: error_code.clone() },
                AdapterOutcome::OutcomeUnknown { error_code } => AdapterOutcome::DeadLetter { error_code: error_code.clone() },
                other => other.clone(),
            }
        } else {
            outcome
        };
        let (state, next, error) = match &outcome {
            AdapterOutcome::Delivered { .. } => (DeliveryState::Delivered, i64::MAX, None),
            AdapterOutcome::Retry { error_code, retry_after_ms } => (
                DeliveryState::Retry,
                now.saturating_add(i64::try_from(*retry_after_ms).unwrap_or(i64::MAX)),
                Some(error_code.clone()),
            ),
            AdapterOutcome::OutcomeUnknown { error_code } => (DeliveryState::OutcomeUnknown, now, Some(error_code.clone())),
            AdapterOutcome::DeadLetter { error_code } => (DeliveryState::DeadLetter, i64::MAX, Some(error_code.clone())),
        };
        intent.state = state;
        intent.next_attempt_ms = next;
        intent.last_error_code = error;
        intent.updated = now;
        let attempt = DeliveryAttempt {
            id: attempt_id(intent_id, intent.attempts).to_string(),
            intent_id: intent_id.to_string(),
            event_id: intent.event_id.clone(),
            attempt: intent.attempts,
            outcome,
            at: now,
            actor: actor.to_string(),
        };
        let attempt_doc = crate::document::Document {
            id: attempt_id(intent_id, intent.attempts),
            tessellation: DELIVERY_ATTEMPTS_TESSELLATION.to_string(),
            data: crate::document::infer_fields_from_json(&serde_json::to_value(&attempt)?),
            ttl: None,
        };
        let intent_doc = crate::document::Document {
            id: doc_id,
            tessellation: DELIVERY_INTENTS_TESSELLATION.to_string(),
            data: crate::document::infer_fields_from_json(&serde_json::to_value(&intent)?),
            ttl: None,
        };
        self.commit_system(vec![intent_doc, attempt_doc], Vec::new()).await?;
        Ok(intent)
    }

    pub async fn set_integration_delivery_state(&self, intent_id: &str, state: DeliveryState, actor: &str) -> Result<DeliveryIntent> {
        self.ensure_writable()?;
        let id = Ulid::from_string(intent_id).map_err(|_| invalid("Delivery intent id is invalid."))?;
        let doc = self.get_system_document(DELIVERY_INTENTS_TESSELLATION, id).await?
            .ok_or_else(|| EngineError::NotFound("Integration delivery intent not found.".into()))?;
        let mut intent: DeliveryIntent = read_stored(&doc)?;
        match state {
            DeliveryState::Paused | DeliveryState::Pending => {}
            DeliveryState::DeadLetter | DeliveryState::Retry | DeliveryState::Delivered | DeliveryState::OutcomeUnknown => {
                bail!(invalid("Use an attempt outcome or replay to change delivery state."));
            }
        }
        let now = jiff::Timestamp::now().as_millisecond();
        intent.state = state;
        intent.next_attempt_ms = if state == DeliveryState::Pending { now } else { i64::MAX };
        intent.updated = now;
        let intent_doc = crate::document::Document {
            id,
            tessellation: DELIVERY_INTENTS_TESSELLATION.to_string(),
            data: crate::document::infer_fields_from_json(&serde_json::to_value(&intent)?),
            ttl: None,
        };
        self.commit_system(vec![intent_doc], Vec::new()).await?;
        self.audit(actor, "integration.delivery.state", intent_id, serde_json::json!({"state": state})).await;
        Ok(intent)
    }

    pub async fn replay_integration_delivery(&self, intent_id: &str, actor: &str) -> Result<DeliveryIntent> {
        self.set_integration_delivery_state(intent_id, DeliveryState::Pending, actor).await
    }

    pub async fn list_integration_delivery_attempts(&self, intent_id: Option<&str>) -> Result<Vec<DeliveryAttempt>> {
        let mut list: Vec<DeliveryAttempt> = self.list_integration_records(DELIVERY_ATTEMPTS_TESSELLATION).await?;
        if let Some(intent_id) = intent_id {
            list.retain(|attempt| attempt.intent_id == intent_id);
        }
        list.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
        Ok(list)
    }

    /// Evaluate a committed creation using current grants and return only the approved projection.
    /// `None` means the rule does not match; missing or revoked authorization is an error.
    pub async fn prepare_integration_notification(&self, rule_id: &str, event_id: &str, kind: IntegrationEventKind, doc: &Document) -> Result<Option<AdapterInput>> {
        let rule = self.get_notification_rule(rule_id).await?.ok_or_else(|| EngineError::NotFound("Integration rule not found.".into()))?;
        let connection = self.stored_connection(&rule.connection_id).await?
            .ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?.connection;
        if !rule.enabled || !connection.enabled {
            bail!(EngineError::Forbidden("Integration rule or connection is paused.".into()));
        }
        if kind != IntegrationEventKind::Created {
            return Ok(None);
        }
        if connection.provider != "slack" || !connection.allowed_destinations.contains(&rule.destination) {
            bail!(EngineError::Forbidden("Destination is not granted to the connection.".into()));
        }
        if self.is_system_tessellation(&doc.tessellation) || !rule.tessellations.contains(&doc.tessellation) {
            bail!(EngineError::Forbidden("Tessellation is not granted to the rule.".into()));
        }
        let principal = users::principal_for(self, &connection.principal_user_id, "integration").await?;
        if principal.is_admin() {
            bail!(EngineError::Forbidden("An integration principal must not be an administrator.".into()));
        }
        principal.require(Permission::Read, &doc.tessellation)?;
        let scope = principal.scope(&doc.tessellation, Action::Read);
        if !scope.allows(doc) {
            bail!(EngineError::Forbidden("The integration principal cannot read this row.".into()));
        }
        let filter = Filter::parse(&rule.filter).map_err(|_| invalid("Stored rule filter is invalid."))?;
        let (paths, all_text) = filter.referenced_paths();
        if all_text && scope.protects_fields() {
            bail!(EngineError::Forbidden("Rule filter searches protected fields.".into()));
        }
        scope.check_fields(paths.iter().map(String::as_str))?;
        if !filter.matches(doc) {
            return Ok(None);
        }
        let masked = scope.mask(doc.clone());
        Ok(Some(AdapterInput {
            event_id: event_id.to_string(),
            connection_id: connection.id,
            connection_revision: connection.revision,
            rule_id: rule.id,
            rule_revision: rule.revision,
            operation: rule.event,
            fields: project(&masked.data_json(), &rule.fields),
            destination_ref: rule.destination,
        }))
    }

    /// Obtain a credential only for a notification that currently passes all grants.
    pub async fn authorize_integration_delivery(
        &self, rule_id: &str, event_id: &str, kind: IntegrationEventKind, doc: &Document,
    ) -> Result<Option<(AdapterInput, crate::lattice_config::Secret)>> {
        let _lock = self.integrations_lock.lock().await;
        let Some(input) = self.prepare_integration_notification(rule_id, event_id, kind, doc).await? else { return Ok(None) };
        let secret = self.integration_credential(&input.connection_id).await?;
        Ok(Some((input, secret)))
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
        if project(&data, &job.fields) != data {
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


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::{Credential, RoleDefinitions}, document::infer_fields_from_json, users::{RoleGrant, RoleInput}};
    use serde_json::json;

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
        let (engine, dir) = crate::engine::test_engine().await;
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
            "https://hooks.slack.invalid/services/first",
            "https://hooks.slack.invalid/services/second",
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
        changed.credential = Some("https://hooks.slack.invalid/services/rotated".into());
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
        engine.save_integration_connection(connection("slack", "slack", &principal, "webhook-secret"), &admin, true).await.unwrap();
        engine.save_integration_connection(connection("hubspot", "hubspot", &principal, "access-secret"), &admin, true).await.unwrap();
        let rule = NotificationRule {
            id: "rule".into(), name: "rule".into(), connection_id: "slack".into(), event: "document.created".into(),
            tessellations: vec!["crm".into()], filter: json!({"status":"lead"}), fields: vec!["company".into(), "secret".into()],
            destination: "channel-slack".into(), enabled: true, revision: 0, created: 0, updated: 0,
        };
        let mut denied = rule.clone();
        denied.destination = "other-channel".into();
        assert!(engine.save_notification_rule(denied, &admin, true).await.is_err());
        engine.save_notification_rule(rule, &admin, true).await.unwrap();
        let matching = doc("crm", json!({"region":"east","status":"lead","company":"A","secret":"private","extra":"do-not-send"}));
        let input = engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Created, &matching).await.unwrap().unwrap();
        assert_eq!(input.fields["company"], "A");
        assert_ne!(input.fields["secret"], "private");
        assert!(input.fields.get("extra").is_none());
        assert!(engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Updated, &matching).await.unwrap().is_none());
        assert!(engine.prepare_integration_notification("rule", "event-1", IntegrationEventKind::Created, &doc("crm", json!({"region":"east","status":"other"}))).await.unwrap().is_none());
        let wrong_row = doc("crm", json!({"region":"west","status":"lead"}));
        assert!(engine.prepare_integration_notification("rule", "event-2", IntegrationEventKind::Created, &wrong_row).await.is_err());
        assert!(engine.prepare_integration_notification("rule", "event-3", IntegrationEventKind::Created, &doc("other", json!({}))).await.is_err());
        let job = ImportJob {
            id: "job".into(), name: "job".into(), source_connection_id: "hubspot".into(),
            fields: vec!["region".into(), "company".into(), "secret".into()],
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
        assert!(engine.authorize_integration_delivery("rule", "event-4", IntegrationEventKind::Created, &matching).await.is_err());
        users::ensure_service_user(&engine, "integration-test-user", vec![]).await.unwrap();
        assert!(engine.prepare_integration_notification("rule", "event-4", IntegrationEventKind::Created, &matching).await.is_err());
        assert!(engine.authorize_integration_import("job", &doc("crm", json!({"region":"east","company":"A"})), None).await.is_err());
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn durable_delivery_intents_attempts_and_restore_hold_are_persistent() {
        let (engine, dir, _principal) = setup().await;
        let first = engine.create_integration_delivery_intent(
            "event-1", "rule-1", 1, "connection-1", 1, "channel-1",
        ).await.unwrap();
        let repeated = engine.create_integration_delivery_intent(
            "event-1", "rule-1", 1, "connection-1", 1, "channel-1",
        ).await.unwrap();
        assert_eq!(first.id, repeated.id);
        assert_eq!(engine.list_integration_delivery_intents().await.unwrap().len(), 1);

        let retry = engine.record_integration_delivery_attempt(
            &first.id,
            AdapterOutcome::Retry { error_code: "429".into(), retry_after_ms: 250 },
            "integration-worker",
        ).await.unwrap();
        assert_eq!(retry.state, DeliveryState::Retry);
        assert_eq!(retry.attempts, 1);

        let paused = engine.set_integration_delivery_state(
            &first.id, DeliveryState::Paused, "integration-admin",
        ).await.unwrap();
        assert_eq!(paused.state, DeliveryState::Paused);
        assert!(engine.record_integration_delivery_attempt(
            &first.id,
            AdapterOutcome::Delivered { receipt: Some("accepted".into()) },
            "integration-worker",
        ).await.is_err());

        let replayed = engine.replay_integration_delivery(&first.id, "integration-admin").await.unwrap();
        assert_eq!(replayed.state, DeliveryState::Pending);
        let unknown = engine.record_integration_delivery_attempt(
            &first.id,
            AdapterOutcome::OutcomeUnknown { error_code: "timeout".into() },
            "integration-worker",
        ).await.unwrap();
        assert_eq!(unknown.state, DeliveryState::OutcomeUnknown);
        assert_eq!(engine.list_integration_delivery_attempts(Some(&first.id)).await.unwrap().len(), 2);

        let bounded = engine.create_integration_delivery_intent(
            "event-bounded", "rule-bounded", 1, "connection-bounded", 1, "channel-bounded",
        ).await.unwrap();
        let mut bounded = bounded;
        for _ in 0..MAX_INTEGRATION_ATTEMPTS {
            bounded = engine.record_integration_delivery_attempt(
                &bounded.id,
                AdapterOutcome::Retry { error_code: "503".into(), retry_after_ms: 100 },
                "integration-worker",
            ).await.unwrap();
        }
        assert_eq!(bounded.state, DeliveryState::DeadLetter);
        assert_eq!(bounded.attempts, MAX_INTEGRATION_ATTEMPTS);

        engine.hold_integration_dispatch_for_restore(0, "restored lattice requires reconciliation").await.unwrap();
        let cursor = engine.get_integration_delivery_cursor(0).await.unwrap().unwrap();
        assert!(cursor.restore_hold);
        assert!(cursor.resync.as_deref().is_some_and(|reason| reason.contains("reconciliation")));

        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn committed_user_write_and_outbox_are_one_durable_commit() {
        let (engine, dir, principal) = setup().await;
        engine.create_tessellation("crm", "test").unwrap();
        let document = engine.insert_json("crm", json!({"region":"east","status":"lead","company":"A"}), None).await.unwrap();
        let outbox = engine.list_integration_outbox().await.unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].source_id, document.id.to_string());
        assert_eq!(outbox[0].operation, "document.created");
        assert_eq!(outbox[0].committed_document["company"], "A");

        let admin = admin();
        engine.save_integration_connection(connection("slack", "slack", &principal, "secret"), &admin, true).await.unwrap();
        engine.save_notification_rule(NotificationRule {
            id: "rule".into(), name: "rule".into(), connection_id: "slack".into(), event: "document.created".into(),
            tessellations: vec!["crm".into()], filter: json!({"status":"lead"}), fields: vec!["company".into()],
            destination: "channel-slack".into(), enabled: true, revision: 0, created: 0, updated: 0,
        }, &admin, true).await.unwrap();
        assert_eq!(engine.process_integration_outbox(0).await.unwrap(), 1);
        assert_eq!(engine.list_integration_delivery_intents().await.unwrap().len(), 1);
        let cursor = engine.get_integration_delivery_cursor(0).await.unwrap().unwrap();
        assert_eq!(cursor.seq, outbox[0].commit_seq);
        assert_eq!(engine.process_integration_outbox(0).await.unwrap(), 0);

        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn outbox_opens_legacy_source_fields_and_rejects_unopenable_snapshots() {
        let (engine, dir, _) = setup().await;
        let id = Ulid::generate().to_string();
        let record = |event_id: &str, tess: &str| IntegrationOutboxRecord {
            event_id: event_id.into(), partition: 0, history_id: engine.history_id(), commit_seq: 1,
            source_tessellation: "crm".into(), source_id: id.clone(), operation: "document.created".into(),
            committed_document: json!({"secret": engine.sealer.seal(tess, &id, "secret", &json!("sensitive"))}),
            slice: 0, created: 0,
        };
        engine.capture_integration_event(record("legacy", "crm")).await.unwrap();
        assert_eq!(engine.list_integration_outbox().await.unwrap()[0].committed_document["secret"], "sensitive");
        engine.capture_integration_event(record("invalid", "other")).await.unwrap();
        assert!(engine.list_integration_outbox().await.is_err());
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn malformed_stored_configuration_does_not_expose_values() {
        let (engine, dir, principal) = setup().await;
        let saved = engine.save_integration_connection(connection("bad", "slack", &principal, "secret"), &admin(), true).await.unwrap();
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
}
