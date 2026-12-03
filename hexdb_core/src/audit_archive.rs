// HexDB Core Audit archive: a write-once copy of the audit trail outside the lattice
//
// With `security.audit_archive.*` set, the hex that stores audit events ships every new
// chained event (see `crate::audit_chain`) to an S3-compatible bucket every 5 minutes:
//
//   <prefix>/audit/<chain>/<first seq>-<last seq>.hxe       the events, sealed with the storage key
//   <prefix>/audit/<chain>/checkpoints/<last seq>.json      chain, seq, hash, time: plaintext, signed
//
// The bucket must have Object Lock in compliance mode with a default retention of at
// least the audit retention, so no one (the bucket owner included) can delete or replace
// what was shipped until it expires. That's checked before the first shipment to a bucket,
// and when the configuration is saved. The credentials only need to put objects and read
// the bucket's Object Lock configuration: the lattice can't list, read or delete its own
// archive, so neither can someone who takes it over. What's shipped is kept in a local
// file (`audit-archive.hxe`), since the archive can't be read back.
//
// `verify_against_archive` reads the archive with read-only credentials an administrator
// gives at the time (never stored) and checks that every archived event is still in the
// trail unchanged, or expired by retention.
//
// Shipping that fails for 10 minutes is audited (`audit.archive_failing`) and sent to
// administrators by email and every alert channel; `audit.archive_recovered` when it works
// again.

use crate::audit_chain::{event_hash, Problem};
use crate::engine::HexDBEngine;
use crate::objstore::{ObjectStore, StoreConfig};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

/// How often new events are shipped.
pub const SHIP_EVERY: Duration = Duration::from_secs(300);
/// How long shipping may fail before administrators are alerted.
const ALERT_AFTER_MS: i64 = 10 * 60 * 1000;
/// Events per archived object.
const BATCH: usize = 1000;
/// Associated data of an archived batch.
pub const ARCHIVE_AAD: &[u8] = b"hexdb-audit-archive";
const STATE_AAD: &[u8] = b"hexdb-audit-archive-state";
const STATE_FILE: &str = "audit-archive.hxe";

/// Providers the configuration offers.
pub const PROVIDERS: &[&str] = &["aws", "backblaze", "wasabi", "other"];

#[derive(Default)]
pub struct Runtime {
    /// Serializes passes (the periodic one and one a configuration save starts).
    pass: tokio::sync::Mutex<()>,
    status: Mutex<Status>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    /// The last pass that shipped everything (epoch milliseconds).
    pub last_shipped: Option<i64>,
    pub last_error: Option<String>,
    pub failing_since: Option<i64>,
    /// The bucket's Object Lock, as last checked.
    pub object_lock: Option<String>,
    #[serde(skip)]
    alerted: bool,
}

/// The archive's settings, when it's configured.
#[derive(Debug, Clone)]
pub struct ArchiveConfig {
    pub provider: String,
    pub store: StoreConfig,
    pub prefix: String,
}

impl ArchiveConfig {
    /// Where it ships: shipped positions belong to a destination.
    fn destination(&self) -> String {
        format!("{} {} {}", self.store.endpoint, self.store.bucket, self.prefix)
    }
}

/// What's been shipped to a destination: each chain's last shipped seq.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ShipState {
    destination: String,
    /// The bucket's Object Lock was checked for this destination.
    checked: bool,
    chains: BTreeMap<String, u64>,
}

/// What checking the trail against the archive found.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ArchiveReport {
    pub checked_at: i64,
    /// Events in the archive.
    pub archived: usize,
    /// Of those, in the trail unchanged.
    pub matched: usize,
    /// Of those, gone from the trail because they expired.
    pub expired: usize,
    /// Removed or changed after they were archived.
    pub problems: Vec<Problem>,
}

/// The archive's settings as the hosting service sets them at setup (`POST
/// /lattice/control/audit-archive`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSettings {
    pub provider: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
}

