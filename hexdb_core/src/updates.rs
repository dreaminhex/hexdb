// HexDB Core Updates: is there a newer release?
//
// Once a minute after starting, then once a day, each hex asks
// `updates.url` (GitHub's latest-release API by default) for the newest
// release, unless `updates.check` is false. Nothing about the hex is sent:
// it's a plain GET. The answer is kept in memory and shown in `/status`
// (`updates`) and on the admin UI's dashboard; the first time a hex sees a
// release newer than the version it runs, it logs a warning and records an
// `update.available` audit event, so administrators hear about it.
//
// Stopping an Overseer (SIGTERM, Ctrl+C, the Windows service, `POST /shutdown`)
// hands its role to a caught-up replica first when the replicas keep full
// copies (`hand_over_before_stopping`): the new Overseer continues its history,
// so nothing is copied and writes don't pause. With the data in slices, a new
// Overseer would have to collect every slice it lacks, so the Overseer keeps
// its role across the restart and replicas hold writes until it's back.
//
// Hosted lattices (HexDB Enterprise, `updates.control_url`) can also update
// themselves, one hex at a time, from the admin UI. The Overseer runs the
// rollout: it asks the control service to move each replica's machine to the
// release it offers, and waits until that hex is back on the new version and
// caught up. Then it hands its own role over: it stops taking writes (they
// get 503 for a few seconds), waits until every replica has applied all it
// published, and stops being a candidate, so the next election picks an
// updated hex. Last, it has its own machine updated. The control service only
// ever moves a machine of the lattice's own app to the image it deploys.

use crate::{config::UpdatesConfig, network::discovery::PeerHex, HexDBEngine};
use serde::Serialize;
use std::{
    cmp::Ordering,
    sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tracing::{debug, info, warn};

/// What the last check found.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReleaseCheck {
    /// The newest release's version, without a leading "v".
    pub latest: Option<String>,
    /// Its release notes.
    pub url: Option<String>,
    /// When the last check finished, in epoch milliseconds.
    pub checked: Option<i64>,
    /// Why the last check failed, if it did.
    pub error: Option<String>,
    /// False when `updates.check` is off.
    pub enabled: bool,
    /// A hosted lattice, which can update its hexes from the admin UI.
    pub hosted: bool,
}

static LAST: Mutex<Option<ReleaseCheck>> = Mutex::new(None);
/// The newest version an `update.available` event was recorded for.
static ANNOUNCED: Mutex<Option<String>> = Mutex::new(None);

/// What the last check found (nothing yet if none has run).
pub fn last_check() -> ReleaseCheck {
    LAST.lock().unwrap().clone().unwrap_or_default()
}

/// Compare two versions such as "2.1.2" and "v2.2.0-rc.1": numbers part by
/// part, and a pre-release sorts before the release it leads up to.
pub fn compare(a: &str, b: &str) -> Ordering {
    let split = |v: &str| {
        let v = v.trim().trim_start_matches('v');
        let (core, pre) = v.split_once('-').map_or((v, None), |(c, p)| (c, Some(p.to_string())));
        let numbers: Vec<u64> = core.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        (numbers, pre)
    };
    let ((na, pa), (nb, pb)) = (split(a), split(b));
    let len = na.len().max(nb.len());
    for i in 0..len {
        match na.get(i).unwrap_or(&0).cmp(nb.get(i).unwrap_or(&0)) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => a.cmp(&b),
    }
}

/// True if `latest` is newer than `running`.
pub fn is_newer(latest: &str, running: &str) -> bool {
    compare(latest, running) == Ordering::Greater
}

