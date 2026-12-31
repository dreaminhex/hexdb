//! Connections to external MCP servers and their stored credentials, through the API of
//! real servers, against simulated MCP servers on loopback.

use anyhow::{bail, Result};
use hexdb_tests::mcp_mock::{text_result, tool, McpReply, SimulatedMcp, CURRENT};
use hexdb_tests::{ApiResponse, TestOptions, TestServer};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const CONNECTIONS: &str = "/integrations/mcp/connections";
/// In every secret these tests store, so one search finds any of them.
const MARK: &str = "SECRETMARK";

fn toml(mock: &SimulatedMcp) -> String {
    format!(
        "\n[integrations]\nprivate_networks = true\nmcp_relay = \"{}\"\n",
        mock.url.trim_end_matches("/mcp")
    )
}

#[test]
fn only_the_oauth_callback_allows_its_own_script() -> Result<()> {
    let server = TestServer::start()?;
    let path = format!("/integrations/mcp/oauth/callback?code={MARK}&state={MARK}&iss=https%3A%2F%2Fissuer.example");
    let mut previous = String::new();
    for _ in 0..2 {
        let (status, headers, body) = server.get_bytes_as(None, &path, &[])?;
        assert_eq!(status, 200);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        assert_eq!(headers["cross-origin-opener-policy"], "same-origin");
        let html = String::from_utf8(body)?;
        assert!(!html.contains(MARK));
        let nonce = html.split_once("<script nonce=\"").unwrap().1.split_once('"').unwrap().0;
        assert!(nonce.len() >= 24 && nonce != previous);
        previous = nonce.to_owned();
        let policy = headers["content-security-policy"].to_str()?;
        assert!(policy.contains(&format!("script-src 'nonce-{nonce}';")));
        assert!(policy.contains("default-src 'none'") && !policy.contains("unsafe-inline"));
        assert!(html.contains("BroadcastChannel") && html.contains("hexdb-mcp-oauth"));
    }
    let (_, headers, _) = server.get_bytes_as(None, "/health", &[])?;
    assert_eq!(headers["content-security-policy"], "default-src 'none'; frame-ancestors 'none'");
    assert_no_secret(&server)
}

/// Manual smoke test. No account, customer data or hosted deployment is involved.
#[test]
#[ignore = "contacts the public Microsoft Learn MCP endpoint anonymously"]
fn anonymous_learn_smoke() -> Result<()> {
    let server = TestServer::start()?;
    allow(&server)?;
    let path = format!("{CONNECTIONS}/learn");
    let new = json!({"id":"learn","provider":"microsoft-learn","label":"Learn","auth":"none"});
    ok(&server, Method::POST, CONNECTIONS, Some(new))?;
    let test = probe(&server, "learn")?;
    println!("Learn probe protocol={} code={}", test["protocol_version"], test["code"]);
    anyhow::ensure!(test["ok"] == true, "Learn probe failed");
    let ops = reviewed(&server, &path)?;
    anyhow::ensure!(ops.as_array().is_some_and(|ops| ops.len()==1) && ops[0]["id"] == "learn.search");
    let policy = json!({"revision":1,"enabled":true,"calls_per_day":1,"operations":ops});
    ok(&server, Method::PATCH, &path, Some(policy))?;
    let read = json!({"operation":"learn.search","input":{"query":"Azure retry guidance"}});
    let found = ok(&server, Method::POST, &format!("{path}/read"), Some(read))?;
    let links = found["links"].as_array().map_or(0, Vec::len);
    println!("learn.search code={} official_links={links}", found["code"]);
    anyhow::ensure!(found["code"].is_null() && links > 0);
    Ok(())
}

#[test]
fn learn_demo_only_sends_the_fixed_query_and_respects_the_daily_cap() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![read_tool("microsoft_docs_search", &["query"])], 10)?;
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        security_toml: "demo_mode=true\n".into(),
        ..Default::default()
    })?;
    allow(&server)?;
    ok(
        &server,
        Method::POST,
        CONNECTIONS,
        Some(json!({"id":"learn","provider":"microsoft-learn","label":"Learn","auth":"none"})),
    )?;
    let path = format!("{CONNECTIONS}/learn");
    let ops = reviewed(&server, &path)?;
    ok(
        &server,
        Method::PATCH,
        &path,
        Some(json!({"revision":1,"enabled":true,"calls_per_day":1,"operations":ops})),
    )?;
    let search = |q: &str| {
        ok(
            &server,
            Method::POST,
            &format!("{path}/read"),
            Some(json!({"operation":"learn.search","input":{"query":q},"question":""})),
        )
    };
    assert_eq!(search("Azure retry guidance for an arbitrary project")?["code"], "mcp_argument_refused");
    let result = json!({"results":[{"title":"Transient faults","content":"retry","contentUrl":"https://learn.microsoft.com/retry?private=1"}]});
    mock.queue(McpReply::Json(text_result(&result.to_string())));
    let found = search("Azure retry guidance")?;
    assert_eq!(found["links"][0]["url"], "https://learn.microsoft.com/retry", "{found}");
    assert_eq!(search("Azure retry guidance")?["code"], "mcp_limit_reached");
    assert_eq!(mock.count("tools/call"), 1);
    Ok(())
}

