//! Connections to external MCP servers and their stored credentials, through the API of
//! real servers, against simulated MCP servers on loopback.

use anyhow::{bail, Result};
use hexdb_tests::mcp_mock::{tool, SimulatedMcp, CURRENT};
use hexdb_tests::{ApiResponse, TestOptions, TestServer};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const CONNECTIONS: &str = "/integrations/mcp/connections";
/// In every secret these tests store, so one search finds any of them.
const MARK: &str = "SECRETMARK";

fn toml(mock: &SimulatedMcp) -> String {
    format!("\n[integrations]\nprivate_networks = true\nmcp_relay = \"{}\"\n", mock.url.trim_end_matches("/mcp"))
}

fn call(server: &TestServer, key: Option<&str>, method: Method, path: &str, body: Option<Value>) -> Result<ApiResponse> {
    server.request_as(Some(key.unwrap_or(server.token())), method, path, body.as_ref(), &[])
}

fn ok(server: &TestServer, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
    let res = call(server, None, method, path, body)?;
    assert!(res.status.is_success(), "{path}: {} {}", res.status, res.body);
    Ok(res.body)
}

fn allow(server: &TestServer) -> Result<()> {
    ok(server, Method::PUT, "/config", Some(json!({ "changes": { "integrations.mcp.enabled": true } }))).map(|_| ())
}

fn atlassian(server: &TestServer) -> Result<()> {
    let new = json!({ "id": "jira", "provider": "atlassian", "label": "Jira", "auth": "client_credentials", "roles": ["reader"] });
    let made = ok(server, Method::POST, CONNECTIONS, Some(new))?;
    assert_eq!((made["enabled"].as_bool(), made["revision"].as_u64()), (Some(false), Some(1)), "{made}");
    assert_eq!(made["endpoint"], "https://mcp.atlassian.com/v2/mcp");
    Ok(())
}

fn account(id: &str, secret: &str) -> Value {
    json!({ "kind": "client_credentials", "shared": true, "client_id": id, "client_secret": secret })
}

fn probe(server: &TestServer, id: &str) -> Result<Value> {
    ok(server, Method::POST, &format!("{CONNECTIONS}/{id}/test"), None)
}

/// No secret, and no access token, in anything the lattice shows or keeps.
fn assert_no_secret(server: &TestServer) -> Result<()> {
    let mut shown = vec![("log", server.log_tail(1_000_000))];
    for path in [
        CONNECTIONS, "/integrations/mcp/connections/jira", "/integrations/mcp/connections/jira/credential", "/audit?limit=1000", "/integrations", "/config", "/status", "/logs",
        "/_integrations_mcp_grants", "/_integrations_mcp_connections",
    ] {
        shown.push((path, server.request(Method::GET, path, None, &[])?.body.to_string()));
    }
    for tessellation in ["_integrations_mcp_grants", "_integrations_mcp_connections"] {
        shown.push((tessellation, server.request(Method::POST, &format!("/{tessellation}/_query"), Some(&json!({ "filter": {} })), &[])?.body.to_string()));
    }
    for (place, text) in shown {
        assert!(!text.contains(MARK) && !text.contains("access-token-"), "{place} shows a secret");
    }
    let (mut folders, mut read) = (vec![server.data_dir()], 0);
    while let Some(folder) = folders.pop() {
        // A running server may remove a folder in the meantime.
        let Ok(entries) = std::fs::read_dir(folder) else { continue };
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                folders.push(entry.path());
            } else if let Ok(bytes) = std::fs::read(entry.path()) {
                read += 1;
                assert!(!bytes.windows(MARK.len()).any(|w| w == MARK.as_bytes()), "{} holds a secret", entry.path().display());
            }
        }
    }
    assert!(read > 0);
    Ok(())
}

