//! Integration configuration is isolated, authorized and write-only for secrets.

use anyhow::Result;
use hexdb_tests::{SimulatedSlack as Slack, SlackReply as Reply, TestOptions, TestServer};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn wait_until(what: &str, mut check: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check()? {
        if Instant::now() > deadline {
            anyhow::bail!("timed out waiting for {}", what);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Partition 0's deliveries, unfinished or (`finished`) finished.
fn deliveries(server: &TestServer, finished: bool) -> Result<Vec<Value>> {
    let page = server.request(Method::GET, &format!("/integrations/delivery/0?finished={finished}"), None, &[])?;
    anyhow::ensure!(page.status == 200, "{}", page.body);
    Ok(page.body["deliveries"].as_array().cloned().unwrap_or_default())
}

/// The one delivery (unfinished or finished) once it reaches `state`.
fn delivery_in(server: &TestServer, state: &str) -> Result<Value> {
    let mut found = Value::Null;
    wait_until(&format!("a delivery to be {state}"), || {
        let all: Vec<Value> = deliveries(server, false)?.into_iter().chain(deliveries(server, true)?).collect();
        found = all.into_iter().find(|d| d["state"] == state).unwrap_or(Value::Null);
        Ok(!found.is_null())
    })?;
    Ok(found)
}

#[test]
fn connection_management_is_isolated_redacted_and_survives_restart() -> Result<()> {
    let plugin_dir = tempfile::tempdir()?;
    std::fs::create_dir(plugin_dir.path().join("legacy"))?;
    std::fs::write(plugin_dir.path().join("legacy").join("plugin.toml"), "id = \"@test/legacy\"\nname = \"Legacy\"\n[webhook]\nurl = \"http://127.0.0.1:12345/hook\"\n")?;
    let registry = plugin_dir.path().join("plugins.json");
    let legacy_registry = json!({"@test/legacy":{"path":"./legacy","enabled":false}}).to_string();
    std::fs::write(&registry, &legacy_registry)?;
    let slack = Slack::start()?;
    let mut server = TestServer::start_with(TestOptions {
        // The simulated Slack is on this machine: allow it, as a relay on a private network would be.
        extra_toml: format!(
            "\n[plugins]\nregistry = '{}'\n\n[integrations]\nslack_hosts = [\"127.0.0.1\"]\nprivate_networks = true\n",
            registry.display().to_string().replace('\\', "/")
        ),
        network_toml: "public_url = \"https://db.example\"".into(),
        ..Default::default()
    })?;
    let old_alert = "https://hooks.slack.invalid/services/old-alert-secret";
    let saved = server.request(Method::PUT, "/config", Some(&json!({"changes":{"alerts.chat.webhook_urls":old_alert}})), &[])?;
    assert_eq!(saved.status, 200, "{}", saved.body);
    let old_fingerprint = saved.body["lattice"]["alerts.chat.webhook_urls"]["fingerprint"].clone();

    let role = server.request(Method::POST, "/roles", Some(&json!({"name":"integration-operator","permissions":["integrations"]})), &[])?;
    assert_eq!(role.status, 201, "{}", role.body);
    let operator = server.user_with_roles("integration-operator", json!([{"name":"integration-operator"}]))?;
    let reader = server.user_with_roles("integration-reader", json!([{"name":"reader","tessellations":["crm0"]}]))?;
    let default_operator = server.user_with_roles("ordinary-operator", json!([{"name":"operator"}]))?;
    let mut credentials = Vec::new();
    let mut connections: Vec<Value> = Vec::new();
    for i in 0..4 {
        let tessellation = format!("crm{i}");
        let key = server.user_with_roles(&format!("source-{i}"), json!([{"name":"writer","tessellations":[tessellation]}]))?;
        let me = server.request_as(Some(&key), Method::GET, "/auth/me", None, &[])?.body;
        let id = me["user_id"].as_str().unwrap();
        let credential = if i < 2 { slack.webhook(&format!("channel-{i}-secret")) } else { format!("hubspot-token-{i}") };
        let body = json!({
            "id":format!("connection-{i}"), "name":format!("connection {i}"),
            "provider":if i < 2 {"slack"} else {"hubspot"}, "account_id":format!("account-{i}"),
            "owner":id, "principal_user_id":id, "credential":credential,
            "destination_tessellations":[format!("crm{i}")],
            "allowed_destinations":[format!("channel-{i}")], "enabled":true
        });
        let result = server.request(Method::POST, "/integrations/connections", Some(&body), &[])?;
        assert_eq!(result.status, 200, "{}", result.body);
        assert!(!result.body.to_string().contains(&credential));
        assert_eq!(result.body["revision"], 1);
        credentials.push(credential);
        connections.push(result.body);
    }
    for i in 0..4 {
        for j in i + 1..4 {
            assert_ne!(connections[i]["checkpoint_namespace"], connections[j]["checkpoint_namespace"]);
            assert_ne!(connections[i]["credential_ref"], connections[j]["credential_ref"]);
            assert_ne!(connections[i]["principal_user_id"], connections[j]["principal_user_id"]);
        }
    }
    assert_eq!(server.request_as(Some(&reader), Method::GET, "/integrations", None, &[])?.status, 403);
    assert_eq!(server.request_as(Some(&default_operator), Method::GET, "/integrations", None, &[])?.status, 403);
    assert_eq!(server.request_as(Some(&operator), Method::GET, "/integrations", None, &[])?.status, 200);

    // A Slack credential must be a Slack incoming webhook on an allowed host; the refusal
    // doesn't repeat it.
    let mut elsewhere = connections[0].clone();
    elsewhere["id"] = json!("connection-elsewhere");
    elsewhere["credential"] = json!("https://evil.example/services/T0/B0/elsewhere-secret");
    let refused = server.request(Method::POST, "/integrations/connections", Some(&elsewhere), &[])?;
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert!(!refused.body.to_string().contains("elsewhere-secret"), "{}", refused.body);

    // Delivery. A write to an unwatched tessellation captures nothing; a watched creation
    // that matches posts one message with the approved fields and a link to the document.
    server.insert("private-records", &json!({"secret":"unwatched-value"}))?;
    let rule = json!({
        "id":"new-leads", "name":"New <!channel> leads", "connection_id":"connection-0", "event":"document.created",
        "tessellations":["crm0"], "filter":{"status":"lead"}, "fields":["company"],
        "destination":"channel-0", "link":true, "enabled":true
    });
    let created = server.request(Method::POST, "/integrations/rules", Some(&rule), &[])?;
    assert_eq!(created.status, 200, "{}", created.body);
    server.insert("crm0", &json!({"status":"customer","company":"Skipped Co"}))?;
    let document_id = server.insert("crm0", &json!({"status":"lead","company":"Lead <@U1> Co","phone":"private-phone-value"}))?;
    let delivered = delivery_in(&server, "delivered")?;
    assert_eq!(slack.count(), 1);
    let text = slack.message(0)["text"].as_str().unwrap_or_default().to_string();
    assert_eq!(
        text,
        format!("*New &lt;!channel&gt; leads*\n*company*: Lead &lt;@U1&gt; Co\n<https://db.example/ui/documents?tessellation=crm0&id={document_id}|Open in HexDB>")
    );
    assert_eq!(slack.message(0)["unfurl_links"], false);
    // The management view shows neither the fields nor the document; it can't be faked.
    let page = server.request_as(Some(&operator), Method::GET, "/integrations/delivery/0?finished=true", None, &[])?;
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.body["status"]["capturing"][0]["tessellation"], "crm0", "{}", page.body);
    let id = delivered["id"].as_str().unwrap().to_string();
    let attempts = server.request_as(Some(&operator), Method::GET, &format!("/integrations/delivery/0/{id}/attempts"), None, &[])?;
    assert_eq!(attempts.body["attempts"].as_array().map(Vec::len), Some(1), "{}", attempts.body);
    let shown = format!("{}{}", page.body, attempts.body);
    for hidden in ["Lead", "private-phone-value", "unwatched-value", document_id.as_str(), "payload", "send_token", "channel-0-secret", "127.0.0.1"] {
        assert!(!shown.contains(hidden), "{hidden} in {shown}");
    }
    assert_eq!(server.request(Method::GET, "/integrations/delivery/1", None, &[])?.status, 421, "another partition's deliveries");
    assert_eq!(server.request_as(Some(&reader), Method::GET, "/integrations/delivery/0", None, &[])?.status, 403);
    assert_eq!(server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{id}/attempt"), Some(&json!({"outcome":"delivered"})), &[])?.status, 404);

    // An update, a rolled-back insert and a non-match post nothing.
    let res = server.request(Method::PATCH, &format!("/crm0/{document_id}"), Some(&json!({"company":"Changed Co"})), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    let tx = json!({ "operations": [
        { "op": "insert", "tessellation": "crm0", "data": { "status": "lead", "company": "Rolled Back Co" } },
        { "op": "patch", "tessellation": "crm0", "id": document_id, "data": { "company": "x" }, "if_match": { "status": "nope" } },
    ] });
    assert_eq!(server.request(Method::POST, "/transactions", Some(&tx), &[])?.status, 409);
    server.insert("crm0", &json!({"status":"customer","company":"Another Customer"}))?;

    // Throttled: retried when Slack says, then delivered; the next message is the second post.
    slack.then(&[Reply::Throttled(1)]);
    server.insert("crm0", &json!({"status":"lead","company":"Throttled Co"}))?;
    wait_until("the throttled lead to be delivered", || Ok(slack.count() == 3 && deliveries(&server, false)?.is_empty()))?;
    assert!(slack.messages().iter().all(|m| !m.contains("Changed Co") && !m.contains("Rolled Back") && !m.contains("Another Customer")));
    let throttled = deliveries(&server, true)?.into_iter().find(|d| d["attempts"] == 2).expect("two attempts");
    let attempts = server.request(Method::GET, &format!("/integrations/delivery/0/{}/attempts", throttled["id"].as_str().unwrap()), None, &[])?.body;
    assert_eq!(attempts["attempts"][0]["outcome"]["error_code"], "429", "{}", attempts);

    // An archived channel: a dead letter that says how to repair it; replayed, it posts.
    slack.then(&[Reply::Archived]);
    server.insert("crm0", &json!({"status":"lead","company":"Archived Co"}))?;
    let dead = delivery_in(&server, "dead_letter")?;
    assert_eq!(dead["last_error_code"], "channel_is_archived", "{}", dead);
    assert!(dead["recovery"].as_str().unwrap_or_default().contains("Unarchive"), "{}", dead);
    let dead_id = dead["id"].as_str().unwrap().to_string();
    let replayed = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{dead_id}/replay"), None, &[])?;
    assert_eq!((replayed.status.as_u16(), replayed.body["state"].as_str()), (200, Some("pending")), "{}", replayed.body);
    wait_until("the replayed message", || Ok(slack.count() == 5 && deliveries(&server, false)?.is_empty()))?;

    // Slack read the message and the connection dropped: it may have posted it. That's
    // outcome unknown, never resent on its own; a replay says it may post twice.
    slack.then(&[Reply::Close]);
    server.insert("crm0", &json!({"status":"lead","company":"Interrupted Co"}))?;
    let unknown = delivery_in(&server, "outcome_unknown")?;
    assert!(unknown["recovery"].as_str().unwrap_or_default().contains("can post it twice"), "{}", unknown);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(slack.count(), 6, "an ambiguous send isn't repeated");
    let unknown_id = unknown["id"].as_str().unwrap().to_string();
    let replayed = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{unknown_id}/replay"), None, &[])?;
    assert_eq!(replayed.status, 200, "{}", replayed.body);
    wait_until("the resent message", || Ok(slack.count() == 7 && deliveries(&server, false)?.is_empty()))?;
    assert_eq!(slack.message(5), slack.message(6), "the resend duplicates the message Slack may already show");

    // Pause, replay and discard a delivery that's waiting on Slack.
    slack.then(&[Reply::Throttled(3600), Reply::Throttled(3600)]);
    server.insert("crm0", &json!({"status":"lead","company":"Waiting Co"}))?;
    let waiting = delivery_in(&server, "retry")?;
    let waiting_id = waiting["id"].as_str().unwrap().to_string();
    assert!(waiting["recovery"].as_str().unwrap_or_default().contains("rate limiting"), "{}", waiting);
    let paused = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{waiting_id}/pause"), None, &[])?;
    assert_eq!((paused.status.as_u16(), paused.body["state"].as_str()), (200, Some("paused")), "{}", paused.body);
    let replayed = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{waiting_id}/replay"), None, &[])?;
    assert_eq!(replayed.status, 200, "{}", replayed.body);
    delivery_in(&server, "retry")?;
    let discarded = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{waiting_id}/discard"), None, &[])?;
    assert_eq!((discarded.status.as_u16(), discarded.body["state"].as_str()), (200, Some("discarded")), "{}", discarded.body);

    // Reconciling is an administrator's, and only when something is held or stopped; it
    // sends nothing.
    let sent = slack.count();
    let release = json!({"action":"release_hold","restored":"mark_unknown","confirm":true});
    assert_eq!(server.request_as(Some(&operator), Method::POST, "/integrations/delivery/0/reconcile", Some(&release), &[])?.status, 403);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"release_hold","confirm":true})), &[])?.status, 400);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"resume_capture","confirm":false})), &[])?.status, 400);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&release), &[])?.status, 409);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"resume_capture","confirm":true})), &[])?.status, 409);
    assert_eq!(slack.count(), sent);
    let audit = server.request(Method::GET, "/audit", None, &[])?.body.to_string();
    assert!(audit.contains("integration.delivery.replay") && audit.contains("integration.delivery.state"));
    assert!(audit.contains(r#""may_duplicate":true"#) || audit.contains(r#"\"may_duplicate\":true"#), "the audit records a replay that may duplicate");
    for hidden in ["Lead", "Interrupted Co", "channel-0-secret"] {
        assert!(!audit.contains(hidden), "{hidden} in the audit");
    }
    assert_eq!(server.request(Method::DELETE, "/integrations/rules/new-leads", None, &[])?.status, 204);

    let mut paused = connections[0].clone();
    paused["enabled"] = json!(false);
    let result = server.request_as(Some(&operator), Method::PUT, "/integrations/connections/connection-0", Some(&paused), &[])?;
    assert_eq!(result.status, 200, "{}", result.body);
    assert_eq!(result.body["revision"], 2);
    let mut changed_grant = result.body.clone();
    changed_grant["allowed_destinations"] = json!(["other-channel"]);
    assert_eq!(server.request_as(Some(&operator), Method::PUT, "/integrations/connections/connection-0", Some(&changed_grant), &[])?.status, 403);
    let mut rotated = result.body.clone();
    rotated["credential"] = json!(slack.webhook("rotated-secret"));
    let refused = server.request_as(Some(&operator), Method::PUT, "/integrations/connections/connection-0", Some(&rotated), &[])?;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(!refused.body.to_string().contains("rotated-secret"));
    let accepted = server.request(Method::PUT, "/integrations/connections/connection-0", Some(&rotated), &[])?;
    assert_eq!(accepted.status, 200, "{}", accepted.body);
    assert_eq!(accepted.body["revision"], 3);
    assert_ne!(accepted.body["credential_ref"], connections[0]["credential_ref"]);
    let untouched = server.request(Method::GET, "/integrations/connections/connection-1", None, &[])?;
    assert_eq!(untouched.body, connections[1]);

    let mut invalid = connections[1].clone();
    invalid["credential"] = json!({"value":credentials[1]});
    let rejected = server.request(Method::PUT, "/integrations/connections/connection-1", Some(&invalid), &[])?;
    assert_eq!(rejected.status, 400, "{}", rejected.body);
    assert!(!rejected.body.to_string().contains(&credentials[1]));
    let all = server.request(Method::GET, "/integrations", None, &[])?.body;
    let audit = server.request(Method::GET, "/audit", None, &[])?.body;
    let config = server.request(Method::GET, "/config", None, &[])?.body;
    for secret in credentials.iter().map(String::as_str).chain([old_alert, "rotated-secret"]) {
        assert!(!all.to_string().contains(secret));
        assert!(!audit.to_string().contains(secret));
        assert!(!config.to_string().contains(secret));
    }
    server.restart()?;
    let after = server.request(Method::GET, "/integrations/connections/connection-1", None, &[])?;
    assert_eq!(after.status, 200, "{}", after.body);
    assert_eq!(after.body, connections[1]);
    let config = server.request(Method::GET, "/config", None, &[])?.body;
    assert_eq!(config["lattice"]["alerts.chat.webhook_urls"]["fingerprint"], old_fingerprint);
    assert_eq!(std::fs::read_to_string(&registry)?, legacy_registry);
    let plugins = server.request(Method::GET, "/plugins", None, &[])?.body;
    assert!(plugins["plugins"].as_array().unwrap().iter().any(|plugin| plugin["id"] == "@test/legacy" && plugin["state"] == "disabled"));
    Ok(())
}

/// Posts one message to a real Slack channel. Opt-in: set HEXDB_TEST_SLACK_WEBHOOK to an
/// incoming webhook for a channel in a test workspace. The evidence printed is redacted:
/// the delivery's state, attempts and codes, never the webhook or the message.
#[test]
fn a_real_slack_channel_gets_the_message_when_configured() -> Result<()> {
    let Ok(webhook) = std::env::var("HEXDB_TEST_SLACK_WEBHOOK") else { return Ok(()) };
    let server = TestServer::start()?;
    let principal = server.user_with_roles("slack-smoke", json!([{"name":"reader","tessellations":["smoke"]}]))?;
    let id = server.request_as(Some(&principal), Method::GET, "/auth/me", None, &[])?.body["user_id"].as_str().unwrap_or_default().to_string();
    let connection = json!({
        "id":"smoke", "name":"Slack smoke test", "provider":"slack", "account_id":"test-workspace",
        "owner":id, "principal_user_id":id, "credential":webhook, "allowed_destinations":["smoke"], "enabled":true
    });
    let saved = server.request(Method::POST, "/integrations/connections", Some(&connection), &[])?;
    anyhow::ensure!(saved.status == 200, "the connection was refused ({})", saved.status);
    let rule = json!({
        "id":"smoke", "name":"HexDB Slack smoke test", "connection_id":"smoke", "event":"document.created",
        "tessellations":["smoke"], "filter":{}, "fields":["run"], "destination":"smoke", "enabled":true
    });
    assert_eq!(server.request(Method::POST, "/integrations/rules", Some(&rule), &[])?.status, 200);
    server.insert("smoke", &json!({"run": format!("hexdb_tests at {}", jiff::Timestamp::now())}))?;
    let mut finished = Value::Null;
    wait_until("the smoke message", || {
        finished = deliveries(&server, true)?.into_iter().next().unwrap_or(Value::Null);
        Ok(!finished.is_null())
    })?;
    println!("evidence: state={} attempts={} last_error_code={}", finished["state"], finished["attempts"], finished["last_error_code"]);
    assert_eq!(finished["state"], "delivered");
    Ok(())
}