#[test]
fn oauth_is_per_user_and_refreshes_before_use() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![read_tool("get_issue", &["id"])], 10)?;
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    allow(&server)?;
    ok(
        &server,
        Method::PUT,
        "/config",
        Some(json!({"changes":{"email.link_url":"https://local.example"}})),
    )?;
    let path = format!("{CONNECTIONS}/linear");
    let credentials = format!("{path}/credential");
    let create = json!({"id":"linear","provider":"linear","label":"Issues","roles":["reader"],"resources":["BUG-27"],"auth":"oauth"});
    ok(&server, Method::POST, CONNECTIONS, Some(create))?;
    let app = json!({"kind":"oauth","shared":true,"client_id":"test-app","client_secret":"SECRETMARK-app"});
    ok(&server, Method::PUT, &credentials, Some(app.clone()))?;
    ok(&server, Method::PATCH, &path, Some(json!({"revision":1,"enabled":true})))?;
    let bob = server.user_with_roles("bob", json!([{"name":"reader"}]))?;
    let start = ok(&server, Method::POST, &format!("{path}/oauth/start"), None)?;
    let url = reqwest::Url::parse(start["authorization_url"].as_str().unwrap())?;
    let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["scope"], "read");
    assert_eq!(params["redirect_uri"], "https://local.example/integrations/mcp/oauth/callback");
    assert!(!start.to_string().contains(MARK));
    let finish = json!({"code":"SECRETMARK-code","state":params["state"],"iss":mock.url.trim_end_matches("/mcp")});
    let end = format!("{path}/oauth/finish");
    assert_eq!(call(&server, Some(&bob), Method::POST, &end, Some(finish.clone()))?.status, 403);
    assert_eq!(mock.token_requests(), 0);
    let granted = ok(&server, Method::POST, &end, Some(finish.clone()))?;
    assert!(!granted.to_string().contains(MARK));
    assert_eq!(granted["shared"], false);
    assert_eq!(call(&server, None, Method::POST, &end, Some(finish))?.status, 403);
    assert_eq!(mock.token_requests(), 1);
    assert_eq!(probe(&server, "linear")?["ok"], true);
    assert_eq!(mock.token_requests(), 2);
    let list = ok(&server, Method::GET, &credentials, None)?;
    assert!(list["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["shared"] == false && g["version"] == 2));
    assert_eq!(call(&server, Some(&bob), Method::GET, &credentials, None)?.body["credentials"], json!([]));
    mock.require_token("revoked");
    assert_eq!(probe(&server, "linear")?["code"], "mcp_reauthorization_required");
    let sent = mock.received().len();
    assert_eq!(probe(&server, "linear")?["code"], "mcp_reauthorization_required");
    assert_eq!(mock.received().len(), sent);
    ok(&server, Method::PUT, &credentials, Some(app))?;
    assert_eq!(probe(&server, "linear")?["code"], "mcp_reauthorization_required");
    assert_eq!(mock.token_requests(), 2);
    assert_no_secret(&server)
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
        CONNECTIONS,
        "/integrations/mcp/connections/jira",
        "/integrations/mcp/connections/jira/credential",
        "/audit?limit=1000",
        "/integrations",
        "/config",
        "/status",
        "/logs",
        "/_integrations_mcp_grants",
        "/_integrations_mcp_connections",
    ] {
        shown.push((path, server.request(Method::GET, path, None, &[])?.body.to_string()));
    }
    for tessellation in ["_integrations_mcp_grants", "_integrations_mcp_connections"] {
        shown.push((
            tessellation,
            server
                .request(Method::POST, &format!("/{tessellation}/_query"), Some(&json!({ "filter": {} })), &[])?
                .body
                .to_string(),
        ));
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
                assert!(
                    !bytes.windows(MARK.len()).any(|w| w == MARK.as_bytes()),
                    "{} holds a secret",
                    entry.path().display()
                );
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
    let mut server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    atlassian(&server)?;
    let credential = format!("{CONNECTIONS}/jira/credential");

    // Off for the whole lattice until an administrator says otherwise: nothing is sent.
    let stored = ok(&server, Method::PUT, &credential, Some(account("client-1", &first)))?;
    assert_eq!(
        (stored["version"].as_u64(), stored["state"].as_str(), stored["shared"].as_bool()),
        (Some(1), Some("connected"), Some(true)),
        "{stored}"
    );
    assert_eq!(call(&server, None, Method::POST, &format!("{CONNECTIONS}/jira/test"), None)?.status, 403);
    assert!(mock.received().is_empty());
    allow(&server)?;

    // The ID and secret go to the token address, and only the token to the server.
    let result = probe(&server, "jira")?;
    assert_eq!(
        (result["ok"].as_bool(), result["tools"].as_u64(), result["protocol_version"].as_str()),
        (Some(true), Some(1), Some(CURRENT)),
        "{result}"
    );
    assert!(mock
        .received()
        .iter()
        .filter(|r| !r.path.ends_with("/token"))
        .all(|r| r.path == "/atlassian/mcp" && r.headers.get("authorization").is_some_and(|h| h == "Bearer access-token-1")));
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
    assert_eq!(
        (result["ok"].as_bool(), result["code"].as_str()),
        (Some(false), Some("mcp_reauthorization_required")),
        "{result}"
    );
    assert_eq!(
        ok(&server, Method::GET, &format!("{CONNECTIONS}/jira"), None)?["last_test"]["code"],
        "mcp_reauthorization_required"
    );
    // A malformed one isn't quoted either.
    let refused = call(
        &server,
        None,
        Method::PUT,
        &credential,
        Some(json!({ "kind": "client_credentials", "shared": true, "client_id": "x", "client_secret": format!("{MARK} {MARK}") })),
    )?;
    assert!(refused.status == 400 && !refused.body.to_string().contains(MARK), "{}", refused.body);
    let refused = call(
        &server,
        None,
        Method::PUT,
        &credential,
        Some(json!({ "kind": "client_credentials", "secret": MARK })),
    )?;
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
    for action in [
        "connection.create",
        "credential.create",
        "credential.replace",
        "credential.delete",
        "connection.test",
    ] {
        assert!(audit.contains(&format!("integration.mcp.{action}")), "{action} isn't audited");
    }
    Ok(())
}

#[test]
fn a_token_about_to_expire_is_renewed_first() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    mock.require_account("client-1", "s", 30);
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    allow(&server)?;
    atlassian(&server)?;
    ok(&server, Method::PUT, &format!("{CONNECTIONS}/jira/credential"), Some(account("client-1", "s")))?;
    assert_eq!(
        (probe(&server, "jira")?["ok"].as_bool(), probe(&server, "jira")?["ok"].as_bool()),
        (Some(true), Some(true))
    );
    assert_eq!(mock.token_requests(), 2);
    Ok(())
}

