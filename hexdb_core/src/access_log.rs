// HexDB Core Access log: who signed in, from where, with what
//
// One entry per sign-in (succeeded or failed), and per first request of the day from a new
// address with a session, an API key or an OAuth token. Each holds the client's address,
// where it is (see `crate::geoip`), the browser as the request describes it (User-Agent,
// client hints, languages, origin) and, from the admin UI's sign-in, the time zone, screen
// and languages. No fingerprinting.
//
// Entries are documents in `_access`, kept `security.access_log_days` (30; 7 to 90), and
// written like the audit trail: on the Overseer (on a split lattice each hex keeps its
// own), with a replica passing its entries on. They're personal data: the manual says what
// is kept and for how long.

use crate::engine::{DocumentQuery, HexDBEngine};
use crate::filter::{Filter, SortKey};
use crate::geoip::Location;
use crate::index::{IndexDef, IndexKind};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use ulid::Ulid;

/// System tessellation holding the access log.
pub const ACCESS_TESSELLATION: &str = "_access";

/// One access.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccessEntry {
    pub time: i64,
    pub login: String,
    /// `password`, `session`, `api_key` or `oauth`.
    pub auth: String,
    /// The API key's name, for `api_key`: a login may have several, for different programs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// The API key's ID, for `api_key`: names needn't be unique.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key_id: String,
    /// `ok` or `failed`.
    pub outcome: String,
    /// `sign_in`, or `new_address` (a credential's first request of the day from an address).
    pub reason: String,
    /// Why a sign-in failed, when it did.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub browser: String,
    #[serde(default)]
    pub browser_version: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub os_version: String,
    /// `desktop`, `mobile`, `tablet`, `bot` or `program` (curl, a client library).
    #[serde(default)]
    pub device: String,
    /// Client hints the browser sent (`sec-ch-ua`, `sec-ch-ua-platform`, ...).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub hints: Map<String, Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub accept_language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub referer: String,
    /// From the admin UI's sign-in: time zone, screen, pixel ratio, languages, cookies.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub client: Value,
    #[serde(default)]
    pub hex: String,
}

/// `text` on one line, with nothing that hides or reorders it: control characters, line
/// separators and bidirectional marks become spaces. For text people choose (logins, API key
/// names) where a line of its own would pass for HexDB's, as in an email or a log.
pub fn one_line(text: &str) -> String {
    let hides = |c: char| c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}');
    text.chars().map(|c| if hides(c) { ' ' } else { c }).collect()
}

/// `one_line` for every string in `value`.
pub(crate) fn one_line_values(value: &mut Value) {
    match value {
        Value::String(s) => *s = one_line(s),
        Value::Array(items) => items.iter_mut().for_each(one_line_values),
        Value::Object(fields) => fields.values_mut().for_each(one_line_values),
        _ => {}
    }
}

/// A User-Agent, read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Agent {
    pub browser: String,
    pub browser_version: String,
    pub os: String,
    pub os_version: String,
    pub device: String,
}

