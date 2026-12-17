// HexDB Core Integrations: HubSpot's CRM API, for contact imports
//
// The importer (see `imports.rs`) reads contacts three ways, all on the pinned CRM v3
// API (`API_VERSION`):
//
//   backfill and reconciliation   GET  /crm/v3/objects/contacts?limit&after&properties
//   archived contacts             the same, with archived=true
//   live changes                  POST /crm/v3/objects/contacts/search, by
//                                 lastmodifieddate (>= the watermark), oldest first
//
// The credential is a private app's (or service key's) access token with only the
// crm.objects.contacts.read scope, sent as a bearer token. It's never logged, and
// errors carry codes, never HubSpot's response bodies.
//
// Each request goes through the outgoing-webhook checks (`crate::egress`): the API's
// addresses must be public unless `integrations.private_networks` is set, the
// connection is pinned to the checked address, and redirects aren't followed.

use crate::config::IntegrationsConfig;
use crate::lattice_config::Secret;
use reqwest::Url;
use serde_json::{json, Map, Value};
use std::time::Duration;

/// The CRM API version every request uses. A new version is a deliberate change, tested
/// against its fixtures.
pub const API_VERSION: &str = "v3";
/// Contacts per page (HubSpot's maximum for both list and search).
pub const PAGE: usize = 100;
/// Search returns at most this many results for one query, however it's paged.
pub const SEARCH_LIMIT: usize = 10_000;
/// Properties always read: when a contact last changed, and what was merged into it.
pub const MODIFIED: &str = "lastmodifieddate";
pub const MERGED: &str = "hs_merged_object_ids";
const TIMEOUT: Duration = Duration::from_secs(30);
/// Largest response read; a page of 100 contacts is far smaller.
const MAX_BODY: usize = 16 * 1024 * 1024;

/// One contact as HubSpot returned it.
#[derive(Debug, Clone)]
pub struct Contact {
    pub id: String,
    /// When it last changed, in epoch milliseconds.
    pub modified: i64,
    pub properties: Map<String, Value>,
    pub archived: bool,
    pub archived_at: Option<i64>,
    /// Contacts merged into this one, which HubSpot no longer returns themselves.
    pub merged: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Page {
    pub contacts: Vec<Contact>,
    /// The cursor for the next page; none on the last.
    pub next: Option<String>,
}

/// Why a request didn't give a page. Each is shown by its code; none says more.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// 429: wait this long.
    Throttled(u64),
    /// HubSpot or the network failed; try again later.
    Unavailable(&'static str),
    /// 401: the token is wrong, revoked or expired.
    CredentialRejected,
    /// 403: the token lacks crm.objects.contacts.read.
    MissingScope,
    /// The API address isn't allowed.
    Blocked,
    /// HubSpot answered with something that isn't a page.
    InvalidResponse,
    /// Another 4xx: the request itself is wrong (an unknown property, for example).
    Rejected(u16),
}

impl Failure {
    pub fn code(&self) -> String {
        match self {
            Failure::Throttled(_) => "throttled".into(),
            Failure::Unavailable(code) => (*code).into(),
            Failure::CredentialRejected => "credential_rejected".into(),
            Failure::MissingScope => "missing_scope".into(),
            Failure::Blocked => "destination_blocked".into(),
            Failure::InvalidResponse => "invalid_response".into(),
            Failure::Rejected(status) => status.to_string(),
        }
    }

    /// What an operator should do, for the import's status.
    pub fn recovery(code: &str) -> Option<&'static str> {
        Some(match code {
            "credential_rejected" => "HubSpot refused the token (wrong, revoked or expired). Rotate the connection's credential; the import resumes where it stopped.",
            "missing_scope" => "The token can't read contacts. Give the private app the crm.objects.contacts.read scope, then rotate the credential if it changed.",
            "destination_blocked" => "The HubSpot API address isn't allowed (integrations.hubspot_api, integrations.private_networks).",
            "throttled" => "HubSpot is rate limiting this account; the import resumes when it allows.",
            "timeout" | "network_error" | "unavailable" => "HubSpot couldn't be reached; the import retries at its next run.",
            "invalid_response" => "HubSpot's answer wasn't a page of contacts; the import retries at its next run.",
            "too_many_equal_timestamps" => "More than 10,000 contacts changed in the same millisecond, beyond what HubSpot's search can page. A reconciliation reads them all; run one now.",
            "400" => "HubSpot refused the request, often for a property that doesn't exist. Check the import's fields.",
            _ => return None,
        })
    }
}