#[test]
fn who_may_set_up_use_and_see_connections() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("get_file")], 10)?;
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    allow(&server)?;
    ok(
        &server,
        Method::POST,
        "/roles",
        Some(json!({ "name": "integrator", "permissions": ["integrations"] })),
    )?;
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
    for (field, value) in [
        ("endpoint", json!("https://elsewhere.example/mcp")),
        ("auth", json!("client_credentials")),
        ("provider", json!("unknown")),
        ("token", json!("x")),
    ] {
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
    assert_eq!(
        call(&server, Some(&operator), Method::PATCH, &path, Some(json!({ "revision": 1, "enabled": true })))?.status,
        403
    );
    ok(&server, Method::PATCH, &path, Some(json!({ "revision": 1, "enabled": true })))?;
    assert_eq!(
        call(&server, None, Method::PATCH, &path, Some(json!({ "revision": 1, "label": "Old" })))?.status,
        409
    );
    assert_eq!(
        call(
            &server,
            Some(&operator),
            Method::PATCH,
            &path,
            Some(json!({ "revision": 2, "roles": ["writer"] }))
        )?
        .status,
        403
    );

    // A user with one of its roles stores their own; others can't, and only an
    // administrator stores the shared one.
    assert_eq!(call(&server, Some(&reader), Method::PUT, &credential, mine("reader-token"))?.status, 200);
    assert_eq!(call(&server, Some(&outsider), Method::PUT, &credential, mine("other-token"))?.status, 404);
    assert_eq!(
        call(
            &server,
            Some(&reader),
            Method::PUT,
            &credential,
            Some(json!({ "kind": "bearer", "token": "x", "shared": true }))
        )?
        .status,
        403
    );
    ok(
        &server,
        Method::PUT,
        &credential,
        Some(json!({ "kind": "bearer", "token": "admin-token", "shared": true })),
    )?;
    let seen = |key: Option<&str>| -> Result<usize> {
        Ok(call(&server, key, Method::GET, &credential, None)?.body["credentials"]
            .as_array()
            .map_or(0, Vec::len))
    };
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
    assert_eq!(
        call(
            &server,
            Some(&operator),
            Method::PATCH,
            &path,
            Some(json!({ "revision": revision, "enabled": false }))
        )?
        .status,
        200
    );
    assert_eq!(call(&server, None, Method::DELETE, &path, None)?.status, 204);
    assert_eq!(seen(None)?, 0);
    Ok(())
}

