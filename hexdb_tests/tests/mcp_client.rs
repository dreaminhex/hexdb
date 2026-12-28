// The outbound MCP client's transport, against a simulated server.
//
// The question behind most of these: whatever goes wrong, is a tool call sent once,
// and does the caller get a plain code instead of what the server said?

use hexdb_core::lattice_config::Secret;
use hexdb_core::mcp_client::{Connection, Failure, Limits, Reply, Target};
use hexdb_tests::mcp_mock::{text_result, tool, McpReply, SimulatedMcp, CURRENT};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

const OLDER: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

fn target(server: &SimulatedMcp) -> Target {
    Target { endpoint: server.url.parse().unwrap(), hosts: vec!["127.0.0.1".into()], credential: None, private_networks: true }
}

fn quick() -> Limits {
    Limits { connect: Duration::from_secs(1), total: Duration::from_secs(5), ..Limits::default() }
}

fn start(version: &str) -> SimulatedMcp {
    SimulatedMcp::start(version, vec![tool("read_item")], 50).unwrap()
}

fn arguments() -> Map<String, Value> {
    json!({ "id": "A-1" }).as_object().unwrap().clone()
}

async fn open(server: &SimulatedMcp) -> Connection {
    Connection::open(&target(server), quick()).await.unwrap()
}

/// Open a conversation and call the tool once.
async fn call(server: &SimulatedMcp) -> Result<Reply, Failure> {
    let mut connection = Connection::open(&target(server), quick()).await?;
    let result = connection.call("read_item", arguments()).await;
    connection.close().await;
    result
}