/// Ask `url` for the newest release: GitHub's `{"tag_name", "html_url"}`.
async fn fetch(url: &str) -> anyhow::Result<(String, String, String)> {
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        #[serde(default)]
        html_url: String,
        #[serde(default)]
        body: Option<String>,
    }
    let client = crate::crypt::http_client()
        .user_agent(concat!("HexDB/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(20))
        .build()?;
    let release: Release = client.get(url).header("Accept", "application/vnd.github+json").send().await?.error_for_status()?.json().await?;
    Ok((release.tag_name.trim_start_matches('v').to_string(), release.html_url, release.body.unwrap_or_default()))
}

/// Email administrators that `latest` is out, once per version per lattice: on the Overseer,
/// and only if no `update.notified` event names that version yet (it survives restarts and
/// failovers, unlike the announcement in memory).
async fn notify_release(engine: &HexDBEngine, config: &UpdatesConfig, latest: &str, url: &str, notes: &str) {
    if !config.notify || !engine.is_writable() || !crate::email::configured(engine) {
        return;
    }
    let query = crate::audit::AuditQuery { action: Some("update.notified".into()), target: Some(latest.to_string()), limit: Some(1), ..Default::default() };
    if engine.audit_events(&query).await.is_ok_and(|(events, _)| !events.is_empty()) {
        return;
    }
    let lattice = &engine.config.network.lattice_name;
    let subject = format!("HexDB {} is available for '{}'", latest, lattice);
    let page = crate::alerts::ui_link(engine, "updates");
    let text = format!(
        "HexDB {} is out; this lattice runs {}.\n\nRelease notes: {}\n\n{}\n\nTo update, an administrator opens the admin UI's Updates page{} and presses Update: the hexes are updated one at a time, the Overseer last, so the lattice keeps running.",
        latest,
        engine.version,
        url,
        notes.chars().take(4000).collect::<String>(),
        page.as_ref().map(|p| format!(" ({})", p)).unwrap_or_default()
    );
    let html = release_email_html(lattice, latest, &engine.version, url, notes, page.as_deref());
    let to = match engine.administrator_emails().await {
        Ok(to) if !to.is_empty() => to,
        _ => return,
    };
    match crate::email::send_html(engine, &to, &subject, &text, &html).await {
        Ok(()) => engine.audit("system", "update.notified", latest, serde_json::json!({ "running": engine.version, "to": to.len() })).await,
        Err(e) => warn!("⚠️ Couldn't email administrators about HexDB {}: {:#}", latest, e),
    }
}

/// A newer release whose signed manifest marks it an emergency rolls out on its own: the
/// Overseer emails administrators, waits `EMERGENCY_DELAY`, and starts the rolling update,
/// once per version (`update.emergency` in the audit trail). `updates.emergency_auto` off:
/// the email still goes out, nothing starts.
async fn emergency_if_marked(engine: &Arc<HexDBEngine>, config: &UpdatesConfig, latest: &str) {
    if !engine.is_writable() {
        return;
    }
    let query = crate::audit::AuditQuery { action: Some("update.emergency".into()), target: Some(latest.to_string()), limit: Some(1), ..Default::default() };
    if engine.audit_events(&query).await.is_ok_and(|(events, _)| !events.is_empty()) {
        return;
    }
    let manifest = match crate::self_update::fetch_manifest(latest).await {
        Ok(Some(m)) if m.emergency => m,
        Ok(_) => return,
        Err(e) => {
            warn!("⚠️ HexDB {}'s release manifest doesn't verify: {:#}", latest, e);
            return;
        }
    };
    let auto = config.emergency_auto;
    warn!("🚨 HexDB {} is an emergency release: {}.{}", latest, manifest.reason, if auto { " Updating the lattice in 30 minutes." } else { " updates.emergency_auto is off: update it now." });
    engine.audit("system", "update.emergency", latest, serde_json::json!({ "reason": manifest.reason, "automatic": auto })).await;
    let lattice = engine.config.network.lattice_name.clone();
    let subject = format!("Emergency: HexDB {} for '{}'", latest, lattice);
    let text = if auto {
        format!("HexDB {} is an emergency release: {}\n\nThe lattice updates itself in 30 minutes, one hex at a time, the Overseer last, so it keeps running. Hexes that can't update themselves (Docker, Kubernetes, packages) need an operator: the dashboard shows their commands.\n\nTo stop it, set updates.emergency_auto = false on the Overseer before then.", latest, manifest.reason)
    } else {
        format!("HexDB {} is an emergency release: {}\n\nupdates.emergency_auto is off, so nothing starts on its own: update the lattice now from the admin UI's dashboard.", latest, manifest.reason)
    };
    if let Err(e) = engine.email_administrators(&subject, &text).await {
        warn!("⚠️ Couldn't email administrators about the emergency release: {:#}", e);
    }
    let alert = crate::alerts::Alert::emergency_release(engine, latest, &manifest.reason, auto);
    engine.send_alert(&alert, None).await;
    if !auto {
        return;
    }
    let (engine, config, latest) = (engine.clone(), config.clone(), latest.to_string());
    tokio::spawn(async move {
        tokio::time::sleep(EMERGENCY_DELAY).await;
        if !engine.is_writable() || rollout().is_some_and(|r| r.state == "running") {
            return;
        }
        match start_rollout(engine.clone(), config, "emergency").await {
            Ok(_) => info!("🚨 The emergency update to HexDB {} started.", latest),
            Err(e) => {
                warn!("⚠️ The emergency update to HexDB {} couldn't start: {:#}", latest, e);
                engine.audit("system", "update.failed", &latest, serde_json::json!({ "emergency": true, "error": format!("{:#}", e) })).await;
            }
        }
    });
}

/// How long an emergency release waits after the email before it rolls out.
pub const EMERGENCY_DELAY: Duration = Duration::from_secs(30 * 60);

/// The release email in HexDB's layout: the versions, the notes' headings and first lines,
/// and where to update: a button to the Updates page when the lattice's address is known.
fn release_email_html(lattice: &str, latest: &str, running: &str, url: &str, notes: &str, page: Option<&str>) -> String {
    use crate::email_layout as l;
    let mut body = l::banner(l::Tone::Info, &format!("HexDB {} is available", latest), &l::para(&format!("This lattice runs {}.", running)));
    // The notes are Markdown: show the first paragraph and the section headings with their first point.
    let mut summary = Vec::new();
    for line in notes.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if summary.len() >= 14 {
            break;
        }
        let plain = line.trim_start_matches('#').trim_start_matches("- ").replace("**", "").replace('`', "");
        if line.starts_with('#') {
            summary.push(format!(r#"<div style="font-weight:700;margin:10px 0 2px 0">{}</div>"#, l::esc(&plain)));
        } else if summary.is_empty() || line.starts_with("- ") {
            let short: String = plain.chars().take(220).collect();
            summary.push(l::para(&if short.len() < plain.len() { format!("{}...", short) } else { short }));
        }
    }
    if !summary.is_empty() {
        body.push_str(&l::section("What's new", &summary.concat()));
    }
    let button = |href: &str, label: &str| {
        format!(
            r#"<p style="margin:14px 0 6px 0"><a href="{}" style="display:inline-block;background:{};color:#ffffff;text-decoration:none;font-weight:700;padding:10px 18px;border-radius:6px;font-family:sans-serif;font-size:14px">{}</a></p>"#,
            l::esc(href),
            l::BRAND,
            label
        )
    };
    let how = l::para("An administrator opens the admin UI's Updates page and presses Update. The hexes are updated one at a time, the Overseer last, so the lattice keeps running.");
    let links = match page {
        Some(page) => format!(r#"{}<p style="margin:6px 0"><a href="{}">Read the release notes</a></p>"#, button(page, "Open the Updates page"), l::esc(url)),
        None => button(url, "Read the release notes"),
    };
    body.push_str(&l::section("Updating", &format!("{}{}", how, links)));
    l::page(lattice, &format!("HexDB {} is available", latest), &format!("This lattice runs {}.", running), &body)
}

/// Check once and remember the answer; announce a release newer than this hex's version.
pub async fn check_now(engine: &Arc<HexDBEngine>, config: &UpdatesConfig) -> ReleaseCheck {
    let mut result = ReleaseCheck { enabled: true, checked: Some(jiff::Timestamp::now().as_millisecond()), ..Default::default() };
    match fetch(&config.url).await {
        Ok((latest, url, notes)) => {
            result.latest = Some(latest.clone());
            result.url = Some(url.clone());
            let newer = is_newer(&latest, &engine.version);
            let first = ANNOUNCED.lock().unwrap().as_deref() != Some(latest.as_str());
            if newer && first {
                *ANNOUNCED.lock().unwrap() = Some(latest.clone());
                warn!("⬆️  HexDB {} is available; this hex runs {}. Release notes: {}", latest, engine.version, url);
                engine.audit("system", "update.available", &latest, serde_json::json!({ "running": engine.version, "latest": latest, "url": url })).await;
            }
            if newer {
                notify_release(engine, config, &latest, &url, &notes).await;
                emergency_if_marked(engine, config, &latest).await;
            }
        }
        Err(e) => {
            debug!("Checking for a new HexDB release failed: {:#}", e);
            // Keep what an earlier check found, so a network hiccup doesn't hide an update.
            let previous = last_check();
            result.latest = previous.latest;
            result.url = previous.url;
            result.error = Some(format!("{:#}", e));
        }
    }
    *LAST.lock().unwrap() = Some(result.clone());
    result
}

/// Check a minute after starting, then daily, until the hex shuts down.
pub fn spawn_update_check(engine: Arc<HexDBEngine>, config: UpdatesConfig, shutdown_rx: watch::Receiver<()>) {
    if !config.check {
        *LAST.lock().unwrap() = Some(ReleaseCheck { enabled: false, ..Default::default() });
        return;
    }
    crate::tasks::supervise("update check", shutdown_rx.clone(), move || {
        let (engine, config, mut shutdown_rx) = (engine.clone(), config.clone(), shutdown_rx.clone());
        async move {
            let mut wait = Duration::from_secs(60);
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => return,
                    _ = tokio::time::sleep(wait) => {}
                }
                check_now(&engine, &config).await;
                wait = Duration::from_secs(24 * 3600);
            }
        }
    });
}

// ---------- hosted rolling updates ----------

static STEPPING_DOWN: AtomicBool = AtomicBool::new(false);
static WITHDRAWN: AtomicBool = AtomicBool::new(false);
static ROLLOUT: Mutex<Option<Rollout>> = Mutex::new(None);

/// What a write this Overseer refused while handing its role over says (the API normally sends it on instead).
pub const STEPPING_DOWN_MESSAGE: &str = "This Overseer is handing its role to another hex for an update; try again in a few seconds.";

/// True while this Overseer hands its role over: it takes no more writes
/// (the API holds them for the next Overseer).
pub fn stepping_down() -> bool {
    STEPPING_DOWN.load(AtomicOrdering::Relaxed)
}

/// True once a stepping-down Overseer's replicas have everything it wrote: it
/// is no longer a candidate, so the next election picks another hex.
pub fn withdrawn() -> bool {
    WITHDRAWN.load(AtomicOrdering::Relaxed)
}

/// How long a stopping Overseer may spend handing its role over before it stops anyway.
pub const HAND_OVER_LIMIT: Duration = Duration::from_secs(20);

/// Before this hex stops: if it's the Overseer, another hex can take the role,
/// and the replicas keep full copies, hand the role over (see `step_down`).
/// Gives up after `limit` and stops anyway.
pub async fn hand_over_before_stopping(engine: &HexDBEngine, limit: Duration) {
    // A refused storage key: nothing more is served, not even through another Overseer.
    if !engine.is_writable() || stepping_down() || crate::kms::key_refused() {
        return;
    }
    let (candidates, replicas) = {
        let peers = engine.peers.lock().await;
        // The Oracle holds no data: it's neither a candidate nor a replica here.
        // Handovers stay within this hex's partition group.
        let active: Vec<_> = peers.iter().filter(|p| p.status == "active" && p.hex.role != crate::network::discovery::ROLE_ORACLE && engine.in_my_group(&p.hex.id)).collect();
        (active.iter().filter(|p| matches!(p.hex.preference.as_str(), "auto" | "overseer")).count(), active.len())
    };
    // Sliced replicas each lack most of the data, which a new Overseer would collect.
    if candidates == 0 || (engine.config.replication.slicing && replicas >= 2) {
        return;
    }
    info!("🤝 Handing the Overseer role over before stopping...");
    let started = Instant::now();
    match tokio::time::timeout(limit, step_down(engine, None)).await {
        Ok(Ok(())) => {
            let overseer = engine.peers.lock().await.iter().find(|p| p.status == "active" && p.hex.role == crate::network::discovery::ROLE_OVERSEER && engine.in_my_group(&p.hex.id)).map(|p| p.hex.name.clone());
            info!("🤝 '{}' is the Overseer now ({} ms); stopping.", overseer.unwrap_or_default(), started.elapsed().as_millis());
        }
        Ok(Err(e)) => warn!("⚠️ Couldn't hand the Overseer role over ({:#}); stopping anyway.", e),
        Err(_) => warn!("⚠️ Handing the Overseer role over took over {} s; stopping anyway.", limit.as_secs()),
    }
}

/// When a hand-back to a preferred hex last failed, so a lagging hex isn't asked every round.
static HAND_BACK_FAILED: Mutex<Option<Instant>> = Mutex::new(None);
static HANDING_BACK: AtomicBool = AtomicBool::new(false);
const HAND_BACK_RETRY: Duration = Duration::from_secs(5 * 60);

/// Hand the Overseer role over now (`step_down`) to `to`, which must still hold
/// every slice when it comes to it, and carry on as a replica.
/// Audited as `lattice.handover` with `reason`. One handover at a time.
pub(crate) async fn hand_over(engine: &HexDBEngine, to: &PeerHex, reason: &str) -> anyhow::Result<()> {
    if HANDING_BACK.swap(true, AtomicOrdering::Relaxed) {
        anyhow::bail!("a handover is already running");
    }
    let result = step_down(engine, Some(&to.id)).await;
    STEPPING_DOWN.store(false, AtomicOrdering::Relaxed);
    WITHDRAWN.store(false, AtomicOrdering::Relaxed);
    HANDING_BACK.store(false, AtomicOrdering::Relaxed);
    if result.is_ok() {
        info!("🤝 Handed the Overseer role to '{}'.", to.name);
        engine.audit("system", "lattice.handover", &to.name, serde_json::json!({ "reason": reason })).await;
    }
    result
}

/// A sitting Overseer that doesn't prefer to lead hands the role to a hex that
/// does (`identity.role = "overseer"`), once that hex has every change: the
/// election never takes the role from a sitting Overseer (it would lose the
/// writes the taker lacks), so this is how a preferred hex that was away gets
/// it back. Uses the same handover as an Overseer stopping (`step_down`), then
/// this hex carries on as a replica. Called after each discovery round.
pub async fn hand_over_to_preferred(engine: &HexDBEngine) {
    if !engine.is_writable() || stepping_down() || HANDING_BACK.load(AtomicOrdering::Relaxed) {
        return;
    }
    if crate::network::discovery::parse_preference(&engine.config.identity.role).ok().as_deref() == Some("overseer") {
        return;
    }
    if HAND_BACK_FAILED.lock().unwrap().is_some_and(|at| at.elapsed() < HAND_BACK_RETRY) {
        return;
    }
    let head = engine.changes.published_seq();
    let preferred = {
        let peers = engine.peers.lock().await;
        peers
            .iter()
            .filter(|p| p.status == "active" && p.hex.preference == "overseer" && engine.in_my_group(&p.hex.id))
            // Sliced: it must hold every slice, or it would have to collect the rest first.
            .filter(|p| !p.hex.slicing || p.hex.slices_held == crate::slicing::ALL_SLICES)
            .find(|p| engine.replica_applied(&p.hex.id).is_some_and(|applied| applied >= head))
            .map(|p| (p.hex.id.clone(), p.hex.name.clone()))
    };
    let Some((preferred_id, preferred)) = preferred else { return };
    HANDING_BACK.store(true, AtomicOrdering::Relaxed);
    info!("🤝 '{}' prefers to lead and has every change; handing the Overseer role to it...", preferred);
    let result = step_down(engine, Some(&preferred_id)).await;
    // This hex keeps running, as a replica: it takes writes (forwarding them) and is a candidate again.
    STEPPING_DOWN.store(false, AtomicOrdering::Relaxed);
    WITHDRAWN.store(false, AtomicOrdering::Relaxed);
    match result {
        Ok(()) => {
            *HAND_BACK_FAILED.lock().unwrap() = None;
            info!("🤝 Handed the Overseer role to '{}'.", preferred);
            engine.audit("system", "lattice.handover", &preferred, serde_json::json!({ "reason": "preferred" })).await;
        }
        Err(e) => {
            *HAND_BACK_FAILED.lock().unwrap() = Some(Instant::now());
            warn!("⚠️ Couldn't hand the Overseer role to '{}' ({:#}); this hex keeps it and tries again in {} minutes.", preferred, e, HAND_BACK_RETRY.as_secs() / 60);
        }
    }
    HANDING_BACK.store(false, AtomicOrdering::Relaxed);
}

/// The Fly.io Machine this hex runs on, if it does.
pub fn machine_id() -> String {
    std::env::var("FLY_MACHINE_ID").unwrap_or_default()
}

static WINDOWS_SERVICE: AtomicBool = AtomicBool::new(false);

/// This process runs as the Windows service (`hexdb_api --service`).
pub fn mark_windows_service() {
    WINDOWS_SERVICE.store(true, AtomicOrdering::Relaxed);
}

/// How this hex can be moved to another release, as it reports to the others:
/// `fly` (a Fly.io Machine), `binary` (a binary something restarts: systemd, the Windows
/// service, `hexdb supervise`), `kubernetes`, `docker`, or `manual`.
pub fn local_update_method() -> &'static str {
    let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.is_empty());
    if set("FLY_MACHINE_ID") && set("FLY_APP_NAME") {
        "fly"
    } else if set("KUBERNETES_SERVICE_HOST") {
        "kubernetes"
    } else if std::path::Path::new("/.dockerenv").exists() || std::path::Path::new("/run/.containerenv").exists() {
        "docker"
    } else if (WINDOWS_SERVICE.load(AtomicOrdering::Relaxed) || std::env::var("HEXDB_SUPERVISED").is_ok_and(|v| v == "1") || set("INVOCATION_ID"))
        && crate::self_update::writable_install_dir().is_some()
    {
        "binary"
    } else {
        "manual"
    }
}