/// Check a bucket's Object Lock: on, compliance mode, a default retention of at least
/// `min_days`. Returns a short description.
pub async fn check_bucket(store: &ObjectStore, min_days: u64) -> Result<String> {
    let lock = store.object_lock().await?;
    if !lock.enabled {
        bail!("the bucket doesn't have Object Lock: create a new bucket with Object Lock enabled (most stores only allow it when the bucket is created)");
    }
    if lock.mode != "COMPLIANCE" {
        if lock.mode.is_empty() {
            bail!("the bucket has no default retention: set one in compliance mode, so every archived object is locked");
        }
        bail!("the bucket's default retention is in {} mode, not compliance mode: in any other mode an account with the right permission can delete the archive", lock.mode.to_lowercase());
    }
    if lock.days < min_days {
        bail!("the bucket's default retention is {} days; it must be at least the audit retention, {} days", lock.days, min_days);
    }
    Ok(format!("compliance mode, {} days", lock.days))
}

impl HexDBEngine {
    /// The archive's settings (None: not configured, or provider none).
    pub fn audit_archive_config(&self) -> Option<ArchiveConfig> {
        let text = |key: &str| self.config_value(key).as_str().map(str::trim).unwrap_or_default().to_string();
        let provider = text("security.audit_archive.provider");
        if !PROVIDERS.contains(&provider.as_str()) {
            return None;
        }
        let (endpoint, bucket) = (text("security.audit_archive.endpoint"), text("security.audit_archive.bucket"));
        // No access key: the hex's own AWS identity (an IAM role) signs instead.
        let access_key_id = text("security.audit_archive.access_key_id");
        let secret = self.config_secret("security.audit_archive.secret_access_key").map(|s| s.expose().to_string()).unwrap_or_default();
        if endpoint.is_empty() || bucket.is_empty() || (!access_key_id.is_empty() && secret.is_empty()) {
            return None;
        }
        let region = Some(text("security.audit_archive.region")).filter(|r| !r.is_empty()).unwrap_or_else(|| "us-east-1".into());
        let prefix = Some(text("security.audit_archive.prefix")).filter(|p| !p.is_empty()).unwrap_or_else(|| self.config.network.lattice_name.clone());
        // On a split lattice each hex stores its own events: each ships under its own folder.
        let prefix = if self.partition_map().is_single() { prefix.trim_matches('/').to_string() } else { format!("{}/hex-{}", prefix.trim_matches('/'), self.name) };
        Some(ArchiveConfig {
            provider,
            store: StoreConfig { endpoint, bucket, region, access_key_id, secret_access_key: secret },
            prefix,
        })
    }

    /// The days the archive's Object Lock must cover: the audit retention (a year when
    /// events are kept forever).
    fn archive_min_days(&self) -> u64 {
        match self.live().audit_retention_days {
            0 => 365,
            days => days,
        }
    }

    /// The archive's state for the status: configured or not, and how shipping goes.
    pub fn audit_archive_status(&self) -> Value {
        let status = self.audit_archive.status.lock().unwrap().clone();
        match self.audit_archive_config() {
            None => json!({ "enabled": false, "provider": self.config_value("security.audit_archive.provider") }),
            Some(c) => json!({
                "enabled": true,
                "provider": c.provider,
                "endpoint": c.store.endpoint,
                "bucket": c.store.bucket,
                "prefix": c.prefix,
                "this_hex_ships": self.is_writable(),
                "status": status,
            }),
        }
    }

    /// Check the configured bucket now (when the configuration is saved).
    pub async fn check_audit_archive(&self) -> Result<String> {
        let config = self.audit_archive_config().ok_or_else(|| anyhow!("the audit archive isn't configured"))?;
        let store = ObjectStore::new(config.store.clone())?;
        let summary = check_bucket(&store, self.archive_min_days()).await?;
        // A test write: the credentials can put objects (it stays, locked, like any other).
        store.put(&format!("{}/audit/.check/{}.json", config.prefix, ulid::Ulid::generate()), serde_json::to_vec(&json!({ "hex": self.name, "at": crate::clock::now_ms() }))?).await.context("writing a test object")?;
        self.audit_archive.status.lock().unwrap().object_lock = Some(summary.clone());
        Ok(summary)
    }

