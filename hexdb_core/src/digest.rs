// HexDB Core Daily digest: an email to administrators of what happened in the last day
//
// With `security.digest.enabled`, once a day at `security.digest.hour` (UTC) the Overseer
// emails `security.digest.recipients` (empty: the security review's recipients, every
// administrator with an email address) a plain-text summary of the last 24 hours, from the
// audit trail, the access log and the query statistics:
//
//   - sign-ins by login: successes, failures, addresses, places, networks, browsers, and
//     countries or networks new since the week before;
//   - failed sign-ins by address, lockouts, password and MFA changes;
//   - administrative changes (users, roles, keys, configuration, settings, tessellations,
//     indexes, schemas, plugins, functions, triggers, the blocklist);
//   - deletes and purges by user;
//   - reads: the tessellations queried, and their slowest query shapes;
//   - the audit trail's integrity and the archive, and the latest security review.
//
// It's audited as `security.digest`, which also marks the day as sent. It needs outbound
// email (`email.smtp_url`, `email.from`).

use crate::audit::{AuditEvent, AuditQuery};
use crate::engine::HexDBEngine;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const DAY_MS: i64 = 86_400_000;
/// How often the task checks whether it's time.
pub const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(600);
/// Audit events the digest reads, at most.
const MAX_EVENTS: usize = 5000;

fn iso(ms: i64) -> String {
    crate::clock::from_millis(ms).map(|t| crate::clock::format(t, "%Y-%m-%d %H:%M UTC")).unwrap_or_default()
}

/// True for actions that change who can do what, or how the lattice runs.
fn administrative(action: &str) -> bool {
    ["user.", "role.", "key.", "apikey.", "api_key.", "config.", "settings.", "tessellation.", "index.", "schema.", "plugin.", "function.", "trigger.", "blocklist.", "oauth.", "audit.retention", "audit.archive_set", "queue.", "share."]
        .iter()
        .any(|p| action.starts_with(p))
}

impl HexDBEngine {
    fn digest_hour(&self) -> i64 {
        self.config_value("security.digest.hour").as_i64().unwrap_or(7).clamp(0, 23)
    }

    async fn digest_recipients(&self) -> Result<Vec<String>> {
        let listed: Vec<String> = self.config_value("security.digest.recipients").as_str().unwrap_or_default().split([',', ';', ' ', '\n']).map(str::trim).filter(|s| s.contains('@')).map(String::from).collect();
        if !listed.is_empty() {
            return Ok(listed);
        }
        self.administrator_emails().await
    }

    /// Send the digest if it's on, this hex is the Overseer, it's the hour, and today's
    /// wasn't sent yet. Called every 10 minutes.
    pub async fn digest_if_due(&self) {
        if self.config_value("security.digest.enabled").as_bool() != Some(true) || !self.is_writable() {
            return;
        }
        let now = crate::clock::now_ms();
        let hour = (now % DAY_MS) / 3_600_000;
        if hour != self.digest_hour() {
            return;
        }
        let last = self.audit_events(&AuditQuery { action: Some("security.digest".into()), limit: Some(1), ..Default::default() }).await.ok().and_then(|(e, _)| e.first().map(|e| e.time));
        if last.is_some_and(|t| now - t < 20 * 3_600_000) {
            return;
        }
        if let Err(e) = self.send_digest("schedule").await {
            tracing::warn!("⚠️ Couldn't send the daily digest: {:#}", e);
        }
    }

    /// Build and send the digest for the last 24 hours; returns its text.
    pub async fn send_digest(&self, by: &str) -> Result<String> {
        if !crate::email::configured(self) {
            bail!("Outbound email isn't set up: set email.smtp_url and email.from in the lattice configuration.");
        }
        let to = self.digest_recipients().await?;
        if to.is_empty() {
            bail!("No one to send it to: set security.digest.recipients, or give an administrator an email address.");
        }
        let now = crate::clock::now_ms();
        let text = self.digest_text(now - DAY_MS, now).await?;
        let subject = format!("HexDB '{}': the last 24 hours", self.config.network.lattice_name);
        crate::email::send(self, &to, &subject, &text).await?;
        self.audit(by, "security.digest", &self.name, json!({ "to": to.len() })).await;
        Ok(text)
    }