/// How the rollout moves one hex to the target release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mover {
    /// HexDB Enterprise: the hosting service replaces its machine.
    Hosted,
    /// The Fly Machines API, with the operator's token (`updates.fly_token`).
    Fly,
    /// The hex replaces its own binaries and restarts.
    Binary,
    /// An operator runs a command; the rollout waits for the hex to come back on the release.
    Manual,
}

/// The mover for `hex` in this lattice.
pub fn mover_for(engine: &HexDBEngine, config: &UpdatesConfig, hex: &PeerHex) -> Mover {
    if config.hosted() {
        return Mover::Hosted;
    }
    match hex.update_method.as_str() {
        "fly" if engine.config_secret("updates.fly_token").is_some() => Mover::Fly,
        "binary" if config.self_update => Mover::Binary,
        _ => Mover::Manual,
    }
}

/// What an operator runs to update `hex` by hand.
pub fn manual_command(hex: &PeerHex, target: &str) -> String {
    match hex.update_method.as_str() {
        "kubernetes" => format!("helm upgrade <release> hexdb/hexdb --reuse-values --set image.tag={target}   (or set the image to ghcr.io/dreaminhex/hexdb:{target})"),
        "docker" => format!("docker pull ghcr.io/dreaminhex/hexdb:{target}, then recreate the container (docker compose pull && docker compose up -d)"),
        "fly" => format!("fly machine update {} --image ghcr.io/dreaminhex/hexdb:{target}   (or set updates.fly_token so the rollout does it)", if hex.machine_id.is_empty() { "<machine>" } else { &hex.machine_id }),
        _ => format!("install HexDB {target} on {} (the release archive, package or installer) and restart it", hex.name),
    }
}