#[test]
fn custom_reads_require_an_explicit_argument_and_output_policy() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![tool("read_item"), tool("delete_item")], 10)?;
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    allow(&server)?;
    let path = format!("{CONNECTIONS}/custom");
    let made = ok(
        &server,
        Method::POST,
        CONNECTIONS,
        Some(json!({"id":"custom","provider":"custom","label":"Items","endpoint":mock.url,"auth":"none"})),
    )?;
    assert_eq!(made["operations"], json!([]));
    let mut ops = reviewed(&server, &path)?;
    assert_eq!(ops.as_array().unwrap().len(), 1);
    let patch = |revision: u64, ops: &Value| {
        call(
            &server,
            None,
            Method::PATCH,
            &path,
            Some(json!({"revision":revision,"enabled":true,"operations":ops})),
        )
    };
    assert_eq!(patch(1, &ops)?.status, 400);
    ops[0]["policy"] = json!({"argument":"id","values":["item-42"],"fields":["status"]});
    assert_eq!(patch(1, &ops)?.status, 200);
    let read = |input: Value| {
        ok(
            &server,
            Method::POST,
            &format!("{path}/read"),
            Some(json!({"operation":"custom.read_item","input":input})),
        )
    };
    for input in [json!({"id":"item-43"}), json!({"id":"item-42","include":"notes"})] {
        assert_eq!(read(input)?["code"], "mcp_argument_refused");
    }
    assert_eq!(mock.count("tools/call"), 0);
    mock.queue(McpReply::Json(text_result(&json!({"status":"ready","other":MARK}).to_string())));
    let input = json!({"id":"item-42"});
    let found = read(input.clone())?;
    assert_eq!(found["content"], json!({"status":"ready"}), "{found}");
    ops[0]["fingerprint"] = json!("0".repeat(32));
    assert_eq!(patch(2, &ops)?.status, 200);
    assert_eq!(read(input)?["code"], "mcp_tool_changed");
    assert_eq!(mock.count("tools/call"), 1);
    assert_no_secret(&server)
}