/// What a User-Agent says, from the common shapes (browsers, bots, HTTP libraries).
pub fn parse_user_agent(ua: &str) -> Agent {
    let lower = ua.to_ascii_lowercase();
    let version_after = |token: &str| -> String {
        ua.find(token).map(|i| ua[i + token.len()..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect()).unwrap_or_default()
    };
    let mut agent = Agent::default();
    // Programs first: they don't say "Mozilla".
    for (token, name) in [
        ("curl/", "curl"),
        ("Wget/", "Wget"),
        ("python-requests/", "Python requests"),
        ("python-httpx/", "Python httpx"),
        ("aiohttp/", "Python aiohttp"),
        ("Go-http-client/", "Go"),
        ("okhttp/", "OkHttp"),
        ("PostmanRuntime/", "Postman"),
        ("insomnia/", "Insomnia"),
        ("axios/", "axios"),
        ("node-fetch", "node-fetch"),
        ("undici", "Node.js"),
        ("Java/", "Java"),
        ("reqwest", "reqwest"),
    ] {
        if lower.contains(&token.to_ascii_lowercase()) {
            agent.browser = name.into();
            agent.browser_version = version_after(token);
            agent.device = "program".into();
            return agent;
        }
    }
    if ["bot", "crawler", "spider", "slurp"].iter().any(|b| lower.contains(b)) {
        agent.browser = ua.split(['/', ' ', ';']).find(|p| p.to_ascii_lowercase().contains("bot")).unwrap_or("bot").to_string();
        agent.device = "bot".into();
        return agent;
    }
    // Browsers, most specific first (Edge and Opera say Chrome too; Chrome says Safari).
    for (token, name) in [("Edg/", "Edge"), ("OPR/", "Opera"), ("SamsungBrowser/", "Samsung Internet"), ("Firefox/", "Firefox"), ("FxiOS/", "Firefox"), ("CriOS/", "Chrome"), ("Chrome/", "Chrome"), ("Version/", "Safari")] {
        if ua.contains(token) {
            agent.browser = name.into();
            agent.browser_version = version_after(token);
            break;
        }
    }
    let (os, version) = if lower.contains("windows nt") {
        ("Windows", version_after("Windows NT "))
    } else if lower.contains("iphone") || lower.contains("ipad") {
        ("iOS", version_after("OS ").replace('_', "."))
    } else if lower.contains("android") {
        ("Android", version_after("Android "))
    } else if lower.contains("cros") {
        ("ChromeOS", String::new())
    } else if lower.contains("mac os x") {
        ("macOS", version_after("Mac OS X ").replace('_', "."))
    } else if lower.contains("linux") {
        ("Linux", String::new())
    } else {
        ("", String::new())
    };
    agent.os = os.into();
    agent.os_version = version;
    // Anything else that doesn't claim to be a browser is a program, by the name it gives
    // ("backup-job/2.1 (nightly)", "node").
    if agent.browser.is_empty() && agent.os.is_empty() && !lower.starts_with("mozilla/") {
        let product = ua.split_whitespace().next().unwrap_or_default();
        let (name, version) = product.split_once('/').unwrap_or((product, ""));
        agent.browser = name.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.+".contains(*c)).take(40).collect();
        if !agent.browser.is_empty() {
            agent.browser_version = version.chars().take_while(|c| c.is_ascii_digit() || *c == '.').take(20).collect();
            agent.device = "program".into();
        }
        return agent;
    }
    agent.device = if lower.contains("ipad") || lower.contains("tablet") || (lower.contains("android") && !lower.contains("mobile")) {
        "tablet"
    } else if lower.contains("mobi") || lower.contains("iphone") {
        "mobile"
    } else if agent.browser.is_empty() && agent.os.is_empty() {
        ""
    } else {
        "desktop"
    }
    .into();
    agent
}

/// Filters for reading the access log.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessQuery {
    pub login: Option<String>,
    pub outcome: Option<String>,
    pub country: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Default)]
pub struct Runtime {
    /// (login, address, day) already logged today, so a credential's requests from a known
    /// address aren't each an entry.
    seen: Mutex<(i64, HashSet<(String, String)>)>,
}

fn time_index() -> IndexDef {
    IndexDef { name: "time".into(), kind: IndexKind::Field, fields: vec!["time".into()], unique: false, analyzer: None, ..Default::default() }
}

impl HexDBEngine {
    /// True the first time today `login` makes a request from `ip` on this hex.
    pub fn first_from_address_today(&self, login: &str, ip: &str) -> bool {
        let day = crate::clock::now_ms() / 86_400_000;
        let mut seen = self.access_log.seen.lock().unwrap();
        if seen.0 != day {
            *seen = (day, HashSet::new());
        }
        seen.1.insert((login.to_string(), ip.to_string()))
    }

    /// Record an access: located here, stored on the Overseer (a replica passes it on).
    pub async fn record_access(&self, mut entry: AccessEntry) {
        entry.hex = self.name.clone();
        if entry.time == 0 {
            entry.time = crate::clock::now_ms();
        }
        if entry.location.is_none() {
            entry.location = self.geoip.lookup(&entry.ip);
        }
        if self.is_writable() {
            if let Err(e) = self.store_access(&entry).await {
                tracing::warn!("⚠️ Couldn't store an access log entry: {:#}", e);
            }
            return;
        }
        let forwarded = match serde_json::to_value(&entry) {
            Ok(body) => tokio::time::timeout(std::time::Duration::from_secs(2), crate::replication::post_to_overseer(self, "/lattice/access", &body))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out"))),
            Err(e) => Err(e.into()),
        };
        if let Err(e) = forwarded {
            tracing::warn!("⚠️ Couldn't pass an access log entry on to the Overseer: {:#}", e);
        }
    }

    /// Store an entry (the Overseer, or one a replica passed on).
    pub async fn store_access(&self, entry: &AccessEntry) -> Result<()> {
        let days = self.live().access_log_days.clamp(7, 90) as i64;
        let first = !self.tessellation_exists(ACCESS_TESSELLATION);
        self.put_system_document(ACCESS_TESSELLATION, Ulid::generate(), serde_json::to_value(entry)?, Some(entry.time + days * 86_400_000)).await?;
        if first {
            self.ensure_internal_index(ACCESS_TESSELLATION, time_index()).await?;
        }
        Ok(())
    }