/// A rolling update, as the Overseer running it sees it.
#[derive(Debug, Clone, Serialize)]
pub struct Rollout {
    /// running, done, or failed.
    pub state: String,
    pub target: String,
    pub started_by: String,
    pub started: i64,
    pub finished: Option<i64>,
    pub steps: Vec<RolloutStep>,
    pub error: Option<String>,
}

/// One hex of a rollout.
#[derive(Debug, Clone, Serialize)]
pub struct RolloutStep {
    pub hex: String,
    pub id: String,
    /// The version it ran when the rollout started.
    pub from: String,
    /// waiting, updating, waiting for an operator, handing over (the Overseer), done, or failed.
    pub state: String,
    /// How it's moved: hosted, fly, binary or manual.
    #[serde(default)]
    pub method: String,
    /// For a manual step: the command to run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// The rollout this hex runs or last ran.
pub fn rollout() -> Option<Rollout> {
    ROLLOUT.lock().unwrap().clone()
}

fn update_rollout(f: impl FnOnce(&mut Rollout)) {
    if let Some(r) = ROLLOUT.lock().unwrap().as_mut() {
        f(r);
    }
}

fn set_step(id: &str, state: &str) {
    update_rollout(|r| {
        if let Some(step) = r.steps.iter_mut().find(|s| s.id == id) {
            step.state = state.into();
        }
    });
}

/// The release a rollout would install: the hosting service's offer on a hosted lattice,
/// otherwise the newest release the update check found.
pub async fn target_release(engine: &HexDBEngine, config: &UpdatesConfig) -> anyhow::Result<String> {
    if config.hosted() {
        return Ok(offer(engine, config).await?.version);
    }
    last_check().latest.ok_or_else(|| anyhow::anyhow!("no release check has succeeded yet (updates.check)"))
}

fn finish(state: &str, error: Option<String>) {
    update_rollout(|r| {
        r.state = state.into();
        r.error = error;
        r.finished = Some(jiff::Timestamp::now().as_millisecond());
    });
}

/// What the control service would install: the release it deploys.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Offer {
    pub version: String,
    #[serde(default)]
    pub image: String,
}