#[test]
fn a_service_account_is_sealed_exchanged_for_tokens_rotated_and_revoked() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    let (first, second) = (format!("{MARK}-one"), format!("{MARK}-two"));
    mock.require_account("client-1", &first, 3600);
    let mut server = TestServer::start_with(TestOptions { extra_toml: toml(&mock), ..Default::default() })?;
    atlassian(&server)?;
    let credential = format!("{CONNECTIONS}/jira/credential");

    // Off for the whole lattice until an administrator says otherwise: nothing is sent.
    let stored = ok(&server, Method::PUT, &credential, Some(account("client-1", &first)))?;
    assert_eq!((stored["version"].as_u64(), stored["state"].as_str(), stored["shared"].as_bool()), (Some(1), Some("connected"), Some(true)), "{stored}");
    assert_eq!(call(&server, None, Method::POST, &format!("{CONNECTIONS}/jira/test"), None)?.status, 403);
    assert!(mock.received().is_empty());
    allow(&server)?;

    // The ID and secret go to the token address, and only the token to the server.
    let result = probe(&server, "jira")?;
    assert_eq!((result["ok"].as_bool(), result["tools"].as_u64(), result["protocol_version"].as_str()), (Some(true), Some(1), Some(CURRENT)), "{result}");
    assert!(mock.received().iter().filter(|r| !r.path.ends_with("/token")).all(|r| r.path == "/atlassian/mcp" && r.headers.get("authorization").is_some_and(|h| h == "Bearer access-token-1")));
    // The token is used again while it lasts.
    probe(&server, "jira")?;
    assert_eq!((mock.token_requests(), mock.count("tools/call")), (1, 0));

    // Rotation takes effect on the next call; the old secret isn't used again.
    mock.require_account("client-1", &second, 3600);
    let stored = ok(&server, Method::PUT, &credential, Some(account("client-1", &second)))?;
    assert_eq!(stored["version"], 2, "{stored}");
    assert_eq!(probe(&server, "jira")?["ok"], true);
    assert_eq!(mock.token_requests(), 2);

    // A wrong secret: the provider quotes it back, and nobody sees that.
    ok(&server, Method::PUT, &credential, Some(account("client-1", &format!("{MARK}-wrong"))))?;
    let result = probe(&server, "jira")?;
    assert_eq!((result["ok"].as_bool(), result["code"].as_str()), (Some(false), Some("mcp_reauthorization_required")), "{result}");
    assert_eq!(ok(&server, Method::GET, &format!("{CONNECTIONS}/jira"), None)?["last_test"]["code"], "mcp_reauthorization_required");
    // A malformed one isn't quoted either.
    let refused = call(&server, None, Method::PUT, &credential, Some(json!({ "kind": "client_credentials", "shared": true, "client_id": "x", "client_secret": format!("{MARK} {MARK}") })))?;
    assert!(refused.status == 400 && !refused.body.to_string().contains(MARK), "{}", refused.body);
    let refused = call(&server, None, Method::PUT, &credential, Some(json!({ "kind": "client_credentials", "secret": MARK })))?;
    assert!(refused.status == 400 && !refused.body.to_string().contains(MARK), "{}", refused.body);

    // Stored: it survives a restart. The access token didn't, so a new one is asked for.
    ok(&server, Method::PUT, &credential, Some(account("client-1", &second)))?;
    server.flush()?;
    server.restart()?;
    assert_eq!(probe(&server, "jira")?["ok"], true);
    assert_eq!(mock.token_requests(), 4);
    assert_no_secret(&server)?;

    // Revoked: no call is made without a credential.
    assert_eq!(call(&server, None, Method::DELETE, &format!("{credential}?shared=true"), None)?.status, 204);
    let sent = mock.received().len();
    assert_eq!(probe(&server, "jira")?["code"], "mcp_reauthorization_required");
    assert_eq!(mock.received().len(), sent);
    let audit = server.request(Method::GET, "/audit?limit=1000", None, &[])?.body.to_string();
    for action in ["connection.create", "credential.create", "credential.replace", "credential.delete", "connection.test"] {
        assert!(audit.contains(&format!("integration.mcp.{action}")), "{action} isn't audited");
    }
    Ok(())
}

#[test]
fn a_token_about_to_expire_is_renewed_first() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    mock.require_account("client-1", "s", 30);
    let server = TestServer::start_with(TestOptions { extra_toml: toml(&mock), ..Default::default() })?;
    allow(&server)?;
    atlassian(&server)?;
    ok(&server, Method::PUT, &format!("{CONNECTIONS}/jira/credential"), Some(account("client-1", "s")))?;
    assert_eq!((probe(&server, "jira")?["ok"].as_bool(), probe(&server, "jira")?["ok"].as_bool()), (Some(true), Some(true)));
    assert_eq!(mock.token_requests(), 2);
    Ok(())
}