#[tokio::test]
async fn every_supported_revision_lists_and_calls() {
    for version in std::iter::once(CURRENT).chain(OLDER) {
        let server = start(version);
        server.queue(McpReply::Json(text_result("from json")));
        server.queue(McpReply::Sse(json!({ "resultType": "complete", "content": [{ "type": "text", "text": "from a stream" }], "structuredContent": { "status": "To Do" } })));
        let mut connection = open(&server).await;
        assert_eq!(connection.protocol_version(), version);
        let listing = connection.tools().await.unwrap();
        assert!(listing.complete);
        assert_eq!((listing.tools[0].name.as_str(), listing.tools[0].says_read_only), ("read_item", true));
        assert_eq!(listing.tools[0].input_schema["required"], json!(["id"]));
        assert_eq!(connection.call("read_item", arguments()).await.unwrap().text, ["from json"], "{version}");
        let streamed = connection.call("read_item", arguments()).await.unwrap();
        assert_eq!((streamed.text[0].as_str(), streamed.structured), ("from a stream", Some(json!({ "status": "To Do" }))), "{version}");
        connection.close().await;

        assert_eq!(server.count("tools/call"), 2, "{version}");
        assert_eq!(server.http_count("GET"), 0, "{version}: no stream of the server's own is opened");
        let requests = server.received();
        let sent = requests.iter().find(|r| r.method() == "tools/call").unwrap();
        assert_eq!(sent.headers["mcp-protocol-version"], version);
        assert_eq!(sent.body["params"]["arguments"], json!({ "id": "A-1" }));
        if version == CURRENT {
            assert_eq!(server.count("initialize"), 0);
            assert!(!sent.headers.contains_key("mcp-session-id"));
            assert_eq!((sent.headers["mcp-method"].as_str(), sent.headers["mcp-name"].as_str()), ("tools/call", "read_item"));
            // Nothing is offered that a server could ask us for.
            assert_eq!(sent.body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"], json!({}));
        } else {
            assert_eq!((server.count("initialize"), server.count("notifications/initialized")), (1, 1), "{version}");
            assert_eq!(server.http_count("DELETE"), 1, "{version}: the session is ended");
        }
    }
}

#[tokio::test]
async fn a_revision_we_do_not_speak_is_refused() {
    for version in ["2024-11-05", "2031-01-01"] {
        assert_eq!(Connection::open(&target(&start(version)), quick()).await.err(), Some(Failure::UnsupportedVersion), "{version}");
    }
}

#[tokio::test]
async fn long_tool_lists_are_paged_and_cut() {
    let tools = |n: usize| (0..n).map(|i| tool(&format!("tool_{i}"))).collect::<Vec<_>>();
    let list = |count: usize, page: usize| async move {
        let server = SimulatedMcp::start(CURRENT, tools(count), page).unwrap();
        let mut connection = open(&server).await;
        let listing = connection.tools().await;
        connection.close().await;
        (listing, server.count("tools/list"))
    };
    let (listing, pages) = list(25, 10).await;
    let listing = listing.unwrap();
    assert_eq!((listing.tools.len(), listing.complete, pages), (25, true, 3));
    // Ten pages at most, then two hundred tools at most; the caller is told.
    let (listing, pages) = list(25, 2).await;
    let listing = listing.unwrap();
    assert_eq!((listing.tools.len(), listing.complete, pages), (20, false, 10));
    let listing = list(250, 100).await.0.unwrap();
    assert_eq!((listing.tools.len(), listing.complete), (200, false));

    // Two tools with one name can't be told apart.
    let server = SimulatedMcp::start(CURRENT, vec![tool("same"), tool("same")], 50).unwrap();
    assert_eq!(open(&server).await.tools().await, Err(Failure::InvalidResponse));
}

#[tokio::test]
async fn a_tool_call_is_never_sent_twice() {
    let expired = || McpReply::Raw("404 Not Found", "content-type: application/json\r\n".into(), String::new());
    let busy = || McpReply::Raw("503 Service Unavailable", "retry-after: 0\r\n".into(), String::new());
    for version in [CURRENT, "2025-11-25"] {
        for reply in [McpReply::Drop, McpReply::DropMidStream, expired(), busy()] {
            let server = start(version);
            // If the call were sent again, it would succeed.
            server.queue(reply.clone());
            let result = call(&server).await;
            assert!(matches!(result, Err(Failure::Unavailable(_) | Failure::InvalidResponse)), "{version} {reply:?}: {result:?}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(server.count("tools/call"), 1, "{version} {reply:?}");
            assert_eq!(server.http_count("GET"), 0, "{version} {reply:?}: a broken answer isn't resumed");
            assert!(server.count("initialize") <= 1, "{version} {reply:?}: an expired session isn't replaced");
        }
    }
}

#[tokio::test]
async fn failures_are_told_apart() {
    let raw = |status, headers: &str, body: &str| McpReply::Raw(status, headers.into(), body.into());
    let json_type = "content-type: application/json\r\n";
    let deep = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}{}}}", "[".repeat(5_000), "]".repeat(5_000));
    let cases = [
        (raw("401 Unauthorized", "www-authenticate: Bearer realm=\"x\"\r\n", ""), Failure::Reauthorize),
        (raw("401 Unauthorized", json_type, "{\"message\":\"SERVER-SAID-THIS\"}"), Failure::Reauthorize),
        (raw("403 Forbidden", "content-type: text/plain\r\n", "SERVER-SAID-THIS"), Failure::Denied),
        (raw("403 Forbidden", "www-authenticate: Bearer error=\"insufficient_scope\"\r\n", ""), Failure::Denied),
        (raw("429 Too Many Requests", "retry-after: 7\r\n", ""), Failure::Throttled(7_000)),
        (raw("429 Too Many Requests", "", ""), Failure::Throttled(10_000)),
        (raw("429 Too Many Requests", "retry-after: 99999999\r\n", ""), Failure::Throttled(3_600_000)),
        (raw("500 Internal Server Error", "", "SERVER-SAID-THIS"), Failure::Unavailable("server_error")),
        (raw("302 Found", "location: http://127.0.0.1:1/elsewhere\r\n", ""), Failure::Blocked),
        (raw("200 OK", json_type, "{\"jsonrpc\": SERVER-SAID-THIS"), Failure::InvalidResponse),
        (raw("200 OK", "content-type: text/html\r\n", "<p>SERVER-SAID-THIS</p>"), Failure::InvalidResponse),
        (raw("200 OK", json_type, &deep), Failure::InvalidResponse),
        (McpReply::Json(json!({ "resultType": "complete", "content": [{ "type": "text", "text": "SERVER-SAID-THIS" }], "isError": true })), Failure::ToolError),
        (McpReply::Json(json!({ "resultType": "input_required", "inputRequests": {}, "requestState": "s" })), Failure::NeedsInput),
        (McpReply::Json(json!({ "resultType": "something_new", "content": [] })), Failure::InvalidResponse),
    ];
    for (reply, expected) in cases {
        let server = start(CURRENT);
        server.queue(reply.clone());
        let failure = call(&server).await.unwrap_err();
        assert_eq!(failure, expected, "{reply:?}");
        assert!(!format!("{failure:?} {}", failure.code()).contains("SERVER-SAID"), "{reply:?}");
        assert_eq!(server.count("tools/call"), 1, "{reply:?}");
    }
}