/// Ask the control service what it offers (no machine), or to update one machine.
async fn control(engine: &HexDBEngine, config: &UpdatesConfig, machine: Option<&str>) -> anyhow::Result<Offer> {
    let client = crate::crypt::http_client()
        .user_agent(concat!("HexDB/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .build()?;
    let url = format!("{}/update", config.control_url.trim_end_matches('/'));
    let request = match machine {
        None => client.get(&url),
        Some(id) => client.post(&url).json(&serde_json::json!({ "machine_id": id })),
    };
    let response = request
        .bearer_auth(config.control_token.trim())
        .header("x-hexdb-lattice", engine.config.network.lattice_name.as_str())
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        anyhow::bail!("the update service answered {}: {}", status, text.chars().take(300).collect::<String>());
    }
    Ok(response.json().await?)
}

static OFFER: Mutex<Option<(Instant, Offer)>> = Mutex::new(None);

/// What the control service would install now (asked at most once a minute).
pub async fn offer(engine: &HexDBEngine, config: &UpdatesConfig) -> anyhow::Result<Offer> {
    if !config.hosted() {
        anyhow::bail!("this lattice isn't hosted; install new releases as the manual's Upgrades section describes");
    }
    if let Some((at, offer)) = OFFER.lock().unwrap().as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return Ok(offer.clone());
        }
    }
    let offer = control(engine, config, None).await?;
    *OFFER.lock().unwrap() = Some((Instant::now(), offer.clone()));
    Ok(offer)
}