#[test]
fn who_may_set_up_use_and_see_connections() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("get_file")], 10)?;
    let server = TestServer::start_with(TestOptions { extra_toml: toml(&mock), ..Default::default() })?;
    allow(&server)?;
    ok(&server, Method::POST, "/roles", Some(json!({ "name": "integrator", "permissions": ["integrations"] })))?;
    let operator = server.user_with_roles("operator", json!([{ "name": "integrator" }]))?;
    let reader = server.user_with_roles("reader", json!([{ "name": "reader" }]))?;
    let outsider = server.user_with_roles("outsider", json!([{ "name": "writer" }]))?;
    let github = json!({ "id": "gh", "provider": "github", "label": "GitHub", "auth": "bearer", "roles": ["reader"] });
    let path = format!("{CONNECTIONS}/gh");
    let credential = format!("{path}/credential");

    // Only an administrator makes one, and only as the catalog allows.
    for key in [&operator, &reader] {
        assert_eq!(call(&server, Some(key), Method::POST, CONNECTIONS, Some(github.clone()))?.status, 403);
    }
    for (field, value) in [("endpoint", json!("https://elsewhere.example/mcp")), ("auth", json!("client_credentials")), ("provider", json!("unknown")), ("token", json!("x"))] {
        let mut bad = github.clone();
        bad[field] = value;
        assert_eq!(call(&server, None, Method::POST, CONNECTIONS, Some(bad))?.status, 400, "{field}");
    }
    ok(&server, Method::POST, CONNECTIONS, Some(github.clone()))?;
    assert_eq!(call(&server, None, Method::POST, CONNECTIONS, Some(github))?.status, 409);

    // A disabled connection takes no personal credentials, and nobody learns it's there.
    let mine = |token: &str| Some(json!({ "kind": "bearer", "token": token }));
    assert_eq!(call(&server, Some(&reader), Method::PUT, &credential, mine("reader-token"))?.status, 404);
    // Turning it on is the administrator's; turning it off is the operator's too.
    assert_eq!(call(&server, Some(&operator), Method::PATCH, &path, Some(json!({ "revision": 1, "enabled": true })))?.status, 403);
    ok(&server, Method::PATCH, &path, Some(json!({ "revision": 1, "enabled": true })))?;
    assert_eq!(call(&server, None, Method::PATCH, &path, Some(json!({ "revision": 1, "label": "Old" })))?.status, 409);
    assert_eq!(call(&server, Some(&operator), Method::PATCH, &path, Some(json!({ "revision": 2, "roles": ["writer"] })))?.status, 403);

    // A user with one of its roles stores their own; others can't, and only an
    // administrator stores the shared one.
    assert_eq!(call(&server, Some(&reader), Method::PUT, &credential, mine("reader-token"))?.status, 200);
    assert_eq!(call(&server, Some(&outsider), Method::PUT, &credential, mine("other-token"))?.status, 404);
    assert_eq!(call(&server, Some(&reader), Method::PUT, &credential, Some(json!({ "kind": "bearer", "token": "x", "shared": true })))?.status, 403);
    ok(&server, Method::PUT, &credential, Some(json!({ "kind": "bearer", "token": "admin-token", "shared": true })))?;
    let seen = |key: Option<&str>| -> Result<usize> { Ok(call(&server, key, Method::GET, &credential, None)?.body["credentials"].as_array().map_or(0, Vec::len)) };
    assert_eq!((seen(None)?, seen(Some(&reader))?, seen(Some(&outsider))?), (2, 1, 0));

    // The operator has no credential of their own, so the shared one is used.
    mock.require_token("admin-token");
    let result = call(&server, Some(&operator), Method::POST, &format!("{path}/test"), None)?.body;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(call(&server, Some(&reader), Method::POST, &format!("{path}/test"), None)?.status, 403);

    // A deleted user's credential goes with them; a deleted connection's go with it.
    ok(&server, Method::DELETE, "/users/reader", None)?;
    assert_eq!(seen(None)?, 1);
    assert_eq!(call(&server, Some(&operator), Method::DELETE, &path, None)?.status, 403);
    let revision = ok(&server, Method::GET, &path, None)?["revision"].clone();
    assert_eq!(call(&server, Some(&operator), Method::PATCH, &path, Some(json!({ "revision": revision, "enabled": false })))?.status, 200);
    assert_eq!(call(&server, None, Method::DELETE, &path, None)?.status, 204);
    assert_eq!(seen(None)?, 0);
    Ok(())
}