    /// Every entry in `from..to`, in the order they were stored, read a page at a time: a day
    /// of a busy service is more than one answer of `access_entries` holds, and what's left out
    /// could be the sign-in that matters. Their text is on one line (see `one_line`).
    pub(crate) async fn each_access(&self, from: i64, to: i64, mut each: impl FnMut(Value) + Send) -> Result<()> {
        if !self.tessellation_exists(ACCESS_TESSELLATION) {
            return Ok(());
        }
        let filter = Filter::parse(&json!({ "time": { "$gte": from, "$lt": to } }))?;
        let mut after = None;
        loop {
            let query = DocumentQuery { filter: filter.clone(), sort: Vec::new(), offset: 0, limit: 1000, after, with_total: false };
            let page = self.query_documents(ACCESS_TESSELLATION, &query).await?;
            for doc in &page.documents {
                let mut entry = doc.data_json();
                one_line_values(&mut entry);
                each(entry);
            }
            after = page.next;
            if after.is_none() {
                return Ok(());
            }
        }
    }

    /// Entries matching `query`, newest first, and how many match in all.
    pub async fn access_entries(&self, query: &AccessQuery) -> Result<(Vec<Value>, usize)> {
        if !self.tessellation_exists(ACCESS_TESSELLATION) {
            return Ok((Vec::new(), 0));
        }
        let mut conditions = Map::new();
        for (key, value) in [("login", &query.login), ("outcome", &query.outcome), ("location.country", &query.country)] {
            if let Some(v) = value.as_deref().filter(|s| !s.is_empty()) {
                conditions.insert(key.into(), json!(v));
            }
        }
        let mut time = Map::new();
        if let Some(since) = query.since {
            time.insert("$gte".into(), json!(since));
        }
        if let Some(until) = query.until {
            time.insert("$lt".into(), json!(until));
        }
        if !time.is_empty() {
            conditions.insert("time".into(), Value::Object(time));
        }
        let page = self
            .query_documents(
                ACCESS_TESSELLATION,
                &DocumentQuery {
                    filter: Filter::parse(&Value::Object(conditions))?,
                    sort: vec![SortKey { field: "time".into(), descending: true }],
                    offset: query.offset.unwrap_or(0),
                    limit: query.limit.unwrap_or(100).clamp(1, 1000),
                    after: None,
                    with_total: true,
                },
            )
            .await?;
        Ok((page.documents.iter().map(|d| d.data_json()).collect(), page.total.unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agents_are_read() {
        let cases = [
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.2903.70", ("Edge", "131.0.2903.70", "Windows", "desktop")),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15", ("Safari", "18.1", "macOS", "desktop")),
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1", ("Safari", "18.1", "iOS", "mobile")),
            ("Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0", ("Firefox", "133.0", "Linux", "desktop")),
            ("Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36", ("Chrome", "131.0.0.0", "Android", "mobile")),
            ("curl/8.5.0", ("curl", "8.5.0", "", "program")),
            ("python-requests/2.32.3", ("Python requests", "2.32.3", "", "program")),
            ("node", ("node", "", "", "program")),
            ("Python-urllib/3.14", ("Python-urllib", "3.14", "", "program")),
            ("hexdb-website/1.0 (playground upkeep)", ("hexdb-website", "1.0", "", "program")),
            ("<b>job</b>/2 x", ("bjob", "", "", "program")),
            ("Mozilla/5.0", ("", "", "", "")),
            ("Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)", ("Googlebot", "", "", "bot")),
        ];
        for (ua, (browser, version, os, device)) in cases {
            let a = parse_user_agent(ua);
            assert_eq!((a.browser.as_str(), a.browser_version.as_str(), a.os.as_str(), a.device.as_str()), (browser, version, os, device), "{}", ua);
        }
        assert_eq!(parse_user_agent("").device, "");
    }

    #[tokio::test]
    async fn entries_are_stored_located_and_found() {
        let (engine, _dir) = crate::engine::test_engine().await;
        assert!(engine.first_from_address_today("alice", "10.0.0.1"));
        assert!(!engine.first_from_address_today("alice", "10.0.0.1"));
        engine.record_access(AccessEntry { login: "alice".into(), auth: "password".into(), outcome: "ok".into(), reason: "sign_in".into(), ip: "10.0.0.1".into(), ..Default::default() }).await;
        engine.record_access(AccessEntry { login: "bob".into(), auth: "password".into(), outcome: "failed".into(), reason: "sign_in".into(), ip: "10.0.0.2".into(), ..Default::default() }).await;
        let (all, total) = engine.access_entries(&AccessQuery::default()).await.unwrap();
        assert_eq!((all.len(), total), (2, 2));
        assert_eq!(all[0]["location"]["country"], "local");
        let (failed, _) = engine.access_entries(&AccessQuery { outcome: Some("failed".into()), ..Default::default() }).await.unwrap();
        assert_eq!(failed[0]["login"], "bob");
    }
}
