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

    let document_id = server.insert("private-records", &json!({"secret":"private-outbox-value"}))?;
    let delivery = server.request_as(Some(&operator), Method::GET, "/integrations/delivery", None, &[])?;
    assert_eq!(delivery.status, 200, "{}", delivery.body);
    let outbox = delivery.body["outbox"].as_array().unwrap();
    assert!(!outbox.is_empty());
    assert!(!delivery.body.to_string().contains("private-outbox-value"));
    assert!(!delivery.body.to_string().contains("private-records"));
    assert!(!delivery.body.to_string().contains(&document_id));
    assert!(outbox.iter().all(|record| record.get("committed_document").is_none()));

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