    /// Audit events in `from..to`, newest first.
    async fn digest_events(&self, from: i64, to: i64) -> Vec<AuditEvent> {
        let mut out = Vec::new();
        while out.len() < MAX_EVENTS {
            let query = AuditQuery { since: Some(from), until: Some(to), limit: Some(1000), offset: Some(out.len()), ..Default::default() };
            match self.audit_events(&query).await {
                Ok((page, _)) if !page.is_empty() => out.extend(page),
                _ => break,
            }
        }
        out
    }

    /// The digest's text for `from..to`.
    pub async fn digest_text(&self, from: i64, to: i64) -> Result<String> {
        let events = self.digest_events(from, to).await;
        let access = self.access_entries(&crate::access_log::AccessQuery { since: Some(from), until: Some(to), limit: Some(1000), ..Default::default() }).await.map(|(e, _)| e).unwrap_or_default();
        let new_places = self.access_summary(from, to).await;
        let integrity = self.integrity_summary(&events, from, to).await;
        Ok(render(&self.config.network.lattice_name, from, to, &events, &access, &new_places, &integrity, &self.digest_reads(from), self.security_reviews(1).await.ok().and_then(|r| r.into_iter().next())))
    }

    /// Tessellations queried since `from`, from the query statistics: (tessellation, shapes
    /// used, queries since the hex started, the slowest shape's average ms).
    fn digest_reads(&self, from: i64) -> Vec<(String, usize, u64, f64)> {
        let mut out = Vec::new();
        for (tess, _) in self.tessellation_details() {
            if self.is_system_tessellation(&tess) {
                continue;
            }
            let shapes: Vec<_> = self.query_stats.shapes(&tess).into_iter().filter(|s| s.last_seen >= from).collect();
            if shapes.is_empty() {
                continue;
            }
            let count: u64 = shapes.iter().map(|s| s.count).sum();
            let slowest = shapes.iter().map(|s| if s.count > 0 { s.millis / s.count as f64 } else { 0.0 }).fold(0.0, f64::max);
            out.push((tess, shapes.len(), count, slowest));
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.2));
        out
    }
}

