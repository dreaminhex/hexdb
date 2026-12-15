// Shared configuration for integration providers.

use crate::engine::{EngineError, HexDBEngine};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use ulid::Ulid;

pub const CONNECTIONS_TESSELLATION: &str = "_integrations_connections";
pub const RULES_TESSELLATION: &str = "_integrations_rules";
pub const IMPORT_JOBS_TESSELLATION: &str = "_integrations_import_jobs";

fn doc_id(kind: &str, id: &str) -> Ulid {
    let context = format!("HexDB 2026 integration {kind} id v1");
    let hash = blake3::derive_key(&context, id.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().unwrap()))
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    EngineError::Invalid(message.into()).into()
}

fn fingerprint(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let hex = digest[..8].iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!("sha256:{hex}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationConnection {
    pub id: String,
    pub provider: String,
    pub name: String,
    pub owner: String,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub credential_ref: Option<String>,
    #[serde(default)]
    pub destination_tessellations: Vec<String>,
    #[serde(default)]
    pub enabled: bool,
    pub revision: u64,
    pub created: i64,
    pub updated: i64,
}

impl IntegrationConnection {
    fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() || self.id.len() > 128 { bail!(invalid("Connection id must be 1 to 128 characters.")); }
        if self.provider.trim().is_empty() || self.provider.len() > 64 { bail!(invalid("Connection provider must be 1 to 64 characters.")); }
        if self.name.trim().is_empty() || self.name.len() > 128 { bail!(invalid("Connection name must be 1 to 128 characters.")); }
        if self.destination_tessellations.iter().any(|v| v.trim().is_empty() || v.len() > 128) { bail!(invalid("Destination tessellations are invalid.")); }
        Ok(())
    }

    pub fn redacted(mut self) -> Self {
        self.credential = None;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationRule {
    pub id: String,
    pub name: String,
    pub connection_id: String,
    pub event: String,
    pub tessellations: Vec<String>,
    #[serde(default)]
    pub filter: Value,
    #[serde(default)]
    pub fields: Vec<String>,
    pub destination: String,
    #[serde(default)]
    pub enabled: bool,
    pub revision: u64,
    pub created: i64,
    pub updated: i64,
}

impl NotificationRule {
    fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() || self.id.len() > 128 { bail!(invalid("Rule id must be 1 to 128 characters.")); }
        if self.connection_id.trim().is_empty() { bail!(invalid("Rule connection_id is required.")); }
        if self.event.trim().is_empty() || self.event.len() > 64 { bail!(invalid("Rule event must be 1 to 64 characters.")); }
        if self.destination.trim().is_empty() || self.destination.len() > 1024 { bail!(invalid("Rule destination is required and must be 1 to 1024 characters.")); }
        let lower = self.destination.to_ascii_lowercase();
        if lower.contains('@') || lower.starts_with("http://") || lower.starts_with("https://") {
            bail!(invalid("Rule destination must be an opaque reference, not a credential or webhook URL."));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportJob {
    pub id: String,
    pub name: String,
    pub source_connection_id: String,
    #[serde(default)]
    pub fields: Vec<String>,
    pub destination_tessellation: String,
    pub schedule: String,
    #[serde(default)]
    pub enabled: bool,
    pub revision: u64,
    pub created: i64,
    pub updated: i64,
}

impl ImportJob {
    fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() || self.id.len() > 128 { bail!(invalid("Import job id must be 1 to 128 characters.")); }
        if self.source_connection_id.trim().is_empty() { bail!(invalid("Import source_connection_id is required.")); }
        if self.destination_tessellation.trim().is_empty() || self.destination_tessellation.len() > 128 { bail!(invalid("Import destination tessellation is required.")); }
        if self.schedule.trim().is_empty() || self.schedule.len() > 128 { bail!(invalid("Import schedule is required.")); }
        Ok(())
    }
}

/// Stable input contract shared by Slack and HubSpot adapters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterInput {
    pub event_id: String,
    pub connection_id: String,
    pub revision: u64,
    pub operation: String,
    pub provider: String,
    pub fields: serde_json::Map<String, Value>,
    pub destination_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AdapterOutcome {
    Delivered { receipt: String },
    Retry { error_code: String, retry_after_ms: u64 },
    OutcomeUnknown { error_code: String },
    DeadLetter { error_code: String, reason: String },
}

impl HexDBEngine {
    pub async fn list_integration_connections(&self) -> Result<Vec<IntegrationConnection>> {
        if !self.tessellation_exists(CONNECTIONS_TESSELLATION) { return Ok(Vec::new()); }
        let page = self.list_documents(CONNECTIONS_TESSELLATION, None, usize::MAX).await?;
        let mut list = page.documents.iter().filter_map(|d| serde_json::from_value::<IntegrationConnection>(d.data_json()).ok()).map(IntegrationConnection::redacted).collect::<Vec<_>>();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_integration_connection(&self, id: &str) -> Result<Option<IntegrationConnection>> {
        let Some(doc) = self.get_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", id)).await? else { return Ok(None); };
        Ok(serde_json::from_value(doc.data_json()).ok().map(IntegrationConnection::redacted))
    }

    pub async fn save_integration_connection(&self, mut connection: IntegrationConnection, by: &str, create: bool) -> Result<IntegrationConnection> {
        connection.validate()?;
        let existing = self.get_integration_connection_secret(&connection.id).await?;
        match (&existing, create) {
            (Some(_), true) => bail!(EngineError::Conflict(format!("An integration connection named '{}' already exists.", connection.id))),
            (None, false) => bail!(EngineError::NotFound(format!("Integration connection '{}' not found.", connection.id))),
            _ => {}
        }
        let now = jiff::Timestamp::now().as_millisecond();
        if let Some(old) = &existing {
            if connection.credential.as_ref().is_none_or(|v| v.is_empty()) {
                connection.credential = old.credential.clone();
            }
            connection.credential_ref = old.credential_ref.clone();
            connection.created = old.created;
            connection.revision = old.revision.saturating_add(1);
        } else {
            connection.created = now;
            connection.revision = 1;
        }
        if let Some(secret) = connection.credential.as_ref().filter(|v| !v.is_empty()) {
            connection.credential_ref = Some(fingerprint(secret));
        } else {
            connection.credential = None;
            connection.credential_ref = None;
        }
        connection.owner = if connection.owner.trim().is_empty() { by.to_string() } else { connection.owner.clone() };
        connection.updated = now;
        let mut data = serde_json::to_value(&connection)?;
        if let (Value::Object(map), Some(_)) = (&mut data, connection.credential.as_ref()) {
            map.insert("credential_set".into(), Value::Bool(true));
        }
        if connection.credential.is_some() {
            self.sealer.seal_json(
                CONNECTIONS_TESSELLATION,
                &doc_id("connection", &connection.id).to_string(),
                &mut data,
                &["credential".to_string()],
            );
        }
        self.ensure_system_tessellation(CONNECTIONS_TESSELLATION)?;
        self.put_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", &connection.id), data, None).await?;
        Ok(connection.redacted())
    }

    async fn get_integration_connection_secret(&self, id: &str) -> Result<Option<IntegrationConnection>> {
        let Some(doc) = self.get_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", id)).await? else { return Ok(None); };
        Ok(serde_json::from_value(doc.data_json()).ok())
    }

    pub async fn delete_integration_connection(&self, id: &str) -> Result<bool> {
        if self.get_integration_connection_secret(id).await?.is_none() { return Ok(false); }
        self.ensure_writable()?;
        self.delete_system_document(CONNECTIONS_TESSELLATION, doc_id("connection", id)).await?;
        Ok(true)
    }

    pub async fn list_notification_rules(&self) -> Result<Vec<NotificationRule>> {
        if !self.tessellation_exists(RULES_TESSELLATION) { return Ok(Vec::new()); }
        let page = self.list_documents(RULES_TESSELLATION, None, usize::MAX).await?;
        let mut list = page.documents.iter().filter_map(|d| serde_json::from_value(d.data_json()).ok()).collect::<Vec<NotificationRule>>();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_notification_rule(&self, id: &str) -> Result<Option<NotificationRule>> {
        let Some(doc) = self.get_system_document(RULES_TESSELLATION, doc_id("rule", id)).await? else { return Ok(None); };
        Ok(serde_json::from_value(doc.data_json()).ok())
    }

    pub async fn save_notification_rule(&self, mut rule: NotificationRule, by: &str, create: bool) -> Result<NotificationRule> {
        rule.validate()?;
        if self.get_integration_connection_secret(&rule.connection_id).await?.is_none() {
            bail!(EngineError::NotFound(format!("Integration connection '{}' not found.", rule.connection_id)));
        }
        let existing = self.get_notification_rule(&rule.id).await?;
        match (&existing, create) {
            (Some(_), true) => bail!(EngineError::Conflict(format!("An integration rule named '{}' already exists.", rule.id))),
            (None, false) => bail!(EngineError::NotFound(format!("Integration rule '{}' not found.", rule.id))),
            _ => {}
        }
        let now = jiff::Timestamp::now().as_millisecond();
        if let Some(old) = existing { rule.created = old.created; rule.revision = old.revision.saturating_add(1); } else { rule.created = now; rule.revision = 1; }
        rule.updated = now;
        self.ensure_system_tessellation(RULES_TESSELLATION)?;
        self.put_system_document(RULES_TESSELLATION, doc_id("rule", &rule.id), serde_json::to_value(&rule)?, None).await?;
        let _ = by;
        Ok(rule)
    }

    pub async fn delete_notification_rule(&self, id: &str) -> Result<bool> {
        if self.get_notification_rule(id).await?.is_none() { return Ok(false); }
        self.ensure_writable()?;
        self.delete_system_document(RULES_TESSELLATION, doc_id("rule", id)).await?;
        Ok(true)
    }

    pub async fn list_import_jobs(&self) -> Result<Vec<ImportJob>> {
        if !self.tessellation_exists(IMPORT_JOBS_TESSELLATION) { return Ok(Vec::new()); }
        let page = self.list_documents(IMPORT_JOBS_TESSELLATION, None, usize::MAX).await?;
        let mut list = page.documents.iter().filter_map(|d| serde_json::from_value(d.data_json()).ok()).collect::<Vec<ImportJob>>();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_import_job(&self, id: &str) -> Result<Option<ImportJob>> {
        let Some(doc) = self.get_system_document(IMPORT_JOBS_TESSELLATION, doc_id("import", id)).await? else { return Ok(None); };
        Ok(serde_json::from_value(doc.data_json()).ok())
    }

    pub async fn save_import_job(&self, mut job: ImportJob, by: &str, create: bool) -> Result<ImportJob> {
        job.validate()?;
        if self.get_integration_connection_secret(&job.source_connection_id).await?.is_none() {
            bail!(EngineError::NotFound(format!("Integration connection '{}' not found.", job.source_connection_id)));
        }
        let existing = self.get_import_job(&job.id).await?;
        match (&existing, create) {
            (Some(_), true) => bail!(EngineError::Conflict(format!("An import job named '{}' already exists.", job.id))),
            (None, false) => bail!(EngineError::NotFound(format!("Import job '{}' not found.", job.id))),
            _ => {}
        }
        let now = jiff::Timestamp::now().as_millisecond();
        if let Some(old) = existing { job.created = old.created; job.revision = old.revision.saturating_add(1); } else { job.created = now; job.revision = 1; }
        job.updated = now;
        self.ensure_system_tessellation(IMPORT_JOBS_TESSELLATION)?;
        self.put_system_document(IMPORT_JOBS_TESSELLATION, doc_id("import", &job.id), serde_json::to_value(&job)?, None).await?;
        let _ = by;
        Ok(job)
    }

    pub async fn delete_import_job(&self, id: &str) -> Result<bool> {
        if self.get_import_job(id).await?.is_none() { return Ok(false); }
        self.ensure_writable()?;
        self.delete_system_document(IMPORT_JOBS_TESSELLATION, doc_id("import", id)).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(id: &str, credential: &str) -> IntegrationConnection {
        IntegrationConnection {
            id: id.into(),
            provider: "hubspot".into(),
            name: format!("Account {id}"),
            owner: "admin".into(),
            credential: Some(credential.into()),
            credential_ref: None,
            destination_tessellations: vec!["crm_contacts".into()],
            enabled: true,
            revision: 0,
            created: 0,
            updated: 0,
        }
    }

    #[test]
    fn credentials_are_redacted_and_have_distinct_fingerprints() {
        let first = connection("one", "https://hooks.slack.test/services/one").redacted();
        let second = connection("two", "https://hooks.slack.test/services/two").redacted();
        assert_eq!(first.credential, None);
        assert_eq!(second.credential, None);
        assert_ne!(fingerprint("https://hooks.slack.test/services/one"), fingerprint("https://hooks.slack.test/services/two"));
    }

    #[test]
    fn integration_ids_are_distinct_by_kind_and_name() {
        assert_ne!(doc_id("connection", "one"), doc_id("connection", "two"));
        assert_ne!(doc_id("connection", "one"), doc_id("rule", "one"));
    }

    #[test]
    fn rules_require_approved_destinations_without_storing_a_webhook_url() {
        let mut rule = NotificationRule {
            id: "rule-one".into(),
            name: "New company".into(),
            connection_id: "slack-one".into(),
            event: "document.created".into(),
            tessellations: vec!["crm_contacts".into()],
            filter: serde_json::json!({"lifecyle":"lead"}),
            fields: vec!["company".into()],
            destination: "slack-channel:customer-events".into(),
            enabled: true,
            revision: 0,
            created: 0,
            updated: 0,
        };
        assert!(rule.validate().is_ok());
        rule.destination = "https://hooks.slack.test/secret/path".into();
        assert!(rule.validate().is_err());
    }
}