/// How each hex would be moved to `target`: its name, version, mover and (for a manual one)
/// the command an operator runs. On the Overseer.
pub async fn rollout_plan(engine: &HexDBEngine, config: &UpdatesConfig, target: &str) -> Vec<serde_json::Value> {
    let me = crate::network::discovery::local_identity(engine).await;
    let mut hexes: Vec<PeerHex> = engine.peers.lock().await.iter().filter(|p| p.status == "active").map(|p| p.hex.clone()).collect();
    hexes.push(me);
    hexes
        .iter()
        .map(|h| {
            let mover = mover_for(engine, config, h);
            serde_json::json!({
                "hex": h.name,
                "version": h.version,
                "needs_update": is_newer(target, &h.version),
                "method": format!("{:?}", mover).to_lowercase(),
                "runs_as": h.update_method,
                "command": (mover == Mover::Manual).then(|| manual_command(h, target)),
            })
        })
        .collect()
}

/// Start a rolling update to what the control service offers. Runs on the Overseer, in the background.
pub async fn start_rollout(engine: Arc<HexDBEngine>, config: UpdatesConfig, by: &str) -> anyhow::Result<Rollout> {
    if !engine.is_writable() {
        anyhow::bail!("only the Overseer runs a rolling update");
    }
    if rollout().is_some_and(|r| r.state == "running") {
        anyhow::bail!("a rolling update is already running");
    }
    let target = target_release(&engine, &config).await?;
    let me = crate::network::discovery::local_identity(&engine).await;
    let peers: Vec<_> = engine.peers.lock().await.clone();
    if let Some(lost) = peers.iter().find(|p| p.status != "active") {
        anyhow::bail!("{} isn't answering; bring it back (or remove it) before updating", lost.hex.name);
    }
    // Replicants first (they never lead), then Harvesters, then this Overseer.
    let mut hexes: Vec<_> = peers.iter().map(|p| p.hex.clone()).filter(|h| is_newer(&target, &h.version)).collect();
    hexes.sort_by_key(|h| (h.role != crate::network::discovery::ROLE_REPLICANT, h.name.clone()));
    if is_newer(&target, &me.version) {
        hexes.push(me.clone());
    }
    if hexes.is_empty() {
        anyhow::bail!("every hex already runs HexDB {} or later", target);
    }
    if config.hosted() {
        if let Some(h) = hexes.iter().find(|h| h.machine_id.is_empty()) {
            anyhow::bail!("{} doesn't report its machine, so it can't be updated from here", h.name);
        }
    }
    let rollout = Rollout {
        state: "running".into(),
        target: target.clone(),
        started_by: by.to_string(),
        started: jiff::Timestamp::now().as_millisecond(),
        finished: None,
        steps: hexes
            .iter()
            .map(|h| {
                let mover = mover_for(&engine, &config, h);
                RolloutStep {
                    hex: h.name.clone(),
                    id: h.id.clone(),
                    from: h.version.clone(),
                    state: "waiting".into(),
                    method: format!("{:?}", mover).to_lowercase(),
                    command: (mover == Mover::Manual).then(|| manual_command(h, &target)),
                }
            })
            .collect(),
        error: None,
    };
    *ROLLOUT.lock().unwrap() = Some(rollout.clone());
    let names: Vec<&str> = hexes.iter().map(|h| h.name.as_str()).collect();
    engine.audit(by, "update.started", &target, serde_json::json!({ "hexes": names })).await;
    info!("⬆️  Rolling update to HexDB {} started by {}: {}.", target, by, names.join(", "));
    tokio::spawn(run_rollout(engine, config, hexes, target));
    Ok(rollout)
}

async fn run_rollout(engine: Arc<HexDBEngine>, config: UpdatesConfig, hexes: Vec<PeerHex>, target: String) {
    let self_id = engine.id.to_string();
    for hex in &hexes {
        let result = if hex.id == self_id { update_self(&engine, &config, hex, &target).await } else { update_replica(&engine, &config, hex, &target).await };
        if let Err(e) = result {
            STEPPING_DOWN.store(false, AtomicOrdering::Relaxed);
            WITHDRAWN.store(false, AtomicOrdering::Relaxed);
            set_step(&hex.id, "failed");
            let message = format!("{}: {:#}", hex.name, e);
            warn!("❌ The rolling update to HexDB {} stopped at {}.", target, message);
            finish("failed", Some(message.clone()));
            engine.audit("system", "update.failed", &target, serde_json::json!({ "hex": hex.name, "error": message })).await;
            return;
        }
    }
    finish("done", None);
    engine.audit("system", "update.done", &target, serde_json::json!({})).await;
}

