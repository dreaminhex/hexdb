//! Integration configuration is isolated, authorized and write-only for secrets.

use anyhow::Result;
use hexdb_tests::{TestOptions, TestServer};
use reqwest::Method;
use serde_json::{json, Value};

#[test]
fn connection_management_is_isolated_redacted_and_survives_restart() -> Result<()> {
    let plugin_dir = tempfile::tempdir()?;
    std::fs::create_dir(plugin_dir.path().join("legacy"))?;
    std::fs::write(plugin_dir.path().join("legacy").join("plugin.toml"), "id = \"@test/legacy\"\nname = \"Legacy\"\n[webhook]\nurl = \"http://127.0.0.1:12345/hook\"\n")?;
    let registry = plugin_dir.path().join("plugins.json");
    let legacy_registry = json!({"@test/legacy":{"path":"./legacy","enabled":false}}).to_string();
    std::fs::write(&registry, &legacy_registry)?;
    let mut server = TestServer::start_with(TestOptions {
        extra_toml: format!("\n[plugins]\nregistry = '{}'\n", registry.display().to_string().replace('\\', "/")),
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
        let credential = if i < 2 { format!("https://hooks.slack.invalid/services/channel-{i}/secret") } else { format!("hubspot-token-{i}") };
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

    // Delivery: a write to an unwatched tessellation captures nothing; a watched creation
    // becomes one pending delivery (no Slack adapter until 3.2's Slack step), whose
    // management view shows neither the captured fields nor the source document.
    server.insert("private-records", &json!({"secret":"unwatched-value"}))?;
    let rule = json!({
        "id":"new-leads", "name":"New leads", "connection_id":"connection-0", "event":"document.created",
        "tessellations":["crm0"], "filter":{"status":"lead"}, "fields":["company"],
        "destination":"channel-0", "enabled":true
    });
    let created = server.request(Method::POST, "/integrations/rules", Some(&rule), &[])?;
    assert_eq!(created.status, 200, "{}", created.body);
    server.insert("crm0", &json!({"status":"customer","company":"Skipped Co"}))?;
    let document_id = server.insert("crm0", &json!({"status":"lead","company":"Lead Co","phone":"private-phone-value"}))?;
    let mut delivery = Value::Null;
    for _ in 0..100 {
        let page = server.request_as(Some(&operator), Method::GET, "/integrations/delivery/0", None, &[])?;
        assert_eq!(page.status, 200, "{}", page.body);
        delivery = page.body;
        if delivery["status"]["outbox"] == 0 && delivery["deliveries"].as_array().is_some_and(|d| !d.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let deliveries = delivery["deliveries"].as_array().unwrap().clone();
    assert_eq!(deliveries.len(), 1, "{}", delivery);
    assert_eq!(deliveries[0]["state"], "pending", "{}", delivery);
    assert_eq!(deliveries[0]["rule_id"], "new-leads");
    assert_eq!(delivery["status"]["capturing"][0]["tessellation"], "crm0", "{}", delivery);
    let text = delivery.to_string();
    for hidden in ["Lead Co", "private-phone-value", "unwatched-value", document_id.as_str(), "payload", "send_token"] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
    let id = deliveries[0]["id"].as_str().unwrap();
    assert_eq!(server.request(Method::GET, "/integrations/delivery/1", None, &[])?.status, 421, "another partition's deliveries");
    assert_eq!(server.request_as(Some(&reader), Method::GET, "/integrations/delivery/0", None, &[])?.status, 403);
    // Provider outcomes can't be submitted through the API.
    assert_eq!(server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{id}/attempt"), Some(&json!({"outcome":"delivered"})), &[])?.status, 404);
    let paused = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{id}/pause"), None, &[])?;
    assert_eq!((paused.status.as_u16(), paused.body["state"].as_str()), (200, Some("paused")), "{}", paused.body);
    let replayed = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{id}/replay"), None, &[])?;
    assert_eq!((replayed.status.as_u16(), replayed.body["state"].as_str()), (200, Some("pending")), "{}", replayed.body);
    let attempts = server.request_as(Some(&operator), Method::GET, &format!("/integrations/delivery/0/{id}/attempts"), None, &[])?;
    assert_eq!((attempts.status.as_u16(), attempts.body["attempts"].as_array().map(Vec::len)), (200, Some(0)), "{}", attempts.body);
    let discarded = server.request_as(Some(&operator), Method::POST, &format!("/integrations/delivery/0/{id}/discard"), None, &[])?;
    assert_eq!((discarded.status.as_u16(), discarded.body["state"].as_str()), (200, Some("discarded")), "{}", discarded.body);
    let finished = server.request_as(Some(&operator), Method::GET, "/integrations/delivery/0?finished=true", None, &[])?;
    assert_eq!(finished.body["deliveries"][0]["state"], "discarded", "{}", finished.body);
    // Reconciling is an administrator's, and only when something is held or stopped.
    let release = json!({"action":"release_hold","restored":"mark_unknown","confirm":true});
    assert_eq!(server.request_as(Some(&operator), Method::POST, "/integrations/delivery/0/reconcile", Some(&release), &[])?.status, 403);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"release_hold","confirm":true})), &[])?.status, 400);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"resume_capture","confirm":false})), &[])?.status, 400);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&release), &[])?.status, 409);
    assert_eq!(server.request(Method::POST, "/integrations/delivery/0/reconcile", Some(&json!({"action":"resume_capture","confirm":true})), &[])?.status, 409);
    let audit = server.request(Method::GET, "/audit", None, &[])?.body.to_string();
    assert!(audit.contains("integration.delivery.replay") && audit.contains("integration.delivery.state"));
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
    rotated["credential"] = json!("https://hooks.slack.invalid/services/rotated/secret");
    let refused = server.request_as(Some(&operator), Method::PUT, "/integrations/connections/connection-0", Some(&rotated), &[])?;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(!refused.body.to_string().contains("rotated/secret"));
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
    for secret in credentials.iter().map(String::as_str).chain([old_alert, "rotated/secret"]) {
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