#[tokio::test]
async fn a_refused_credential_is_reported_before_any_call() {
    for headers in ["www-authenticate: Bearer resource_metadata=\"http://127.0.0.1:1/x\"\r\n", "content-type: text/plain\r\n"] {
        let server = start(CURRENT);
        server.always(McpReply::Raw("401 Unauthorized", headers.into(), "SERVER-SAID-THIS".into()));
        assert_eq!(call(&server).await, Err(Failure::Reauthorize));
        // Its metadata address isn't looked up, and nothing else is tried.
        assert_eq!(server.received().len(), 1);
    }
}

#[tokio::test]
async fn answers_over_the_limit_are_refused() {
    let big = "x".repeat(1024 * 1024 + 1);
    // One JSON body; many small events; more events than anything needs.
    for (reply, expected) in [(McpReply::Json(text_result(&big)), Failure::TooLarge), (McpReply::Flood(64 * 1024, 20), Failure::TooLarge), (McpReply::Flood(1, 1_500), Failure::TooLarge)] {
        let server = start(CURRENT);
        server.queue(reply);
        assert_eq!(call(&server).await, Err(expected));
    }
    // A stream within them is read to its result.
    let server = start(CURRENT);
    server.queue(McpReply::Flood(1024, 100));
    assert_eq!(call(&server).await.unwrap().text, ["after the flood"]);
}

#[tokio::test]
async fn one_deadline_covers_the_conversation() {
    let server = start(CURRENT);
    server.queue(McpReply::Stall(Duration::from_secs(5)));
    let started = Instant::now();
    let limits = Limits { total: Duration::from_millis(700), ..quick() };
    let mut connection = Connection::open(&target(&server), limits.clone()).await.unwrap();
    assert_eq!(connection.call("read_item", arguments()).await, Err(Failure::Timeout));
    // Time that has passed isn't given back to the next request.
    assert_eq!(connection.tools().await, Err(Failure::Timeout));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    connection.close().await;
    assert_eq!(server.count("tools/call"), 1);

    // A server that never answers the first question.
    server.always(McpReply::Stall(Duration::from_secs(5)));
    assert_eq!(Connection::open(&target(&server), limits).await.err(), Some(Failure::Timeout));
}