/// Ask for `hex` to be moved to `target` (it restarts on it); a manual hex isn't moved here.
async fn move_hex(engine: &HexDBEngine, config: &UpdatesConfig, hex: &PeerHex, target: &str, mover: Mover) -> anyhow::Result<()> {
    match mover {
        Mover::Hosted => control(engine, config, Some(&hex.machine_id)).await.map(|_| ()),
        Mover::Fly => crate::self_update::fly_update_machine(engine, &hex.machine_id, target).await,
        Mover::Binary => crate::self_update::ask_to_update(engine, hex, target).await,
        Mover::Manual => Ok(()),
    }
}

async fn update_replica(engine: &HexDBEngine, config: &UpdatesConfig, hex: &PeerHex, target: &str) -> anyhow::Result<()> {
    let mover = mover_for(engine, config, hex);
    if mover == Mover::Manual {
        set_step(&hex.id, "waiting for an operator");
        warn!("⬆️  {} needs a manual update to HexDB {}: {}", hex.name, target, manual_command(hex, target));
        engine.audit("system", "update.manual", &hex.name, serde_json::json!({ "version": target, "command": manual_command(hex, target) })).await;
    } else {
        set_step(&hex.id, "updating");
        info!("⬆️  Updating {} to HexDB {} ({:?}).", hex.name, target, mover);
        move_hex(engine, config, hex, target, mover).await?;
    }
    // Back, on the new version, and caught up (a new release can take a few minutes to start;
    // an operator, up to a day).
    let deadline = Instant::now() + if mover == Mover::Manual { Duration::from_secs(24 * 3600) } else { Duration::from_secs(15 * 60) };
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let back = engine.peers.lock().await.iter().any(|p| p.hex.id == hex.id && p.status == "active" && !is_newer(target, &p.hex.version));
        let caught_up = engine.replica_applied(&hex.id).is_some_and(|applied| engine.changes.published_seq().saturating_sub(applied) <= 100);
        if back && caught_up {
            set_step(&hex.id, "done");
            engine.audit("system", "update.hex", &hex.name, serde_json::json!({ "version": target })).await;
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!("it didn't come back on HexDB {} and catch up {}", target, if mover == Mover::Manual { "within a day" } else { "within 15 minutes" });
        }
    }
}

async fn update_self(engine: &HexDBEngine, config: &UpdatesConfig, me: &PeerHex, target: &str) -> anyhow::Result<()> {
    let mover = mover_for(engine, config, me);
    if mover == Mover::Manual {
        // Every other hex runs the release; the Overseer is last and an operator moves it.
        set_step(&me.id, "waiting for an operator");
        warn!("⬆️  This hex ({}) needs a manual update to HexDB {}: {}", me.name, target, manual_command(me, target));
        engine.audit("system", "update.manual", &me.name, serde_json::json!({ "version": target, "command": manual_command(me, target) })).await;
        return Ok(());
    }
    if engine.peers.lock().await.iter().any(|p| p.status == "active" && engine.in_my_group(&p.hex.id)) {
        set_step(&me.id, "handing over");
        step_down(engine, None).await?;
    }
    set_step(&me.id, "updating");
    info!("⬆️  Updating this hex ({}) to HexDB {}; it restarts on the new release.", me.name, target);
    engine.audit("system", "update.hex", &me.name, serde_json::json!({ "version": target, "self": true })).await;
    // Replacing the machine (or the binaries) ends this process; every other hex already
    // runs the new release, so the rollout is complete once the request is made.
    match mover {
        Mover::Binary => crate::self_update::update_this_hex(engine, target).await?,
        other => move_hex(engine, config, me, target, other).await?,
    }
    set_step(&me.id, "done");
    Ok(())
}