    /// Set the archive (the hosting service, at setup): the bucket is checked with the given
    /// credentials first (Object Lock, a test write), and saved only if it passes. `none`
    /// turns the archive off. On the Overseer.
    pub async fn set_audit_archive(&self, actor: &str, settings: &ArchiveSettings) -> Result<String> {
        let mut changes = serde_json::Map::new();
        if settings.provider == "none" {
            changes.insert("security.audit_archive.provider".into(), json!("none"));
            self.update_lattice_config(actor, crate::lattice_config::ConfigChange { changes, comment: Some("Audit archive off (hosting setup)".into()), base_version: None }).await?;
            return Ok("off".into());
        }
        if !PROVIDERS.contains(&settings.provider.as_str()) {
            bail!("provider must be one of: none, {}", PROVIDERS.join(", "));
        }
        let region = if settings.region.trim().is_empty() { "us-east-1".to_string() } else { settings.region.trim().to_string() };
        let prefix = if settings.prefix.trim().is_empty() { self.config.network.lattice_name.clone() } else { settings.prefix.trim().trim_matches('/').to_string() };
        let store = ObjectStore::new(StoreConfig {
            endpoint: settings.endpoint.trim().to_string(),
            bucket: settings.bucket.trim().to_string(),
            region: region.clone(),
            access_key_id: settings.access_key_id.trim().to_string(),
            secret_access_key: settings.secret_access_key.trim().to_string(),
        })?;
        let summary = check_bucket(&store, self.archive_min_days()).await?;
        store.put(&format!("{}/audit/.check/{}.json", prefix, ulid::Ulid::generate()), serde_json::to_vec(&json!({ "hex": self.name, "at": crate::clock::now_ms() }))?).await.context("writing a test object")?;
        for (key, value) in [
            ("provider", settings.provider.clone()),
            ("endpoint", settings.endpoint.trim().to_string()),
            ("bucket", settings.bucket.trim().to_string()),
            ("region", region),
            ("prefix", if settings.prefix.trim().is_empty() { String::new() } else { prefix }),
            ("access_key_id", settings.access_key_id.trim().to_string()),
            ("secret_access_key", settings.secret_access_key.trim().to_string()),
        ] {
            changes.insert(format!("security.audit_archive.{}", key), json!(value));
        }
        self.update_lattice_config(actor, crate::lattice_config::ConfigChange { changes, comment: Some("Audit archive (hosting setup)".into()), base_version: None }).await?;
        self.audit_archive.status.lock().unwrap().object_lock = Some(summary.clone());
        Ok(summary)
    }

    /// One shipping pass, on the hex that stores events. Errors are kept for the status
    /// and alerted after 10 minutes; the next pass tries again.
    pub async fn ship_audit_archive(&self) {
        let Some(config) = self.audit_archive_config() else { return };
        if !self.is_writable() {
            return;
        }
        let _pass = self.audit_archive.pass.lock().await;
        let result = self.ship_audit_pass(&config).await;
        let now = crate::clock::now_ms();
        let (alert, recovered) = {
            let mut status = self.audit_archive.status.lock().unwrap();
            match &result {
                Ok(()) => {
                    let recovered = status.alerted;
                    status.last_shipped = Some(now);
                    status.last_error = None;
                    status.failing_since = None;
                    status.alerted = false;
                    (None, recovered)
                }
                Err(e) => {
                    let message = format!("{:#}", e);
                    let since = *status.failing_since.get_or_insert(now);
                    status.last_error = Some(message.clone());
                    let alert = (now - since >= ALERT_AFTER_MS && !status.alerted).then_some((since, message));
                    if alert.is_some() {
                        status.alerted = true;
                    }
                    (alert, false)
                }
            }
        };
        if let Err(e) = &result {
            tracing::warn!("⚠️ Shipping the audit archive failed: {:#}", e);
        }
        if let Some((since, message)) = alert {
            self.audit("system", "audit.archive_failing", &self.name, json!({ "since": since, "error": message })).await;
            let alert = crate::alerts::Alert::audit_archive_failing(self, since, &message);
            let (_, emailed) = tokio::join!(self.send_alert(&alert, None), self.email_administrators(&alert.title, &alert.text));
            if let Err(e) = emailed {
                tracing::warn!("⚠️ Couldn't email administrators about the audit archive: {:#}", e);
            }
        }
        if recovered {
            self.audit("system", "audit.archive_recovered", &self.name, json!({})).await;
        }
    }