#[tokio::test]
async fn only_an_allowed_destination_is_called() {
    let server = start(CURRENT);
    let good = target(&server);
    let port = good.endpoint.port().unwrap();
    let blocked = [
        // Loopback over plain http, without the operator's leave.
        Target { private_networks: false, ..good.clone() },
        // https, but every form of an address that isn't public.
        Target { endpoint: format!("https://127.0.0.1:{port}/mcp").parse().unwrap(), private_networks: false, ..good.clone() },
        Target { endpoint: "https://[::1]/mcp".parse().unwrap(), hosts: vec!["[::1]".into()], private_networks: false, ..good.clone() },
        Target { endpoint: "https://[::ffff:10.0.0.1]/mcp".parse().unwrap(), hosts: vec!["[::ffff:a00:1]".into()], private_networks: false, ..good.clone() },
        // Not on the list, credentials in the address, a cloud metadata service.
        Target { hosts: vec!["mcp.example.com".into()], ..good.clone() },
        Target { endpoint: format!("http://user:pass@127.0.0.1:{port}/mcp").parse().unwrap(), ..good.clone() },
        Target { endpoint: "http://169.254.169.254/mcp".parse().unwrap(), hosts: vec!["169.254.169.254".into()], ..good.clone() },
    ];
    for target in blocked {
        assert_eq!(Connection::open(&target, quick()).await.err(), Some(Failure::Blocked), "{}", target.endpoint);
    }
    assert!(server.received().is_empty());

    // Allowed, but nothing is there.
    drop(server);
    let closed = Target { endpoint: "http://127.0.0.1:1/mcp".parse().unwrap(), ..good };
    assert!(matches!(Connection::open(&closed, quick()).await.err(), Some(Failure::Unavailable(_) | Failure::Timeout)));
}

#[tokio::test]
async fn the_credential_goes_only_in_its_header() {
    for version in [CURRENT, "2025-06-18"] {
        let server = start(version);
        let secret = Secret::from_env("mcp-secret-marker");
        let target = Target { credential: Some(secret), ..target(&server) };
        assert!(!format!("{target:?}").contains("mcp-secret-marker"));
        let mut connection = Connection::open(&target, quick()).await.unwrap();
        connection.call("read_item", arguments()).await.unwrap();
        connection.close().await;
        for request in server.received() {
            assert_eq!(request.headers["authorization"], "Bearer mcp-secret-marker", "{version} {}", request.method());
            assert!(!request.body.to_string().contains("mcp-secret-marker"));
        }
    }
}

/// The Atlassian demo's two reads, answered from the snapshot in the 3.3 specification.
/// The shape around the fields is ours: Atlassian doesn't document it, so this proves the
/// transport and the snapshot, not that Atlassian's server answers like this.
#[tokio::test]
async fn the_atlassian_snapshot_reads_back() {
    let snapshot: Value = serde_json::from_str(include_str!("../fixtures/mcp/atlassian-demo.json")).unwrap();
    let find = |list: &str, key: &str, value: &str| snapshot[list].as_array().unwrap().iter().find(|i| i[key] == value).unwrap().clone();
    let public: Vec<&Value> = snapshot["pairs"].as_array().unwrap().iter().filter(|p| p["publicEligible"] == true).collect();
    assert_eq!(public.len(), 1);
    let (issue, page) = (find("jira", "key", "KAN-7"), find("pages", "id", "425985"));
    assert_eq!((public[0]["issue"].as_str(), public[0]["page"].as_str()), (Some("KAN-7"), Some("425985")));

    let server = SimulatedMcp::start(CURRENT, vec![tool("getJiraIssue"), tool("getConfluenceContent")], 50).unwrap();
    server.queue(McpReply::Json(text_result(&issue.to_string())));
    server.queue(McpReply::Sse(text_result(&page.to_string())));
    let mut connection = open(&server).await;
    let read = |reply: Reply| serde_json::from_str::<Value>(&reply.text[0]).unwrap();
    let issue = read(connection.call("getJiraIssue", arguments()).await.unwrap());
    let page = read(connection.call("getConfluenceContent", arguments()).await.unwrap());
    assert_eq!((issue["summary"].as_str(), issue["status"].as_str()), (Some("Delayed payment confirmation"), Some("To Do")));
    assert_eq!(page["title"], "INC-1042 recovery");
    assert_eq!(page["body"], "1. Check the confirmation queue depth\n2. Verify the payment processor status\n");
    connection.close().await;
}