/// The digest as plain text.
#[allow(clippy::too_many_arguments)]
fn render(lattice: &str, from: i64, to: i64, events: &[AuditEvent], access: &[Value], new_places: &Value, integrity: &Value, reads: &[(String, usize, u64, f64)], review: Option<crate::review::Review>) -> String {
    let mut t = String::new();
    let _ = writeln!(t, "HexDB lattice '{}': {} to {}\n", lattice, iso(from), iso(to));

    // Integrity first: it's what must never be missed.
    let _ = writeln!(t, "AUDIT TRAIL");
    let problems = integrity["chain"]["problem_count"].as_u64().unwrap_or(0);
    if problems > 0 {
        let _ = writeln!(t, "  !! The hash chain has {} problem(s): audit events were removed or changed. Run hexdb audit-verify.", problems);
    } else if integrity["chain"]["error"].is_string() {
        let _ = writeln!(t, "  Couldn't verify the hash chain: {}", integrity["chain"]["error"].as_str().unwrap_or_default());
    } else {
        let _ = writeln!(t, "  Hash chain verified: {} chained events, no problems.", integrity["chain"]["events"]);
    }
    let archive = &integrity["archive"];
    if archive["enabled"] != true {
        let _ = writeln!(t, "  !! No write-once archive: someone who takes over the lattice could erase the trail. Set one up on the Configuration page.");
    } else if archive["status"]["failing_since"].is_i64() {
        let _ = writeln!(t, "  !! The archive hasn't received events since {}: {}", iso(archive["status"]["failing_since"].as_i64().unwrap_or(0)), archive["status"]["last_error"].as_str().unwrap_or_default());
    } else {
        let _ = writeln!(t, "  Archive: {} ({}), last shipped {}.", archive["bucket"].as_str().unwrap_or_default(), archive["provider"].as_str().unwrap_or_default(), archive["status"]["last_shipped"].as_i64().map(iso).unwrap_or_else(|| "not yet".into()));
    }
    for e in integrity["events"].as_array().into_iter().flatten().filter(|e| e["action"] != "audit.chain_started") {
        let _ = writeln!(t, "  {} {} by {}", iso(e["time"].as_i64().unwrap_or(0)), e["action"].as_str().unwrap_or_default(), e["actor"].as_str().unwrap_or_default());
    }
    let silence = integrity["longest_silence"]["hours"].as_f64().unwrap_or(0.0);
    if silence >= 6.0 {
        let _ = writeln!(t, "  Longest stretch without audit events: {:.1} hours, from {}.", silence, iso(integrity["longest_silence"]["from"].as_i64().unwrap_or(0)));
    }

    // Sign-ins by login.
    let _ = writeln!(t, "\nSIGN-INS AND NEW ADDRESSES ({})", access.len());
    let mut by_login: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for e in access {
        by_login.entry(e["login"].as_str().unwrap_or("?").to_string()).or_default().push(e);
    }
    if by_login.is_empty() {
        let _ = writeln!(t, "  None.");
    }
    for (login, entries) in &by_login {
        let ok = entries.iter().filter(|e| e["outcome"] == "ok").count();
        let failed = entries.len() - ok;
        let _ = writeln!(t, "  {}: {} ok, {} failed", login, ok, failed);
        let mut seen = std::collections::BTreeSet::new();
        for e in entries {
            let l = &e["location"];
            let place = if l["country"] == "local" {
                "local network".to_string()
            } else {
                [l["city"].as_str(), l["region"].as_str(), l["country_name"].as_str().or(l["country"].as_str())].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
            };
            let line = format!(
                "    {} from {} ({}{}), {} {} on {}",
                if e["outcome"] == "failed" { "FAILED" } else { "ok" },
                e["ip"].as_str().unwrap_or_default(),
                if place.is_empty() { "unknown place" } else { &place },
                l["org"].as_str().map(|o| format!(", {}", o)).unwrap_or_default(),
                e["browser"].as_str().unwrap_or_default(),
                e["browser_version"].as_str().unwrap_or_default().split('.').next().unwrap_or_default(),
                e["os"].as_str().filter(|s| !s.is_empty()).unwrap_or("unknown OS"),
            );
            if seen.insert(line.clone()) && seen.len() <= 8 {
                let _ = writeln!(t, "{}", line);
            }
        }
        if seen.len() > 8 {
            let _ = writeln!(t, "    and {} more", seen.len() - 8);
        }
    }
    let new_for_login = new_places["new_for_login"].as_array().cloned().unwrap_or_default();
    if !new_for_login.is_empty() {
        let _ = writeln!(t, "  New since the week before:");
        for n in new_for_login.iter().take(20) {
            let what = n["country"].as_str().map(|c| format!("country {}", c)).or_else(|| n["network"].as_str().map(|o| format!("network {}", o))).unwrap_or_default();
            let _ = writeln!(t, "    {} used {} for the first time ({}, {})", n["login"].as_str().unwrap_or_default(), what, n["ip"].as_str().unwrap_or_default(), iso(n["time"].as_i64().unwrap_or(0)));
        }
    }

    // Failures and account security.
    let mut failed_by_ip: BTreeMap<String, usize> = BTreeMap::new();
    for e in events.iter().filter(|e| e.action == "auth.login" && e.outcome != "ok") {
        *failed_by_ip.entry(if e.client.is_empty() { "?".into() } else { e.client.clone() }).or_default() += 1;
    }
    let mut failed: Vec<_> = failed_by_ip.into_iter().collect();
    failed.sort_by_key(|f| std::cmp::Reverse(f.1));
    let account: Vec<&AuditEvent> = events.iter().filter(|e| e.action.contains("lock") || e.action.contains("password") || e.action.contains("mfa")).collect();
    if !failed.is_empty() || !account.is_empty() {
        let _ = writeln!(t, "\nFAILED SIGN-INS AND ACCOUNT CHANGES");
        for (ip, n) in failed.iter().take(10) {
            let _ = writeln!(t, "  {} failed sign-in(s) from {}", n, ip);
        }
        for e in account.iter().take(20) {
            let _ = writeln!(t, "  {} {} {} by {} ({})", iso(e.time), e.action, e.target, e.actor, e.outcome);
        }
    }

    // Administrative changes.
    let admin: Vec<&AuditEvent> = events.iter().filter(|e| administrative(&e.action)).collect();
    let _ = writeln!(t, "\nADMINISTRATIVE CHANGES ({})", admin.len());
    if admin.is_empty() {
        let _ = writeln!(t, "  None.");
    }
    for e in admin.iter().take(50) {
        let _ = writeln!(t, "  {} {} {} by {}{}", iso(e.time), e.action, e.target, e.actor, if e.outcome == "ok" { String::new() } else { format!(" ({})", e.outcome) });
    }
    if admin.len() > 50 {
        let _ = writeln!(t, "  and {} more in the audit trail", admin.len() - 50);
    }

    // Deletes.
    let mut deletes: BTreeMap<(String, String), usize> = BTreeMap::new();
    for e in events.iter().filter(|e| e.action.contains("delete") || e.action.contains("purge") || e.action.contains("drop")) {
        *deletes.entry((e.actor.clone(), e.action.clone())).or_default() += 1;
    }
    let _ = writeln!(t, "\nDELETES AND PURGES");
    if deletes.is_empty() {
        let _ = writeln!(t, "  None recorded.");
    }
    for ((actor, action), n) in &deletes {
        let _ = writeln!(t, "  {}: {} x {}", actor, n, action);
    }

    // Reads.
    let _ = writeln!(t, "\nREADS (tessellations queried in the last day; counts since the hex started)");
    if reads.is_empty() {
        let _ = writeln!(t, "  None.");
    }
    for (tess, shapes, count, slowest) in reads.iter().take(20) {
        let _ = writeln!(t, "  {}: {} queries, {} shapes, slowest {:.0} ms on average", tess, count, shapes, slowest);
    }

    // The latest review.
    let _ = writeln!(t, "\nSECURITY REVIEW");
    match review {
        Some(r) => {
            let _ = writeln!(t, "  Latest: {} severity, {} ({} finding(s)). {}", r.severity, iso(r.finished), r.findings.len(), r.summary);
        }
        None => {
            let _ = writeln!(t, "  No review yet (security.review.enabled).");
        }
    }
    let _ = writeln!(t, "\nAll {} audit events of the period are on the admin UI's Audit page; sign-ins on its Access page.", events.len());
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_says_what_happened() {
        let ev = |action: &str, actor: &str, outcome: &str, client: &str| AuditEvent { client: client.into(), ..AuditEvent::new(actor, action, "t").outcome(outcome) };
        let events = vec![ev("auth.login", "-", "failed", "203.0.113.9"), ev("auth.login", "-", "failed", "203.0.113.9"), ev("role.update", "alice", "ok", ""), ev("document.delete", "bob", "ok", "")];
        let access = vec![json!({ "login": "alice", "outcome": "ok", "ip": "198.51.100.7", "location": { "country": "GB", "country_name": "United Kingdom", "city": "London", "org": "BT" }, "browser": "Firefox", "browser_version": "133.0", "os": "Linux" })];
        let integrity = json!({ "chain": { "events": 10, "problem_count": 3 }, "archive": { "enabled": false }, "events": [], "longest_silence": { "hours": 1.0 } });
        let text = render("lab", 0, DAY_MS, &events, &access, &json!({ "new_for_login": [{ "login": "alice", "country": "GB", "ip": "198.51.100.7", "time": 5 }] }), &integrity, &[("orders".into(), 2, 40, 12.5)], None);
        for expected in ["3 problem(s)", "No write-once archive", "alice: 1 ok, 0 failed", "London, United Kingdom, BT", "Firefox 133 on Linux", "alice used country GB for the first time", "2 failed sign-in(s) from 203.0.113.9", "role.update t by alice", "bob: 1 x document.delete", "orders: 40 queries"] {
            assert!(text.contains(expected), "missing {:?} in:\n{}", expected, text);
        }
    }
}