    async fn ship_audit_pass(&self, config: &ArchiveConfig) -> Result<()> {
        let store = ObjectStore::new(config.store.clone())?;
        let path = self.config.storage_dir().join(STATE_FILE);
        let mut state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<ShipState>(&self.keys.decrypt_any(&bytes, STATE_AAD)?)?,
            Err(_) => ShipState::default(),
        };
        if state.destination != config.destination() {
            state = ShipState { destination: config.destination(), ..Default::default() };
        }
        if !state.checked {
            let summary = check_bucket(&store, self.archive_min_days()).await?;
            self.audit_archive.status.lock().unwrap().object_lock = Some(summary);
            state.checked = true;
            self.save_archive_state(&path, &state)?;
        }
        // New chained events, by chain, in order.
        let mut chains: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for doc in self.audit_documents().await? {
            let (Some(chain), Some(seq)) = (doc.get("chain").and_then(Value::as_str), doc.get("seq").and_then(Value::as_u64)) else { continue };
            if seq > state.chains.get(chain).copied().unwrap_or(0) {
                chains.entry(chain.to_string()).or_default().push(doc);
            }
        }
        for (chain, mut events) in chains {
            events.sort_by_key(|e| e["seq"].as_u64().unwrap_or(0));
            for batch in events.chunks(BATCH) {
                let (first, last) = (batch[0]["seq"].as_u64().unwrap_or(0), batch[batch.len() - 1]["seq"].as_u64().unwrap_or(0));
                let base = format!("{}/audit/{}", config.prefix, chain);
                let sealed = self.keys.encrypt(&serde_json::to_vec(batch)?, ARCHIVE_AAD)?;
                store.put(&format!("{}/{:012}-{:012}.hxe", base, first, last), sealed).await?;
                let head = &batch[batch.len() - 1];
                let mut checkpoint = json!({
                    "lattice": self.config.network.lattice_name,
                    "hex": self.name,
                    "chain": chain,
                    "seq": last,
                    "hash": head["hash"],
                    "time": head["time"],
                    "shipped_at": crate::clock::now_ms(),
                });
                let key = format!("{}/checkpoints/{:012}.json", base, last);
                checkpoint["signature"] = json!(self.lattice_keys.sign_request("PUT", &key, &crate::audit_chain::canonical(&checkpoint)));
                store.put(&key, serde_json::to_vec_pretty(&checkpoint)?).await?;
                state.chains.insert(chain.clone(), last);
                self.save_archive_state(&path, &state)?;
            }
        }
        Ok(())
    }

    fn save_archive_state(&self, path: &std::path::Path, state: &ShipState) -> Result<()> {
        let sealed = self.keys.encrypt(&serde_json::to_vec(state)?, STATE_AAD)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, sealed)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Check the trail against the archive, read with `access_key_id` and `secret` (read-only
    /// credentials an administrator gives now; they aren't kept).
    pub async fn verify_against_archive(&self, access_key_id: &str, secret: &str) -> Result<ArchiveReport> {
        let mut config = self.audit_archive_config().ok_or_else(|| anyhow!("the audit archive isn't configured"))?;
        config.store.access_key_id = access_key_id.to_string();
        config.store.secret_access_key = secret.to_string();
        let store = ObjectStore::new(config.store)?;
        let mut archived: Vec<Value> = Vec::new();
        for object in store.list(&format!("{}/audit/", config.prefix)).await? {
            if !object.key.ends_with(".hxe") || object.key.contains("/checkpoints/") {
                continue;
            }
            let bytes = store.get(&object.key).await?.ok_or_else(|| anyhow!("{} vanished", object.key))?;
            let plain = self.keys.decrypt_any(&bytes, ARCHIVE_AAD).with_context(|| format!("{} can't be read with this lattice's storage key", object.key))?;
            archived.extend(serde_json::from_slice::<Vec<Value>>(&plain)?);
        }
        let local = self.audit_documents().await?;
        Ok(compare_with_archive(&archived, &local, self.live().audit_retention_days, crate::clock::now_ms()))
    }
}