/// Hand the Overseer role to another hex: stop taking writes, wait until every
/// replica has applied everything, then stop being a candidate and ask the
/// lattice to elect someone else now rather than at its next discovery round.
/// The order matters: a replica elected before it caught up would lack the
/// last writes.
///
/// With `full_copy` (a hex's ID), only while that hex holds every slice: it's
/// asked again once writes have stopped, because what it said at the last
/// discovery round may be out of date (it was just giving slices back). Without
/// every slice it would have to collect the rest, with writes and queries
/// waiting, so this hex keeps its role instead.
async fn step_down(engine: &HexDBEngine, full_copy: Option<&str>) -> anyhow::Result<()> {
    STEPPING_DOWN.store(true, AtomicOrdering::Relaxed);
    // Writes already past the check finish committing.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // Every replica at the last change, with nothing committed since: then
        // they all hold exactly what this hex holds, and whichever is elected
        // continues the history from the very position the others are at.
        // The last change is the last sequence number assigned, not published: a
        // write still waiting for its WAL sync would otherwise be published after
        // the check, reach only the replicas still polling, and leave them ahead
        // of the new Overseer (so they'd copy everything again).
        let assigned = engine.stats().await.next_seq.saturating_sub(1);
        let head = engine.changes.published_seq();
        if head < assigned {
            if Instant::now() > deadline {
                anyhow::bail!("a write didn't finish committing within a minute, so this hex kept its role");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        // The hexes discovery lists, and any replica polling for changes that it
        // hasn't listed yet (one that just started): either could be elected or
        // must resume, so each must be at the head.
        // The Oracle isn't among them: it can't be elected and holds no user data.
        let mut replicas: Vec<String> =
            engine.peers.lock().await.iter().filter(|p| p.status == "active" && p.hex.role != crate::network::discovery::ROLE_ORACLE && engine.in_my_group(&p.hex.id)).map(|p| p.hex.id.clone()).collect();
        for id in engine.polling_replicas(Duration::from_secs(10)) {
            if !replicas.contains(&id) {
                replicas.push(id);
            }
        }
        let caught_up = replicas.iter().all(|id| engine.replica_applied(id).is_some_and(|applied| applied >= head));
        if caught_up && engine.changes.published_seq() == head {
            let Some(id) = full_copy else { break };
            crate::network::discovery::elect_now(engine).await;
            if !holds_every_slice(&engine.peers.lock().await, id, engine.owned_slices()) {
                anyhow::bail!("it no longer keeps every slice, so this hex kept its role");
            }
            // Nothing was committed while asking.
            if engine.changes.published_seq() == head {
                break;
            }
        }
        if Instant::now() > deadline {
            anyhow::bail!("the replicas didn't catch up within a minute, so this hex kept its role");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Discovery now shows this hex as a replicant; every hex re-elects.
    WITHDRAWN.store(true, AtomicOrdering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(5 * 60);
    loop {
        crate::network::discovery::elect_everywhere(engine).await;
        let elected = engine.peers.lock().await.iter().any(|p| p.status == "active" && p.hex.role == crate::network::discovery::ROLE_OVERSEER && engine.in_my_group(&p.hex.id));
        if elected && !engine.is_writable() {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!("no other hex took the Overseer role within 5 minutes");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// True if the hex with this ID is active and holds all of `owned`.
fn holds_every_slice(peers: &[crate::network::discovery::LatticeMember], id: &str, owned: crate::slicing::SliceMask) -> bool {
    peers.iter().any(|p| p.hex.id == id && p.status == "active" && (!p.hex.slicing || p.hex.slices_held & owned == owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_copy_is_an_active_hex_with_every_slice() {
        use crate::slicing::ALL_SLICES;
        let member = |status: &str, slicing: bool, held: u64| {
            let mut hex: PeerHex = serde_json::from_value(serde_json::json!({ "id": "A", "name": "a", "role": "Harvester", "lattice": "l", "ip": "x" })).unwrap();
            hex.slicing = slicing;
            hex.slices_held = held;
            vec![crate::network::discovery::LatticeMember { hex, last_seen: crate::clock::UtcTime::now(), status: status.into(), missed: 0 }]
        };
        assert!(holds_every_slice(&member("active", true, ALL_SLICES), "A", ALL_SLICES));
        assert!(!holds_every_slice(&member("active", true, ALL_SLICES >> 1), "A", ALL_SLICES), "one slice short");
        assert!(!holds_every_slice(&member("lost", true, ALL_SLICES), "A", ALL_SLICES));
        assert!(!holds_every_slice(&member("active", true, ALL_SLICES), "B", ALL_SLICES), "another hex");
        assert!(holds_every_slice(&member("active", true, 0b11), "A", 0b11), "every slice its partition owns");
        assert!(holds_every_slice(&member("active", false, 0), "A", ALL_SLICES), "without slicing every replica is a full copy");
    }

    #[test]
    fn the_release_email_shows_versions_and_notes() {
        let notes = "HexDB 2.8.0: updates from the admin UI.\n\n## Updates\n\n- **One button.** Every hex, one at a time.\n- Signed releases.\n";
        let html = release_email_html("lab", "2.8.0", "2.7.2", "https://github.com/dreaminhex/hexdb/releases/tag/v2.8.0", notes, None);
        assert!(html.contains("Read the release notes") && !html.contains("Open the Updates page"));
        let linked = release_email_html("lab", "2.8.0", "2.7.2", "https://github.com/dreaminhex/hexdb/releases/tag/v2.8.0", notes, Some("https://db.example.com/ui/updates"));
        assert!(linked.contains("https://db.example.com/ui/updates") && linked.contains("Open the Updates page"), "{}", linked);
        for expected in ["HexDB 2.8.0 is available", "This lattice runs 2.7.2", "What&#39;s new", "Updates", "One button. Every hex", "releases/tag/v2.8.0", "hexdb-logo.png"] {
            assert!(html.contains(expected), "missing {:?}", expected);
        }
        assert!(!html.contains("**"), "Markdown emphasis is stripped");
    }

    #[test]
    fn versions_compare_by_number_and_pre_release() {
        assert!(is_newer("2.2.0", "2.1.2"));
        assert!(is_newer("v2.10.0", "2.9.9"));
        assert!(!is_newer("2.1.2", "2.1.2"));
        assert!(!is_newer("2.1.2", "2.2.0"));
        assert!(is_newer("2.2.0", "2.2.0-rc.1"));
        assert!(!is_newer("2.2.0-rc.1", "2.2.0"));
        assert!(is_newer("3", "2.9"));
    }
}