/// A credential given for one address is never sent to another.
#[test]
fn a_custom_servers_new_address_starts_without_credentials() -> Result<()> {
    let old = SimulatedMcp::start(CURRENT, vec![tool("read")], 10)?;
    let new = SimulatedMcp::start("2025-11-25", vec![tool("read")], 10)?;
    old.require_token("custom-token");
    let server = TestServer::start_with(TestOptions { extra_toml: "\n[integrations]\nprivate_networks = true\n".into(), ..Default::default() })?;
    allow(&server)?;
    let path = format!("{CONNECTIONS}/own");
    for bad in ["http://user:pass@127.0.0.1/mcp", "ftp://127.0.0.1/mcp", "not a url", "https://example.com/mcp#x"] {
        let res = call(&server, None, Method::POST, CONNECTIONS, Some(json!({ "id": "own", "provider": "custom", "label": "Own", "endpoint": bad, "auth": "bearer" })))?;
        assert_eq!(res.status, 400, "{bad}");
    }
    ok(&server, Method::POST, CONNECTIONS, Some(json!({ "id": "own", "provider": "custom", "label": "Own", "endpoint": old.url, "auth": "bearer" })))?;
    ok(&server, Method::PUT, &format!("{path}/credential"), Some(json!({ "kind": "bearer", "token": "custom-token", "shared": true })))?;
    ok(&server, Method::PATCH, &path, Some(json!({ "revision": 1, "enabled": true })))?;
    assert_eq!(probe(&server, "own")?["ok"], true);

    let moved = ok(&server, Method::PATCH, &path, Some(json!({ "revision": 2, "endpoint": new.url })))?;
    assert_eq!((moved["enabled"].as_bool(), &moved["last_test"]), (Some(false), &Value::Null), "{moved}");
    assert_eq!(probe(&server, "own")?["code"], "mcp_reauthorization_required");
    assert!(new.received().is_empty());
    Ok(())
}

/// The Oracle holds the sealed records but never opens one: asked to use a credential,
/// it hands the request to the Overseer, which makes the one call.
#[test]
fn the_oracle_leaves_credentials_to_the_overseer() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    mock.require_account("client-1", &format!("{MARK}-oracle"), 3600);
    // Where the Oracle would call if it made the call itself.
    let decoy = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let options = |i: usize, role: &str, mock: &SimulatedMcp| TestOptions {
        lattice: Some(format!("mcp-oracle-{}", ports[0])),
        discovery_port: Some(ports[i]),
        peers: vec![format!("127.0.0.1:{}", ports[1 - i])],
        role: Some(role.into()),
        discovery_interval_seconds: Some(1),
        extra_toml: toml(mock),
        ..Default::default()
    };
    let data = TestServer::start_with(options(0, "auto", &mock))?;
    let oracle = TestServer::start_with(options(1, "oracle", &decoy))?;
    allow(&data)?;
    atlassian(&data)?;
    ok(&data, Method::PUT, &format!("{CONNECTIONS}/jira/credential"), Some(account("client-1", &format!("{MARK}-oracle"))))?;

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // Its own copy of the sealed record has arrived.
        let res = oracle.request(Method::GET, &format!("{CONNECTIONS}/jira/credential"), None, &[])?;
        if res.body["credentials"].as_array().is_some_and(|c| c.len() == 1) {
            break;
        }
        if Instant::now() > deadline {
            bail!("the Oracle never got the connection: {}", res.body);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let result = probe(&oracle, "jira")?;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!((mock.token_requests(), mock.count("tools/list")), (1, 1));
    assert!(decoy.received().is_empty(), "the Oracle called a provider itself");
    assert_no_secret(&oracle)?;
    assert_no_secret(&data)
}