/// Compare archived events with the trail: each must be there unchanged, or have expired.
pub fn compare_with_archive(archived: &[Value], local: &[Value], retention_days: u64, now: i64) -> ArchiveReport {
    let mut by_position: BTreeMap<(String, u64), String> = BTreeMap::new();
    for doc in local {
        if let (Some(chain), Some(seq)) = (doc.get("chain").and_then(Value::as_str), doc.get("seq").and_then(Value::as_u64)) {
            by_position.insert((chain.to_string(), seq), event_hash(doc));
        }
    }
    let mut report = ArchiveReport { checked_at: now, ..Default::default() };
    let mut seen = std::collections::HashSet::new();
    for event in archived {
        let (Some(chain), Some(seq)) = (event.get("chain").and_then(Value::as_str), event.get("seq").and_then(Value::as_u64)) else { continue };
        if !seen.insert((chain.to_string(), seq)) {
            continue; // shipped twice (after a failover): once is enough
        }
        report.archived += 1;
        let problem = |kind: &str, detail: &str| Problem { kind: kind.into(), chain: chain.into(), seq, detail: detail.into() };
        match by_position.get(&(chain.to_string(), seq)) {
            Some(hash) if *hash == event_hash(event) => report.matched += 1,
            Some(_) => report.problems.push(problem("changed", "the event in the trail differs from the archived copy")),
            None => {
                // Expired: retention days after its time (a day's slack for the expiry scan).
                let time = event.get("time").and_then(Value::as_i64).unwrap_or(0);
                let expired = retention_days > 0 && now > time + (retention_days as i64 + 1) * 86_400_000;
                if expired {
                    report.expired += 1;
                } else {
                    report.problems.push(problem("removed", "the archived event isn't in the trail, and it hasn't expired"));
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_shows_removed_and_changed_events() {
        let event = |seq: u64, time: i64, actor: &str| {
            let mut e = json!({ "time": time, "actor": actor, "action": "auth.login", "chain": "A", "seq": seq });
            e["hash"] = json!(event_hash(&e));
            e
        };
        let day = 86_400_000;
        let now = 100 * day;
        let archived = vec![event(1, now - 60 * day, "a"), event(2, now - day, "b"), event(3, now - day, "c"), event(4, now - day, "d")];
        // 1 expired (30-day retention), 2 kept, 3 removed, 4 changed.
        let local = vec![archived[1].clone(), event(4, now - day, "someone else")];
        let report = compare_with_archive(&archived, &local, 30, now);
        assert_eq!((report.archived, report.matched, report.expired), (4, 1, 1));
        let kinds: Vec<(&str, u64)> = report.problems.iter().map(|p| (p.kind.as_str(), p.seq)).collect();
        assert_eq!(kinds, vec![("removed", 3), ("changed", 4)]);
        // Kept forever: an old event that's gone was removed.
        assert_eq!(compare_with_archive(&archived[..1], &[], 0, now).problems[0].kind, "removed");
    }
}
