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
        let (text, html) = self.digest(now - DAY_MS, now).await?;
        let subject = format!("HexDB '{}': the last 24 hours", self.config.network.lattice_name);
        crate::email::send_html(self, &to, &subject, &text, &html).await?;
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

    /// The digest for `from..to`: its text and its HTML.
    pub async fn digest(&self, from: i64, to: i64) -> Result<(String, String)> {
        let events = self.digest_events(from, to).await;
        let access = self.access_entries(&crate::access_log::AccessQuery { since: Some(from), until: Some(to), limit: Some(1000), ..Default::default() }).await.map(|(e, _)| e).unwrap_or_default();
        let new_places = self.access_summary(from, to).await;
        let integrity = self.integrity_summary(&events, from, to).await;
        let reads = self.digest_reads(from);
        let review = self.security_reviews(1).await.ok().and_then(|r| r.into_iter().next());
        let lattice = &self.config.network.lattice_name;
        let text = render(lattice, from, to, &events, &access, &new_places, &integrity, &reads, review.clone());
        let html = render_html(lattice, from, to, &events, &access, &new_places, &integrity, &reads, review);
        Ok((text, html))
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
                "    {} from {} ({}{}), {}",
                if e["outcome"] == "failed" { "FAILED" } else { "ok" },
                e["ip"].as_str().unwrap_or_default(),
                if place.is_empty() { "unknown place" } else { &place },
                l["org"].as_str().map(|o| format!(", {}", o)).unwrap_or_default(),
                agent_of(e),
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

/// A place from an access entry's location.
/// A short time for table cells (UTC is in the column heading).
fn short(ms: i64) -> String {
    crate::clock::from_millis(ms).map(|t| crate::clock::format(t, "%b %d %H:%M")).unwrap_or_default()
}

/// The browser and OS of an access entry ("curl 8" for a program, no OS).
fn agent_of(e: &Value) -> String {
    let browser = format!("{} {}", e["browser"].as_str().unwrap_or_default(), e["browser_version"].as_str().unwrap_or_default().split('.').next().unwrap_or_default()).trim().to_string();
    match e["os"].as_str().filter(|s| !s.is_empty()) {
        Some(os) => format!("{} on {}", browser, os),
        None if browser.is_empty() => "unknown browser".into(),
        None => browser,
    }
}

fn place_of(l: &Value) -> String {
    if l["country"] == "local" {
        return "local network".into();
    }
    [l["city"].as_str(), l["region"].as_str(), l["country_name"].as_str().or(l["country"].as_str())].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
}

/// The digest as HexDB's branded HTML: integrity first, then figures, then each section.
#[allow(clippy::too_many_arguments)]
fn render_html(lattice: &str, from: i64, to: i64, events: &[AuditEvent], access: &[Value], new_places: &Value, integrity: &Value, reads: &[(String, usize, u64, f64)], review: Option<crate::review::Review>) -> String {
    use crate::email_layout::{self as l, esc, Tone};
    let mut b = String::new();

    // The audit trail's integrity, as a banner: it must never be missed.
    let problems = integrity["chain"]["problem_count"].as_u64().unwrap_or(0);
    let archive = &integrity["archive"];
    let archive_failing = archive["status"]["failing_since"].is_i64();
    let mut issues = Vec::new();
    if problems > 0 {
        issues.push(format!("The hash chain has {} problem(s): audit events were removed or changed. Run hexdb audit-verify.", problems));
    }
    if archive_failing {
        issues.push(format!("The archive hasn't received events since {}: {}", iso(archive["status"]["failing_since"].as_i64().unwrap_or(0)), archive["status"]["last_error"].as_str().unwrap_or_default()));
    }
    for e in integrity["events"].as_array().into_iter().flatten() {
        match e["action"].as_str().unwrap_or_default() {
            "audit.tampered" => issues.push(format!("Tampering was detected at {}.", iso(e["time"].as_i64().unwrap_or(0)))),
            "audit.retention_lowered" => issues.push(format!("{} lowered the audit retention at {}.", e["actor"].as_str().unwrap_or("someone"), iso(e["time"].as_i64().unwrap_or(0)))),
            _ => {}
        }
    }
    if !issues.is_empty() {
        b.push_str(&l::banner(Tone::Danger, "The audit trail needs attention", &issues.iter().map(|i| l::para(i)).collect::<String>()));
    } else if archive["enabled"] != true {
        b.push_str(&l::banner(Tone::Warning, "No write-once audit archive", &l::para("The hash chain verifies, but someone who takes over the lattice could erase the whole trail. Set up an archive bucket on the Configuration page.")));
    } else {
        b.push_str(&l::banner(
            Tone::Good,
            "The audit trail is whole",
            &l::para(&format!(
                "{} chained events verify, and the archive ({}) last received events {}.",
                integrity["chain"]["events"],
                archive["bucket"].as_str().unwrap_or_default(),
                archive["status"]["last_shipped"].as_i64().map(iso).unwrap_or_else(|| "not yet".into())
            )),
        ));
    }

    // Figures.
    let ok = access.iter().filter(|e| e["outcome"] == "ok").count();
    let failed = events.iter().filter(|e| e.action == "auth.login" && e.outcome != "ok").count();
    let admin: Vec<&AuditEvent> = events.iter().filter(|e| administrative(&e.action)).collect();
    let deletes: Vec<&AuditEvent> = events.iter().filter(|e| e.action.contains("delete") || e.action.contains("purge") || e.action.contains("drop")).collect();
    let new_for_login = new_places["new_for_login"].as_array().cloned().unwrap_or_default();
    b.push_str(&l::figures(&[
        ("Sign-ins", ok.to_string(), Tone::Good),
        ("Failed", failed.to_string(), if failed > 0 { Tone::Warning } else { Tone::Good }),
        ("New places", new_for_login.len().to_string(), if new_for_login.is_empty() { Tone::Good } else { Tone::Warning }),
        ("Admin changes", admin.len().to_string(), Tone::Good),
        ("Deletes", deletes.len().to_string(), Tone::Good),
    ]));

    // New places first: the likeliest sign of an account in the wrong hands.
    if !new_for_login.is_empty() {
        let rows: Vec<Vec<String>> = new_for_login
            .iter()
            .take(20)
            .map(|n| {
                let what = n["country"].as_str().map(|c| format!("country {}", c)).or_else(|| n["network"].as_str().map(|o| format!("network {}", o))).unwrap_or_default();
                vec![format!("<strong>{}</strong>", esc(n["login"].as_str().unwrap_or_default())), format!("{} {}", l::pill(Tone::Warning, "new"), esc(&what)), esc(n["ip"].as_str().unwrap_or_default()), esc(&short(n["time"].as_i64().unwrap_or(0)))]
            })
            .collect();
        b.push_str(&l::section("First time from here", &l::table(&["Login", "What's new", "Address", "When (UTC)"], &rows)));
    }

    // Sign-ins.
    let mut rows = Vec::new();
    for e in access.iter().take(60) {
        let loc = &e["location"];
        let place = place_of(loc);
        let network = loc["org"].as_str().unwrap_or_default();
        let browser = agent_of(e);
        rows.push(vec![
            esc(&short(e["time"].as_i64().unwrap_or(0))),
            format!("<strong>{}</strong>", esc(e["login"].as_str().unwrap_or_default())),
            if e["outcome"] == "failed" { l::pill(Tone::Danger, "failed") } else { l::pill(Tone::Good, if e["reason"] == "sign_in" { "signed in" } else { "new address" }) },
            format!("{}<br><span style=\"color:#71717a;font-size:12px\">{}</span>", esc(if place.is_empty() { "unknown place" } else { &place }), esc(e["ip"].as_str().unwrap_or_default())),
            format!("{}<br><span style=\"color:#71717a;font-size:12px\">{}</span>", esc(network), esc(browser.trim())),
        ]);
    }
    let sign_ins = if rows.is_empty() { l::para("No sign-ins.") } else { l::table(&["When (UTC)", "Login", "", "Where", "Network and browser"], &rows) };
    let more = if access.len() > 60 { l::note(&format!("And {} more on the admin UI's Access page.", access.len() - 60)) } else { String::new() };
    b.push_str(&l::section("Sign-ins and new addresses", &format!("{}{}", sign_ins, more)));

    // Failed sign-ins and account changes.
    let mut failed_by_ip: BTreeMap<String, usize> = BTreeMap::new();
    for e in events.iter().filter(|e| e.action == "auth.login" && e.outcome != "ok") {
        *failed_by_ip.entry(if e.client.is_empty() { "?".into() } else { e.client.clone() }).or_default() += 1;
    }
    let mut failed_rows: Vec<(String, usize)> = failed_by_ip.into_iter().collect();
    failed_rows.sort_by_key(|f| std::cmp::Reverse(f.1));
    let account: Vec<&AuditEvent> = events.iter().filter(|e| e.action.contains("lock") || e.action.contains("password") || e.action.contains("mfa")).collect();
    if !failed_rows.is_empty() || !account.is_empty() {
        let mut inner = String::new();
        if !failed_rows.is_empty() {
            inner.push_str(&l::table(&["Address", "Failed sign-ins"], &failed_rows.iter().take(10).map(|(ip, n)| vec![esc(ip), n.to_string()]).collect::<Vec<_>>()));
        }
        if !account.is_empty() {
            inner.push_str(&l::table(&["When (UTC)", "What", "Whose", "By"], &account.iter().take(20).map(|e| vec![esc(&short(e.time)), esc(&e.action), esc(&e.target), esc(&e.actor)]).collect::<Vec<_>>()));
        }
        b.push_str(&l::section("Failed sign-ins and account changes", &inner));
    }

    // Administrative changes.
    let admin_html = if admin.is_empty() {
        l::para("None.")
    } else {
        let rows: Vec<Vec<String>> = admin.iter().take(50).map(|e| vec![esc(&short(e.time)), format!("<code>{}</code>", esc(&e.action)), esc(&e.target), esc(&e.actor), if e.outcome == "ok" { String::new() } else { l::pill(Tone::Warning, &e.outcome) }]).collect();
        let more = if admin.len() > 50 { l::note(&format!("And {} more on the admin UI's Audit page.", admin.len() - 50)) } else { String::new() };
        format!("{}{}", l::table(&["When (UTC)", "Action", "Target", "By", ""], &rows), more)
    };
    b.push_str(&l::section("Administrative changes", &admin_html));

    // Deletes.
    let mut by: BTreeMap<(String, String), usize> = BTreeMap::new();
    for e in &deletes {
        *by.entry((e.actor.clone(), e.action.clone())).or_default() += 1;
    }
    let deletes_html = if by.is_empty() { l::para("None recorded.") } else { l::table(&["Who", "What", "How many"], &by.iter().map(|((actor, action), n)| vec![esc(actor), format!("<code>{}</code>", esc(action)), n.to_string()]).collect::<Vec<_>>()) };
    b.push_str(&l::section("Deletes and purges", &deletes_html));

    // Reads.
    let reads_html = if reads.is_empty() {
        l::para("No queries.")
    } else {
        format!(
            "{}{}",
            l::table(&["Tessellation", "Queries", "Shapes", "Slowest (avg ms)"], &reads.iter().take(20).map(|(t, shapes, count, slowest)| vec![esc(t), count.to_string(), shapes.to_string(), format!("{:.0}", slowest)]).collect::<Vec<_>>()),
            l::note("Tessellations queried in the last day; query counts are since the hex started.")
        )
    };
    b.push_str(&l::section("Reads", &reads_html));

    // The latest security review.
    let review_html = match review {
        Some(r) => l::banner(Tone::for_severity(&r.severity), &format!("Latest review: {} severity, {} finding(s)", r.severity, r.findings.len()), &format!("{}{}", l::para(&r.summary), l::note(&iso(r.finished)))),
        None => l::para("No review yet: turn on security.review.enabled for an AI to read the audit trail."),
    };
    b.push_str(&l::section("Security review", &review_html));
    b.push_str(&l::note(&format!("All {} audit events of the period are on the admin UI's Audit page; sign-ins on its Access page.", events.len())));

    let preheader = if issues.is_empty() { format!("{} sign-ins, {} failed, {} admin changes", ok, failed, admin.len()) } else { "The audit trail needs attention".to_string() };
    let b = format!("{}{}", l::note(&format!("{} to {}", iso(from), iso(to))), b);
    l::page(lattice, "The last 24 hours", &preheader, &b)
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
        let html = render_html("lab", 0, DAY_MS, &events, &access, &json!({ "new_for_login": [{ "login": "alice", "country": "GB", "ip": "198.51.100.7", "time": 5 }] }), &integrity, &[("orders".into(), 2, 40, 12.5)], None);
        for expected in ["The audit trail needs attention", "3 problem(s)", "First time from here", "London, United Kingdom", "role.update", "orders", "hexdb-logo.png"] {
            assert!(html.contains(expected), "missing {:?} in the HTML", expected);
        }
        for expected in ["3 problem(s)", "No write-once archive", "alice: 1 ok, 0 failed", "London, United Kingdom, BT", "Firefox 133 on Linux", "alice used country GB for the first time", "2 failed sign-in(s) from 203.0.113.9", "role.update t by alice", "bob: 1 x document.delete", "orders: 40 queries"] {
            assert!(text.contains(expected), "missing {:?} in:\n{}", expected, text);
        }
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    /// Writes a sample digest to HEXDB_EMAIL_PREVIEW (a file path), to look at it in a browser.
    #[test]
    fn write_a_sample_digest() {
        let Ok(path) = std::env::var("HEXDB_EMAIL_PREVIEW") else { return };
        let ev = |action: &str, actor: &str, outcome: &str, client: &str| AuditEvent { client: client.into(), ..AuditEvent::new(actor, action, "orders").outcome(outcome) };
        let events = vec![ev("auth.login", "-", "failed", "203.0.113.9"), ev("auth.login", "-", "failed", "203.0.113.9"), ev("role.update", "alice", "ok", ""), ev("index.create", "alice", "ok", ""), ev("document.delete", "bob", "ok", "")];
        let access = vec![
            json!({ "time": 1_764_650_000_000i64, "login": "alice", "outcome": "ok", "reason": "sign_in", "ip": "198.51.100.7", "location": { "country": "GB", "country_name": "United Kingdom", "city": "London", "org": "BT" }, "browser": "Firefox", "browser_version": "133.0", "os": "Linux" }),
            json!({ "time": 1_764_640_000_000i64, "login": "bob", "outcome": "ok", "reason": "new_address", "ip": "192.0.2.44", "location": { "country": "US", "country_name": "United States", "region": "Virginia", "city": "Ashburn", "org": "Amazon" }, "browser": "curl", "browser_version": "8.5.0", "os": "" }),
            json!({ "time": 1_764_630_000_000i64, "login": "carol", "outcome": "failed", "reason": "sign_in", "ip": "203.0.113.9", "location": { "country": "NL", "country_name": "Netherlands", "city": "Amsterdam", "org": "M247" }, "browser": "Chrome", "browser_version": "131.0", "os": "Windows" }),
        ];
        let integrity = json!({ "chain": { "events": 1834, "problem_count": 0 }, "archive": { "enabled": true, "bucket": "acme-audit", "provider": "aws", "status": { "last_shipped": 1_764_650_100_000i64 } }, "events": [], "longest_silence": { "hours": 2.0 } });
        let html = render_html("playground", 1_764_570_000_000, 1_764_656_400_000, &events, &access, &json!({ "new_for_login": [{ "login": "alice", "country": "GB", "ip": "198.51.100.7", "time": 1_764_650_000_000i64 }] }), &integrity, &[("orders".into(), 4, 1240, 38.2), ("customers".into(), 2, 310, 4.0)], None);
        std::fs::write(path, html).unwrap();
    }
}