pub struct HubSpot<'a> {
    base: Url,
    token: &'a Secret,
    private_networks: bool,
}

/// An RFC 3339 time as epoch milliseconds.
fn millis(value: Option<&Value>) -> Option<i64> {
    value?.as_str()?.parse::<jiff::Timestamp>().ok().map(|t| t.as_millisecond())
}

fn contact(value: &Value) -> Option<Contact> {
    let id = value.get("id")?.as_str()?.to_string();
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let properties = value.get("properties")?.as_object()?.clone();
    let modified = millis(value.get("updatedAt"))
        .or_else(|| millis(properties.get(MODIFIED)))
        .or_else(|| properties.get(MODIFIED)?.as_str()?.parse::<i64>().ok())?;
    let merged = properties
        .get(MERGED)
        .and_then(Value::as_str)
        .map(|ids| ids.split(';').map(str::trim).filter(|s| !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_alphanumeric())).map(str::to_string).collect())
        .unwrap_or_default();
    Some(Contact { id, modified, properties, archived: value.get("archived").and_then(Value::as_bool).unwrap_or(false), archived_at: millis(value.get("archivedAt")), merged })
}

fn page(body: &Value) -> Result<Page, Failure> {
    let results = body.get("results").and_then(Value::as_array).ok_or(Failure::InvalidResponse)?;
    let contacts = results.iter().map(contact).collect::<Option<Vec<_>>>().ok_or(Failure::InvalidResponse)?;
    let next = body.pointer("/paging/next/after").and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())));
    if next.as_ref().is_some_and(|n| n.is_empty() || n.len() > 256) {
        return Err(Failure::InvalidResponse);
    }
    Ok(Page { contacts, next })
}

impl<'a> HubSpot<'a> {
    /// A client for the configured API. The address is checked again on every request.
    pub fn new(config: &IntegrationsConfig, token: &'a Secret) -> Result<Self, Failure> {
        let base = check_api(&config.hubspot_api, config.private_networks).ok_or(Failure::Blocked)?;
        Ok(HubSpot { base, token, private_networks: config.private_networks })
    }

    fn properties(fields: &[String]) -> Vec<String> {
        let mut out: Vec<String> = fields.to_vec();
        for always in [MODIFIED, MERGED] {
            if !out.iter().any(|p| p == always) {
                out.push(always.into());
            }
        }
        out
    }

