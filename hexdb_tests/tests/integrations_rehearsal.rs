//! The 3.2 release rehearsal (#95): an upgrade from the previous release keeps its
//! configuration and gains integrations; a throttled backlog survives the Overseer's
//! failover and posts each message once; a restore to a moment before a send holds
//! delivery until an administrator reconciles it, and reconciling doesn't post it twice.
//!
//! The upgrade runs when HEXDB_TEST_PREVIOUS_SERVER names the previous release's
//! `hexdb_api`; the restore when HEXDB_TEST_S3_ENDPOINT names an S3-compatible store (as
//! in tests/point_in_time.rs).

use anyhow::{bail, Result};
use hexdb_core::objstore::{ObjectStore, StoreConfig};
use hexdb_tests::{SimulatedSlack as Slack, SlackReply as Reply, TestOptions, TestServer, TEST_ENCRYPTION_KEY};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const INTEGRATIONS: &str = "\n[integrations]\nslack_hosts = [\"127.0.0.1\"]\nprivate_networks = true\n";

fn wait_until(timeout: Duration, what: &str, mut check: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if check()? {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn delivery(server: &TestServer) -> Result<Value> {
    let res = server.request(Method::GET, "/integrations/delivery/0?finished=true", None, &[])?;
    if !res.status.is_success() {
        bail!("delivery status returned {}: {}", res.status, res.body);
    }
    Ok(res.body)
}

fn unfinished(server: &TestServer) -> Result<Value> {
    let res = server.request(Method::GET, "/integrations/delivery/0", None, &[])?;
    if !res.status.is_success() {
        bail!("unfinished deliveries returned {}: {}", res.status, res.body);
    }
    Ok(res.body)
}

/// A Slack connection run as a reader of `tessellation`, and a rule posting each new
/// lead's company there.
fn notify_leads(server: &TestServer, slack: &Slack, tessellation: &str) -> Result<()> {
    server.user_with_roles("notifier", json!([{"name":"reader","tessellations":[tessellation]}]))?;
    let user = server.principal_ref("notifier")?;
    let connection = json!({
        "id":"slack", "name":"Slack", "provider":"slack", "account_id":"workspace", "owner":user, "principal_user_id":user,
        "credential":slack.webhook("rehearsal"), "destination_tessellations":[], "allowed_destinations":["sales"], "enabled":true
    });
    let res = server.request(Method::POST, "/integrations/connections", Some(&connection), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    let rule = json!({
        "id":"leads", "name":"New lead", "connection_id":"slack", "event":"document.created", "tessellations":[tessellation],
        "filter":{"status":"lead"}, "fields":["company"], "destination":"sales", "link":false, "enabled":true
    });
    let res = server.request(Method::POST, "/integrations/rules", Some(&rule), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    Ok(())
}

/// A configured lattice of the previous release, upgraded in place: alert channels,
/// plugins, users, keys, roles and documents keep working, and integrations start empty
/// and post only what is created after a rule exists.
#[test]
fn a_configured_previous_release_upgrades_in_place() -> Result<()> {
    let Ok(previous) = std::env::var("HEXDB_TEST_PREVIOUS_SERVER") else { return Ok(()) };
    let plugin_dir = tempfile::tempdir()?;
    std::fs::create_dir(plugin_dir.path().join("legacy"))?;
    std::fs::write(plugin_dir.path().join("legacy").join("plugin.toml"), "id = \"@test/legacy\"\nname = \"Legacy\"\n[webhook]\nurl = \"http://127.0.0.1:12345/hook\"\n")?;
    let registry = plugin_dir.path().join("plugins.json");
    let legacy_registry = json!({"@test/legacy":{"path":"./legacy","enabled":false}}).to_string();
    std::fs::write(&registry, &legacy_registry)?;
    let slack = Slack::start()?;
    let options = |bin: Option<std::path::PathBuf>| TestOptions {
        extra_toml: format!("\n[plugins]\nregistry = '{}'\n{INTEGRATIONS}", registry.display().to_string().replace('\\', "/")),
        server_bin: bin,
        ..Default::default()
    };
    // The previous release refuses settings it doesn't know: start it without [integrations].
    let mut server = TestServer::start_with(TestOptions {
        extra_toml: format!("\n[plugins]\nregistry = '{}'\n", registry.display().to_string().replace('\\', "/")),
        server_bin: Some(previous.into()),
        ..Default::default()
    })?;
    let before = server.request(Method::GET, "/health", None, &[])?.body["version"].clone();

    let alert = "https://hooks.slack.invalid/services/previous-alert-secret";
    let saved = server.request(Method::PUT, "/config", Some(&json!({"changes":{"alerts.chat.webhook_urls":alert}})), &[])?;
    assert_eq!(saved.status, 200, "{}", saved.body);
    let fingerprint = saved.body["lattice"]["alerts.chat.webhook_urls"]["fingerprint"].clone();
    let role = server.request(Method::POST, "/roles", Some(&json!({"name":"lead-reader","permissions":["read"]})), &[])?;
    assert!(role.status.is_success(), "{}", role.body);
    let existing = server.insert("crm", &json!({"status":"lead","company":"Before Upgrade Co"}))?;
    let reader = server.user_with_roles("lead-reader-1", json!([{"name":"lead-reader","tessellations":["crm"]}]))?;
    assert_eq!(server.request_as(Some(&reader), Method::GET, &format!("/crm/{existing}"), None, &[])?.status, 200);

    // Upgrade: the same data folder under this build.
    server.stop()?;
    server.set_options(options(None));
    server.launch()?;
    let after = server.request(Method::GET, "/health", None, &[])?.body["version"].clone();
    println!("upgraded {before} -> {after}");

    let config = server.request(Method::GET, "/config", None, &[])?.body;
    assert_eq!(config["lattice"]["alerts.chat.webhook_urls"]["fingerprint"], fingerprint, "the alert channel survives");
    assert!(!config.to_string().contains("previous-alert-secret"));
    assert_eq!(std::fs::read_to_string(&registry)?, legacy_registry, "the plugin registry is untouched");
    let plugins = server.request(Method::GET, "/plugins", None, &[])?.body;
    assert!(plugins["plugins"].as_array().unwrap().iter().any(|p| p["id"] == "@test/legacy" && p["state"] == "disabled"), "{plugins}");
    // The reader's key and role still work, and still only read.
    assert_eq!(server.request_as(Some(&reader), Method::GET, &format!("/crm/{existing}"), None, &[])?.status, 200);
    assert_eq!(server.request_as(Some(&reader), Method::POST, "/crm", Some(&json!({"status":"lead"})), &[])?.status, 403);
    assert_eq!(server.request_as(Some(&reader), Method::GET, "/integrations", None, &[])?.status, 403);

    // Integrations start empty; only a lead created after the rule posts.
    let status = delivery(&server)?;
    assert_eq!((status["status"]["outbox"].as_u64(), status["status"]["active"].as_u64()), (Some(0), Some(0)), "{status}");
    assert!(status["status"]["control"]["hold"].is_null(), "an upgrade isn't a restore: {status}");
    notify_leads(&server, &slack, "crm")?;
    server.patch("crm", &json!({"id":existing, "company":"Updated After Upgrade"}))?;
    server.insert("crm", &json!({"status":"lead","company":"After Upgrade Co"}))?;
    wait_until(Duration::from_secs(30), "the new lead's message", || Ok(slack.posted() == 1))?;
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(slack.messages().len(), 1, "{:?}", slack.messages());
    assert!(slack.messages()[0].contains("After Upgrade Co"));
    server.restart()?;
    assert_eq!(server.request(Method::GET, "/config", None, &[])?.body["lattice"]["alerts.chat.webhook_urls"]["fingerprint"], fingerprint);
    Ok(())
}

/// Three hexes with full copies. Slack throttles the first message for 30 seconds, so
/// three leads wait in the backlog when the Overseer is lost; the new Overseer posts
/// each of them once, at the time Slack asked for.
#[test]
fn a_throttled_backlog_survives_overseer_failover_and_posts_once() -> Result<()> {
    let ports = (0..3).map(|_| TestServer::free_port()).collect::<Result<Vec<_>>>()?;
    let hex = |i: usize, ram_mb: u64| TestOptions {
        lattice: Some(format!("rehearsal-{}", ports[0])),
        discovery_port: Some(ports[i]),
        peers: ports.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| format!("127.0.0.1:{p}")).collect(),
        ram_mb: Some(ram_mb),
        discovery_interval_seconds: Some(1),
        extra_toml: format!("\n[replication]\nslicing = false\n{INTEGRATIONS}"),
        ..Default::default()
    };
    let role = |s: &TestServer| -> Result<String> { Ok(s.request(Method::GET, "/status", None, &[])?.body["hex_type"].as_str().unwrap_or_default().to_string()) };
    let mut overseer = TestServer::start_with(hex(0, 8192))?;
    let replicas = [TestServer::start_with(hex(1, 4096))?, TestServer::start_with(hex(2, 2048))?];
    for r in &replicas {
        wait_until(Duration::from_secs(60), "the replicas to stream", || Ok(r.request(Method::GET, "/status", None, &[])?.body["replication"]["state"] == "streaming"))?;
    }

    let slack = Slack::start()?;
    notify_leads(&overseer, &slack, "crm")?;
    slack.then(&[Reply::Throttled(30)]);
    for company in ["One Co", "Two Co", "Three Co"] {
        overseer.insert("crm", &json!({"status":"lead","company":company}))?;
    }
    wait_until(Duration::from_secs(30), "the throttled backlog", || {
        let s = unfinished(&overseer)?["status"].clone();
        Ok(s["by_state"]["retry"] == 1 && s["by_state"]["pending"] == 2 && s["outbox"] == 0)
    })?;
    let throttled = Instant::now();
    // The 429 is committed after the in-flight marker. A replica that only saw
    // the marker must treat the outcome as unknown and cannot safely retry.
    // Exercise failover of a *replicated* retry, including its exact deadline.
    let backlog = unfinished(&overseer)?["deliveries"].clone();
    let rows = backlog.as_array().expect("active delivery list");
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|d| d["state"] == "retry" && d["last_error_code"] == "429"));
    wait_until(Duration::from_secs(15), "both replicas to apply the throttled deliveries", || {
        for replica in &replicas {
            if unfinished(replica)?["deliveries"] != backlog {
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    assert_eq!(slack.posted(), 0);

    let thrown = Instant::now();
    overseer.kill();
    let next = loop {
        if let Some(r) = replicas.iter().find(|r| role(r).is_ok_and(|role| role == "Overseer")) {
            break r;
        }
        assert!(thrown.elapsed() < Duration::from_secs(60), "no new Overseer");
        std::thread::sleep(Duration::from_millis(250));
    };
    wait_until(Duration::from_secs(90), "the backlog to drain on the new Overseer", || {
        let s = unfinished(next)?["status"].clone();
        let posted = slack.posted();
        assert!(posted == 0 || throttled.elapsed() >= Duration::from_secs(25), "posted before Retry-After elapsed");
        Ok(s["outbox"] == 0 && s["active"] == 0 && posted == 3)
    })?;
    std::thread::sleep(Duration::from_secs(2));
    let mut posted: Vec<String> = slack.messages().into_iter().filter(|m| !m.is_empty()).collect();
    posted.sort();
    posted.dedup();
    assert_eq!((slack.posted(), posted.len()), (3, 3), "each message once: {posted:?}");
    let history = delivery(next)?["deliveries"].as_array().cloned().unwrap_or_default();
    assert_eq!(history.iter().filter(|d| d["state"] == "delivered").count(), 3, "{history:?}");
    assert_eq!(history.iter().map(|d| d["attempts"].as_u64().unwrap_or(0)).sum::<u64>(), 4, "one 429 and three posts: {history:?}");
    Ok(())
}

fn store_config() -> Option<StoreConfig> {
    let endpoint = std::env::var("HEXDB_TEST_S3_ENDPOINT").ok()?;
    Some(StoreConfig {
        endpoint,
        bucket: "hexdb-pitr-tests".into(),
        region: "us-east-1".into(),
        access_key_id: std::env::var("HEXDB_TEST_S3_KEY").unwrap_or_else(|_| "rustfsadmin".into()),
        secret_access_key: std::env::var("HEXDB_TEST_S3_SECRET").unwrap_or_else(|_| "rustfsadmin".into()),
    })
}

fn wait_shipped(server: &TestServer, after: u64) -> Result<u64> {
    let mut through = 0;
    wait_until(Duration::from_secs(120), "shipping", || {
        let s = server.request(Method::GET, "/backups/continuous", None, &[])?.body;
        through = s["shipped_through"].as_u64().unwrap_or(0);
        Ok(through > after && s["last_base"].is_object())
    })?;
    Ok(through)
}

/// A lead is captured while Slack throttles it; after the chosen moment it is posted.
/// Restored to that moment, the lattice has the lead's delivery still waiting, but it
/// holds it: nothing posts until an administrator reconciles, and marking restored work
/// unknown turns it into a delivery to check rather than a second post.
#[test]
fn a_restore_to_before_a_send_holds_it_for_reconciliation() -> Result<()> {
    let Some(config) = store_config() else { return Ok(()) };
    tokio::runtime::Runtime::new()?.block_on(ObjectStore::new(config.clone())?.ensure_bucket())?;
    let prefix = format!("t-{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());
    let slack = Slack::start()?;
    let server = TestServer::start_with(TestOptions { extra_toml: INTEGRATIONS.into(), ..Default::default() })?;
    let changes = json!({
        "backup.continuous.enabled": true, "backup.continuous.endpoint": config.endpoint, "backup.continuous.bucket": config.bucket,
        "backup.continuous.prefix": prefix, "backup.continuous.access_key_id": config.access_key_id,
        "backup.continuous.secret_access_key": config.secret_access_key, "backup.continuous.max_lag_seconds": 10,
    });
    assert!(server.request(Method::PUT, "/config", Some(&json!({ "changes": changes })), &[])?.status.is_success());
    let through = wait_shipped(&server, 0)?;
    notify_leads(&server, &slack, "crm")?;
    slack.then(&[Reply::Throttled(3600)]);
    server.insert("crm", &json!({"status":"lead","company":"Restored Co"}))?;
    let mut waiting = Value::Null;
    wait_until(Duration::from_secs(30), "the throttled lead", || {
        waiting = unfinished(&server)?["deliveries"][0].clone();
        Ok(waiting["state"] == "retry")
    })?;
    let through = wait_shipped(&server, through)?;
    std::thread::sleep(Duration::from_millis(1500));
    let moment = jiff::Timestamp::now().as_millisecond();
    std::thread::sleep(Duration::from_millis(1500));

    // After the moment, an operator sends it now: Slack shows it.
    let id = waiting["id"].as_str().unwrap_or_default().to_string();
    for action in ["pause", "replay"] {
        let res = server.request(Method::POST, &format!("/integrations/delivery/0/{id}/{action}"), None, &[])?;
        assert_eq!(res.status, 200, "{}", res.body);
    }
    wait_until(Duration::from_secs(30), "the post", || Ok(slack.posted() == 1))?;
    wait_shipped(&server, through)?;
    drop(server);

    // Restored to the moment: the delivery is back to waiting, and held.
    let mut then = TestServer::start_with(TestOptions { extra_toml: INTEGRATIONS.into(), ..Default::default() })?;
    then.stop()?;
    std::fs::remove_dir_all(then.data_dir())?;
    let keys = hexdb_core::crypt::KeyRing::new(&hexdb_core::crypt::decode_encryption_key(TEST_ENCRYPTION_KEY)?, &[]);
    tokio::runtime::Runtime::new()?.block_on(hexdb_core::restore::restore(config.clone(), &prefix, Some(moment), &then.data_dir(), &keys))?;
    then.launch()?;
    let held = unfinished(&then)?;
    assert!(held["status"]["control"]["hold"]["reason"].is_string(), "{held}");
    assert_eq!(held["deliveries"][0]["id"], json!(id), "{held}");
    assert_eq!(held["deliveries"][0]["state"], "retry", "{held}");
    // Due or not, nothing posts while held, across a restart.
    let res = then.request(Method::POST, &format!("/integrations/delivery/0/{id}/pause"), None, &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    let res = then.request(Method::POST, &format!("/integrations/delivery/0/{id}/replay"), None, &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    then.restart()?;
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(slack.posted(), 1, "a held lattice posts nothing");

    // Reconciled as "may have been sent": a delivery to check, not a second post.
    let res = then.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"release_hold","restored":"mark_unknown","confirm":true})), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    let after = unfinished(&then)?;
    assert_eq!((after["deliveries"][0]["state"].as_str(), after["deliveries"][0]["last_error_code"].as_str()), (Some("outcome_unknown"), Some("restored")), "{after}");
    assert!(after["deliveries"][0]["recovery"].is_string(), "{after}");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(slack.posted(), 1, "reconciling doesn't resend");
    let audit = then.request(Method::GET, "/audit", None, &[])?.body.to_string();
    assert!(audit.contains("integration.delivery.release_hold"), "the reconciliation is audited");
    Ok(())
}