#[test]
fn revocation_during_a_read_discards_the_result() -> Result<()> {
    let mock = SimulatedMcp::start(CURRENT, vec![read_tool("get_latest_release", &["owner", "repo"])], 10)?;
    mock.require_token(MARK);
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    allow(&server)?;
    let path = format!("{CONNECTIONS}/release");
    let cred = format!("{path}/credential");
    ok(
        &server,
        Method::POST,
        CONNECTIONS,
        Some(json!({"id":"release","label":"Release","provider":"github","auth":"bearer","resources":["dreaminhex/hexdb"]})),
    )?;
    ok(&server, Method::PUT, &cred, Some(json!({"kind":"bearer","shared":true,"token":MARK})))?;
    let ops = reviewed(&server, &path)?;
    ok(&server, Method::PATCH, &path, Some(json!({"revision":1,"enabled":true,"operations":ops})))?;
    mock.queue(McpReply::SlowJson(
        Duration::from_secs(2),
        text_result(&json!({"tag_name":"v3.2.6"}).to_string()),
    ));
    let body = json!({"operation":"github.latest_release","input":{"repository":"dreaminhex/hexdb"}});
    std::thread::scope(|scope| -> Result<()> {
        let task = scope.spawn(|| ok(&server, Method::POST, &format!("{path}/read"), Some(body)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while mock.count("tools/call") == 0 {
            if Instant::now() > deadline {
                bail!("read did not reach mock");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ok(&server, Method::DELETE, &format!("{cred}?shared=true"), None)?;
        let result = task.join().unwrap()?;
        assert_eq!(result["code"], "mcp_reauthorization_required", "{result}");
        assert!(result["content"].is_null());
        Ok(())
    })?;
    assert_eq!(mock.count("tools/call"), 1);
    assert_no_secret(&server)
}

/// A credential given for one address is never sent to another.
#[test]
fn a_custom_servers_new_address_starts_without_credentials() -> Result<()> {
    let old = SimulatedMcp::start(CURRENT, vec![tool("read")], 10)?;
    let new = SimulatedMcp::start("2025-11-25", vec![tool("read")], 10)?;
    old.require_token("custom-token");
    let server = TestServer::start_with(TestOptions {
        extra_toml: "\n[integrations]\nprivate_networks = true\n".into(),
        ..Default::default()
    })?;
    allow(&server)?;
    let path = format!("{CONNECTIONS}/own");
    for bad in [
        "http://user:pass@127.0.0.1/mcp",
        "ftp://127.0.0.1/mcp",
        "not a url",
        "https://example.com/mcp#x",
        "http://example.com/mcp",
        "https://example.com/mcp?secret=bad",
    ] {
        let res = call(
            &server,
            None,
            Method::POST,
            CONNECTIONS,
            Some(json!({ "id": "own", "provider": "custom", "label": "Own", "endpoint": bad, "auth": "bearer" })),
        )?;
        assert_eq!(res.status, 400, "{bad}");
    }
    ok(
        &server,
        Method::POST,
        CONNECTIONS,
        Some(json!({ "id": "own", "provider": "custom", "label": "Own", "endpoint": old.url, "auth": "bearer" })),
    )?;
    ok(
        &server,
        Method::PUT,
        &format!("{path}/credential"),
        Some(json!({ "kind": "bearer", "token": "custom-token", "shared": true })),
    )?;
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
    ok(
        &data,
        Method::PUT,
        &format!("{CONNECTIONS}/jira/credential"),
        Some(account("client-1", &format!("{MARK}-oracle"))),
    )?;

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

fn read_tool(name: &str, args: &[&str]) -> Value {
    let mut tool = tool(name);
    let mut fields = json!({});
    for arg in args {
        fields[*arg] = json!({"type":"string"});
    }
    tool["inputSchema"] = json!({"type":"object","properties":fields,"required":args});
    tool
}

fn reviewed(server: &TestServer, path: &str) -> Result<Value> {
    let found = ok(server, Method::POST, &format!("{path}/discover"), None)?;
    assert_eq!(found["ok"], true, "{found}");
    let mut approved = Vec::new();
    for op in found["operations"].as_array().unwrap() {
        if op["state"] == "missing" && matches!(op["id"].as_str(), Some("jira.board" | "confluence.space")) {
            continue;
        }
        assert_eq!(op["state"], "new", "{op}");
        approved.push(json!({"id":op["id"], "fingerprint":op["fingerprint"]}));
    }
    Ok(json!(approved))
}

/// Exercise the management API and the same no-model preview used by Explore.
/// A simulated server offers an unrelated SQL tool alongside each preset.
#[test]
fn cloud_presets_only_send_reviewed_reads_and_return_selected_metadata() -> Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let cases: Vec<Value> = serde_json::from_str(include_str!("../fixtures/mcp/cloud-reads.json"))?;
    assert_eq!(cases.len(), 8);
    for case in cases {
        let provider = case["provider"].as_str().unwrap();
        let args: Vec<_> = case["arguments"].as_object().unwrap().keys().map(String::as_str).collect();
        let read = read_tool(case["tool"].as_str().unwrap(), &args);
        let mock = SimulatedMcp::start(CURRENT, vec![tool("execute_sql"), read], 1)?;
        let server = TestServer::start_with(TestOptions {
            extra_toml: toml(&mock),
            ..Default::default()
        })?;
        let catalog = ok(&server, Method::GET, "/integrations/mcp/providers", None)?;
        let presets = catalog["providers"].as_array().unwrap();
        assert_eq!(presets.len(), 16);
        let preset = presets.iter().find(|p| p["id"] == provider).unwrap();
        assert_eq!(preset["operations"][0]["id"], case["operation"]);
        assert_eq!(preset["requires_endpoint"] == true, case.get("endpoint").is_some());
        assert_eq!(preset["auth"][0], case["auth"]);
        let (field, resource) = case["input"].as_object().unwrap().iter().next().unwrap();
        let mut new = json!({"id":provider,"label":provider,"provider":provider,"auth":case["auth"]});
        if field != "query" {
            new["resources"] = json!([resource]);
        }
        if let Some(endpoint) = case.get("endpoint") {
            assert_eq!(call(&server, None, Method::POST, CONNECTIONS, Some(new.clone()))?.status, 400);
            new["endpoint"] = endpoint.clone();
        }
        let path = format!("{CONNECTIONS}/{provider}");
        let created = ok(&server, Method::POST, CONNECTIONS, Some(new))?;
        assert_eq!(created["enabled"], false);
        let (credential, auth) = match case["auth"].as_str().unwrap() {
            "none" => (None, None),
            "basic" => (
                Some(json!({"kind":"basic","shared":true,"client_id":"key","client_secret":MARK})),
                Some(format!("Basic {}", STANDARD.encode(format!("key:{MARK}")))),
            ),
            "client_credentials" => {
                mock.require_account("service", MARK, 3600);
                // Approval invalidates the token used for discovery.
                (Some(account("service", MARK)), Some("Bearer access-token-2".to_owned()))
            }
            "bearer" => {
                mock.require_token(MARK);
                (Some(json!({"kind":"bearer","shared":true,"token":MARK})), Some(format!("Bearer {MARK}")))
            }
            _ => unreachable!(),
        };
        if credential.is_some() {
            ok(&server, Method::PUT, &format!("{path}/credential"), credential)?;
        }
        ok(&server, Method::PUT, "/config", Some(json!({"changes":{"integrations.mcp.enabled":true,"ai.chat.enabled":true}})))?;
        let approvals = reviewed(&server, &path)?;
        assert_eq!(approvals.as_array().unwrap().len(), 1);
        assert_eq!(approvals[0]["id"], case["operation"]);
        let patch = json!({"revision":1,"operations":approvals,"enabled":true});
        ok(&server, Method::PATCH, &path, Some(patch))?;
        let status = ok(&server, Method::GET, "/ai/chat", None)?;
        assert_eq!(status["enabled"], false, "these previews require no AI provider");
        assert!(status.get("ai_provider").is_none());
        assert_eq!(status["mcp_connections"][0]["operations"], json!([case["operation"]]));
        assert_eq!(status["mcp_connections"][0]["state"], "ready");
        let mut body = json!({"operation":case["operation"],"input":case["input"]});
        let run = |body| ok(&server, Method::POST, &format!("{path}/read"), Some(body));
        let mut outside = body.clone();
        if field == "query" {
            outside["question"] = json!("unrelated question");
        } else {
            outside["input"][field] = json!("other");
        }
        assert_eq!(run(outside)?["code"], "mcp_argument_refused");
        body["input"]["sql"] = json!("SELECT 1");
        assert_eq!(run(body)?["code"], "mcp_argument_refused");
        assert_eq!(mock.count("tools/call"), 0);
        let mut result = text_result(&case["response"].to_string());
        if provider == "mongodb-atlas" {
            result = text_result(MARK);
            result["structuredContent"] = case["response"].clone();
        }
        if provider == "snowflake" {
            result.as_object_mut().unwrap().remove("resultType");
            mock.queue(McpReply::Sse(result));
        } else {
            mock.queue(McpReply::Json(result));
        }
        let preview = json!({"mcp_connection_id":provider,"preview_operation":case["operation"],"question":resource});
        let answer = ok(&server, Method::POST, "/ai/chat", Some(preview))?;
        assert_eq!(answer["preview"]["content"], case["expected"], "{provider}: {answer}");
        assert!(!answer.to_string().contains(MARK));
        assert_eq!(mock.count("tools/call"), 1);
        let received = mock.received();
        let sent = received.iter().find(|r| r.method() == "tools/call").unwrap();
        assert_eq!(sent.body["params"]["name"], case["tool"]);
        assert_eq!(sent.body["params"]["arguments"], case["arguments"]);
        assert_eq!(sent.headers.get("authorization"), auth.as_ref());
        for request in received.iter().filter(|r| !r.method().is_empty()) {
            assert_eq!(request.headers["user-agent"], concat!("HexDB/", env!("CARGO_PKG_VERSION")), "{provider} {}", request.method());
        }
        if provider == "snowflake" {
            // A successful HTTP response can carry no metadata. It must not
            // appear as a verified table with an empty column list.
            mock.queue(McpReply::Sse(json!({"content":[{"type":"text","text":""}],"isError":false})));
            let empty = run(json!({"operation":case["operation"],"input":case["input"]}))?;
            assert_eq!(empty["code"], "mcp_invalid_response");
            assert!(empty["content"].is_null());
            assert_eq!(mock.count("tools/call"), 2);
        }
        if provider == "mongodb-atlas" {
            mock.queue(McpReply::Json(text_result(&case["response"].to_string())));
            let again = run(json!({"operation":case["operation"],"input":case["input"]}))?;
            assert_eq!(again["content"], case["expected"]);
            assert_eq!(mock.token_requests(), 2, "the two reads should share the post-approval token");
        } else {
            assert_eq!(mock.token_requests(), 0);
        }
        if provider == "azure-cosmos-db" {
            let change = json!({"revision":2, "endpoint":"https://alternate.eastus.dbinference.azure.com/mcp/cosmosdb"});
            let updated = ok(&server, Method::PATCH, &path, Some(change))?;
            assert_eq!(updated["enabled"], false);
            assert_eq!(updated["operations"], json!([]));
            assert_eq!(probe(&server, provider)?["code"], "mcp_reauthorization_required");
        }
        if provider == "aws" {
            ok(&server, Method::PUT, "/config", Some(json!({"changes":{"ai.chat.enabled":false}})))?;
            assert!(ok(&server, Method::GET, "/ai/chat", None)?.get("mcp_connections").is_none());
        }
        assert_no_secret(&server)?;
    }
    Ok(())
}

#[test]
#[ignore = "contacts the public AWS Knowledge MCP endpoint anonymously"]
fn anonymous_aws_smoke() -> Result<()> {
    let server = TestServer::start()?;
    allow(&server)?;
    let path = format!("{CONNECTIONS}/aws");
    let new = json!({"id":"aws", "provider":"aws", "label":"AWS", "auth":"none"});
    ok(&server, Method::POST, CONNECTIONS, Some(new))?;
    let test = probe(&server, "aws")?;
    anyhow::ensure!(test["ok"] == true, "AWS probe failed: {}", test["code"]);
    let ops = reviewed(&server, &path)?;
    ok(&server, Method::PATCH, &path, Some(json!({"revision":1,"enabled":true,"calls_per_day":1,"operations":ops})))?;
    let read = json!({"operation":"aws.search","input":{"query":"S3 lifecycle rules"}});
    let result = ok(&server, Method::POST, &format!("{path}/read"), Some(read))?;
    let count = result["links"].as_array().map_or(0, Vec::len);
    println!("AWS protocol={} code={} official_links={count}", test["protocol_version"], result["code"]);
    anyhow::ensure!(result["code"].is_null() && count > 0);
    Ok(())
}

#[test]
fn the_incident_has_exactly_two_reads_and_no_browser_overrides() -> Result<()> {
    let mock = SimulatedMcp::start(
        CURRENT,
        vec![
            read_tool("getJiraIssue", &["cloudId", "issueIdOrKey"]),
            read_tool("getConfluenceContent", &["cloudId", "contentId"]),
            tool("search"),
        ],
        1,
    )?;
    mock.require_account("service", MARK, 3600);
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    allow(&server)?;
    atlassian(&server)?;
    let path = format!("{CONNECTIONS}/jira");
    let read = |op: &str, input: Value| ok(&server, Method::POST, &format!("{path}/read"), Some(json!({"operation":op,"input":input})));
    let cred = format!("{path}/credential");
    let discover = format!("{path}/discover");
    assert_eq!(ok(&server, Method::POST, &discover, None)?["code"], "mcp_reauthorization_required");
    ok(&server, Method::PUT, &cred, Some(account("service", MARK)))?;
    let approved = reviewed(&server, &path)?;
    assert_eq!(approved.as_array().unwrap().len(), 2);
    let cloud = "f4e70953-9c71-44c4-a22f-44596c690863";
    let scope = json!(["site:hexdb.atlassian.net", format!("cloud:{cloud}"), "jira:KAN-7", "confluence:294916/425985"]);
    let patch = json!({"revision":1,"enabled":true,"operations":approved,"resources":scope});
    let mut wrong_site = patch.clone();
    wrong_site["resources"][0] = json!("site:another.atlassian.net");
    assert_eq!(call(&server, None, Method::PATCH, &path, Some(wrong_site))?.status, 400);
    ok(&server, Method::PATCH, &path, Some(patch))?;
    assert_eq!(mock.count("tools/call"), 0);
    let sent = mock.received().len();
    for input in [
        json!({"issue":"KAN-23"}),
        json!({"issue":"KAN-7","cloudId":cloud}),
        json!({"issue":"KAN-7","fields":["comments"]}),
    ] {
        assert_eq!(read("jira.issue", input)?["code"], "mcp_argument_refused");
    }
    assert_eq!(read("confluence.page", json!({"page":"65958"}))?["code"], "mcp_argument_refused");
    assert_eq!(read("search", json!({}))?["code"], "mcp_operation_not_approved");
    assert_eq!(mock.received().len(), sent);

    let issue =
        json!({"cloudId":cloud,"key":"KAN-7","id":"10016","fields":{"summary":"Delayed payment confirmation","status":{"name":"To Do"},"comment":MARK}});
    let mut page = json!({"id":"425985","spaceId":"294916","title":"INC-1042 recovery","status":"current",
        "body":"1. Check the confirmation queue depth\n2. Verify the payment processor status","author":MARK});
    mock.queue(McpReply::Json(text_result(&issue.to_string())));
    mock.queue(McpReply::Sse(text_result(&page.to_string())));
    let jira = || read("jira.issue", json!({"issue":"KAN-7"}));
    let wiki = || read("confluence.page", json!({"page":"425985"}));
    let result = jira()?;
    assert_eq!(result["content"], json!({"status":"To Do"}), "{result}");
    let result = wiki()?;
    assert_eq!(
        result["content"],
        json!({"steps":["Check the confirmation queue depth","Verify the payment processor status"]}),
        "{result}"
    );
    let calls: Vec<_> = mock.received().into_iter().filter(|r| r.method() == "tools/call").collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].body["params"]["arguments"], json!({"cloudId":cloud,"issueIdOrKey":"KAN-7"}));
    assert_eq!(calls[1].body["params"]["arguments"], json!({"cloudId":cloud,"contentId":"425985"}));
    page["body"] = json!("1. Do something else");
    mock.queue(McpReply::Json(text_result(&page.to_string())));
    assert_eq!(wiki()?["code"], "mcp_invalid_response");
    mock.queue(McpReply::Raw("403 Forbidden", String::new(), MARK.into()));
    assert_eq!(jira()?["code"], "mcp_denied");
    mock.queue(McpReply::Json(json!({"resultType":"complete","content":[],"isError":true})));
    assert_eq!(wiki()?["code"], "mcp_tool_error");
    mock.queue(McpReply::Raw("429 Too Many Requests", "Retry-After: 30\r\n".into(), MARK.into()));
    assert_eq!(wiki()?["code"], "mcp_throttled");
    let sent = mock.received().len();
    assert_eq!(jira()?["code"], "mcp_throttled");
    assert_eq!(sent, mock.received().len());
    assert_no_secret(&server)
}

/// People know their site and which issues and pages they mean, not cloud and space IDs.
#[test]
fn an_atlassian_site_and_its_items_are_enough() -> Result<()> {
    let mock = SimulatedMcp::start(
        CURRENT,
        vec![
            read_tool("getJiraIssue", &["cloudId", "issueIdOrKey"]),
            read_tool("getConfluenceContent", &["cloudId", "contentId"]),
        ],
        10,
    )?;
    mock.require_account("service", MARK, 3600);
    let server = TestServer::start_with(TestOptions {
        extra_toml: toml(&mock),
        ..Default::default()
    })?;
    let new = |site: &str| json!({"id":"jira","provider":"atlassian","label":"Jira","auth":"client_credentials","resources":[format!("site:{site}"),"jira:KAN-7","confluence:425985"]});
    let create = |site: &str| call(&server, None, Method::POST, CONNECTIONS, Some(new(site)));
    // While external MCP is off, the site isn't asked either.
    assert_eq!(create("hexdb.atlassian.net")?.status, 403);
    assert_eq!(mock.received().len(), 0);
    allow(&server)?;
    for (site, sent) in [("missing.atlassian.net", 1), ("example.org", 1), ("127.0.0.1/x.atlassian.net", 1)] {
        assert_eq!(create(site)?.status, 400, "{site}");
        assert_eq!(mock.received().len(), sent, "{site}");
    }
    let made = ok(&server, Method::POST, CONNECTIONS, Some(new("hexdb.atlassian.net")))?;
    let cloud = "cloud:f4e70953-9c71-44c4-a22f-44596c690863";
    let scope = json!(["site:hexdb.atlassian.net", "jira:KAN-7", "confluence:425985", cloud]);
    assert_eq!(made["resources"], scope);
    let path = format!("{CONNECTIONS}/jira");
    ok(&server, Method::PUT, &format!("{path}/credential"), Some(account("service", MARK)))?;
    let approved = reviewed(&server, &path)?;
    let saved = ok(
        &server,
        Method::PATCH,
        &path,
        Some(json!({"revision":1,"enabled":true,"operations":approved,"resources":new("hexdb.atlassian.net")["resources"]})),
    )?;
    assert_eq!(saved["resources"], scope);
    let page = json!({"id":"425985","spaceId":"294916","title":"INC-1042 recovery","status":"current",
        "body":"1. Check the confirmation queue depth\n2. Verify the payment processor status"});
    mock.queue(McpReply::Json(text_result(&page.to_string())));
    let read = |page: &str| ok(&server, Method::POST, &format!("{path}/read"), Some(json!({"operation":"confluence.page","input":{"page":page}})));
    assert_eq!(read("425985")?["content"]["steps"].as_array().map(Vec::len), Some(2));
    assert_eq!(read("425986")?["code"], "mcp_argument_refused");
    assert_no_secret(&server)
}

#[test]
fn a_new_overseer_uses_the_replicated_grant_and_honors_revocation() -> Result<()> {
    let first = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    let next = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue")], 10)?;
    for mock in [&first, &next] {
        mock.require_account("service", MARK, 3600);
    }
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let options = |i: usize, mock: &SimulatedMcp| TestOptions {
        lattice: Some(format!("mcp-handover-{}", ports[0])),
        discovery_port: Some(ports[i]),
        peers: vec![format!("127.0.0.1:{}", ports[1 - i])],
        role: Some("auto".into()),
        discovery_interval_seconds: Some(1),
        extra_toml: toml(mock),
        ..Default::default()
    };
    let mut leader = TestServer::start_with(options(0, &first))?;
    let replica = TestServer::start_with(options(1, &next))?;
    allow(&leader)?;
    atlassian(&leader)?;
    let path = format!("{CONNECTIONS}/jira/credential");
    ok(&leader, Method::PUT, &path, Some(account("service", MARK)))?;
    assert_eq!(probe(&leader, "jira")?["ok"], true);
    let wait = |promoted: bool| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let role = replica.request(Method::GET, "/status", None, &[])?.body["hex_type"].clone();
            let credentials = replica.request(Method::GET, &path, None, &[])?.body;
            if credentials["credentials"][0]["version"] == 1 && role == if promoted { "Overseer" } else { "Harvester" } {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("replica never reached the expected grant and role: {role}");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    wait(false)?;
    assert!(next.received().is_empty());
    leader.stop()?;
    wait(true)?;
    assert_eq!(probe(&replica, "jira")?["ok"], true);
    assert_eq!((first.token_requests(), next.token_requests()), (1, 1));
    ok(&replica, Method::DELETE, &format!("{path}?shared=true"), None)?;
    let sent = next.received().len();
    assert_eq!(probe(&replica, "jira")?["code"], "mcp_reauthorization_required");
    assert_eq!(next.received().len(), sent);
    assert_no_secret(&replica)
}