    /// A page of contacts in HubSpot's order (archived ones with `archived`).
    pub async fn list(&self, fields: &[String], archived: bool, after: Option<&str>, limit: usize) -> Result<Page, Failure> {
        let mut url = self.base.join(&format!("crm/{API_VERSION}/objects/contacts")).map_err(|_| Failure::Blocked)?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", &limit.clamp(1, PAGE).to_string());
            query.append_pair("properties", &Self::properties(fields).join(","));
            query.append_pair("archived", if archived { "true" } else { "false" });
            if let Some(after) = after {
                query.append_pair("after", after);
            }
        }
        self.send(url, None).await
    }

    /// Contacts changed at or after `since` (epoch ms), oldest first.
    pub async fn changed_since(&self, fields: &[String], since: i64, after: Option<&str>) -> Result<Page, Failure> {
        let url = self.base.join(&format!("crm/{API_VERSION}/objects/contacts/search")).map_err(|_| Failure::Blocked)?;
        let mut body = json!({
            "filterGroups": [{ "filters": [{ "propertyName": MODIFIED, "operator": "GTE", "value": since.max(0).to_string() }] }],
            "sorts": [{ "propertyName": MODIFIED, "direction": "ASCENDING" }],
            "properties": Self::properties(fields),
            "limit": PAGE,
        });
        if let Some(after) = after {
            body["after"] = json!(after);
        }
        self.send(url, Some(body)).await
    }

    async fn send(&self, url: Url, body: Option<Value>) -> Result<Page, Failure> {
        let (host, addrs) = match crate::egress::check(&url, self.private_networks, "integrations.private_networks").await {
            Ok(checked) => checked,
            Err(_) if crate::egress::resolve(&url).await.is_err() => return Err(Failure::Unavailable("network_error")),
            Err(_) => return Err(Failure::Blocked),
        };
        let client = crate::egress::pinned_client(&host, addrs[0], TIMEOUT).map_err(|_| Failure::Unavailable("network_error"))?;
        let request = match body {
            Some(body) => client.post(url).json(&body),
            None => client.get(url),
        };
        let response = match request.bearer_auth(self.token.expose()).header("accept", "application/json").send().await {
            Ok(response) => response,
            Err(e) if e.is_timeout() => return Err(Failure::Unavailable("timeout")),
            Err(_) => return Err(Failure::Unavailable("network_error")),
        };
        let status = response.status().as_u16();
        let retry_after = response.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
        match status {
            200 => {}
            401 => return Err(Failure::CredentialRejected),
            403 => return Err(Failure::MissingScope),
            429 => return Err(Failure::Throttled(retry_after.map_or(10_000, |s| s.saturating_mul(1000)).min(3_600_000))),
            500..=599 => return Err(Failure::Unavailable("unavailable")),
            other => return Err(Failure::Rejected(other)),
        }
        if response.content_length().is_some_and(|n| n as usize > MAX_BODY) {
            return Err(Failure::InvalidResponse);
        }
        let bytes = response.bytes().await.map_err(|_| Failure::Unavailable("network_error"))?;
        if bytes.len() > MAX_BODY {
            return Err(Failure::InvalidResponse);
        }
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidResponse)?;
        page(&body)
    }
}

/// The API base URL, if it may be used: https (or http with private networks allowed),
/// no credentials, no query, and not a cloud metadata service.
pub fn check_api(url: &str, private_networks: bool) -> Option<Url> {
    let mut parsed = Url::parse(url.trim()).ok()?;
    let scheme_ok = parsed.scheme() == "https" || (private_networks && parsed.scheme() == "http");
    if !scheme_ok || !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.host_str().is_none() || crate::lattice_config::is_metadata_host(url) {
        return None;
    }
    if !parsed.path().ends_with('/') {
        let path = format!("{}/", parsed.path());
        parsed.set_path(&path);
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_read_strictly() {
        let body = json!({
            "results": [
                { "id": "101", "properties": { "email": "a@x", "hs_merged_object_ids": "7;8", "lastmodifieddate": "2026-12-01T10:00:00.000Z" }, "updatedAt": "2026-12-01T10:00:00.000Z", "archived": false },
                { "id": "102", "properties": { "lastmodifieddate": "1764583200000" }, "archived": true, "archivedAt": "2026-12-02T00:00:00Z" },
            ],
            "paging": { "next": { "after": "102" } },
        });
        let page = page(&body).unwrap();
        assert_eq!(page.next.as_deref(), Some("102"));
        assert_eq!(page.contacts[0].merged, vec!["7", "8"]);
        assert_eq!(page.contacts[0].modified, "2026-12-01T10:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond());
        assert_eq!(page.contacts[1].modified, 1_764_583_200_000);
        assert!(page.contacts[1].archived && page.contacts[1].archived_at.is_some());
        // A contact without an ID or a time, or an ID that isn't HubSpot's, spoils the page.
        for bad in [json!({ "properties": {} }), json!({ "id": "1", "properties": {} }), json!({ "id": "../1", "properties": { "lastmodifieddate": "1" } })] {
            assert_eq!(super::page(&json!({ "results": [bad] })).unwrap_err(), Failure::InvalidResponse);
        }
        assert_eq!(super::page(&json!({ "status": "error" })).unwrap_err(), Failure::InvalidResponse);
    }

    #[test]
    fn only_a_safe_api_address_is_used() {
        assert_eq!(check_api("https://api.hubapi.com", false).unwrap().as_str(), "https://api.hubapi.com/");
        for bad in ["http://api.hubapi.com", "https://u:p@api.hubapi.com", "https://api.hubapi.com/?x=1", "http://169.254.169.254/", "not a url"] {
            assert!(check_api(bad, false).is_none(), "{bad}");
        }
        assert!(check_api("http://127.0.0.1:9", true).is_some());
    }
}
