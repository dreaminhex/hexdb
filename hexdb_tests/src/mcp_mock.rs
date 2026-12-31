// A simulated MCP server on loopback, for the outbound MCP client's tests.
//
// It speaks the current protocol revision (no handshake) or an older one (`initialize`
// and a session), records every request, and answers `tools/call` from a script: well,
// badly, late or not at all. It can require a token, and issue them to a service account
// (`POST .../token`). No vendor account is involved.

use anyhow::Result;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

/// The revision with no handshake.
pub const CURRENT: &str = "2026-07-28";
const SESSION: &str = "mock-session-1";

/// How the server answers one `tools/call`.
#[derive(Clone, Debug)]
pub enum McpReply {
    /// The tool's result, as JSON.
    Json(Value),
    /// A successful but slow lookup, to exercise isolation from storage and role changes.
    SlowJson(Duration, Value),
    /// The same as an event stream, after a progress notification.
    Sse(Value),
    /// A raw HTTP answer: status line, extra headers (each ending in \r\n), body.
    Raw(&'static str, String, String),
    /// Close the connection without answering.
    Drop,
    /// Start an event stream with a resumable event, then close it before the result.
    DropMidStream,
    /// Say nothing for this long, then close.
    Stall(Duration),
    /// Progress notifications of this many bytes each, this many times, then the result.
    Flood(usize, usize),
}

/// A request as it arrived.
#[derive(Clone, Debug)]
pub struct McpRequest {
    pub http_method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

impl McpRequest {
    /// The JSON-RPC method, or "" for a request without one.
    pub fn method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }
}

pub struct SimulatedMcp {
    /// The endpoint: `http://127.0.0.1:<port>/mcp`.
    pub url: String,
    state: Arc<State>,
}

/// Who a server lets in.
#[derive(Default)]
struct Access {
    /// The bearer token MCP requests need, when set.
    token: Option<String>,
    /// The service account tokens are issued to: its ID, its secret, how long they last (s).
    account: Option<(String, String, u64)>,
    issued: usize,
}

struct State {
    access: Mutex<Access>,
    version: String,
    tools: Vec<Value>,
    page_size: usize,
    /// Answers to any request with this instead, when set.
    always: Mutex<Option<McpReply>>,
    script: Mutex<VecDeque<McpReply>>,
    received: Mutex<Vec<McpRequest>>,
}

/// A tool as `tools/list` describes it: one required string argument, `id`.
pub fn tool(name: &str) -> Value {
    json!({
        "name": name,
        "description": format!("Reads one item ({name})."),
        "inputSchema": { "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] },
        "annotations": { "readOnlyHint": true },
    })
}

/// A result with one text block.
pub fn text_result(text: &str) -> Value {
    json!({ "resultType": "complete", "content": [{ "type": "text", "text": text }], "isError": false })
}

impl SimulatedMcp {
    /// A server speaking `version`, offering `tools`, `page_size` of them at a time.
    pub fn start(version: &str, tools: Vec<Value>, page_size: usize) -> Result<SimulatedMcp> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let state = Arc::new(State {
            access: Mutex::default(),
            version: version.into(),
            tools,
            page_size,
            always: Mutex::new(None),
            script: Mutex::new(VecDeque::new()),
            received: Mutex::new(Vec::new()),
        });
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                thread::spawn(move || {
                    let _ = state.serve(stream);
                });
            }
        });
        Ok(SimulatedMcp { url, state })
    }

    /// Refuse MCP requests without this bearer token.
    pub fn require_token(&self, token: &str) {
        self.state.access.lock().unwrap().token = Some(token.into());
    }

    /// Issue tokens to this service account, and refuse MCP requests without the last one.
    pub fn require_account(&self, id: &str, secret: &str, expires_in: u64) {
        let mut access = self.state.access.lock().unwrap();
        access.account = Some((id.into(), secret.into(), expires_in));
        access.token = Some("none-issued-yet".into());
    }

    /// How many tokens were asked for.
    pub fn token_requests(&self) -> usize {
        self.received().iter().filter(|r| r.path.ends_with("/token") || r.path == "/delegate").count()
    }

    /// Answer the next `tools/call` like this (a plain result when nothing is queued).
    pub fn queue(&self, reply: McpReply) {
        self.state.script.lock().unwrap().push_back(reply);
    }

    /// Answer every request like this, whatever it is.
    pub fn always(&self, reply: McpReply) {
        *self.state.always.lock().unwrap() = Some(reply);
    }

    pub fn received(&self) -> Vec<McpRequest> {
        self.state.received.lock().unwrap().clone()
    }

    /// How many requests named this JSON-RPC method.
    pub fn count(&self, method: &str) -> usize {
        self.received().iter().filter(|r| r.method() == method).count()
    }

    /// How many requests used this HTTP method.
    pub fn http_count(&self, http_method: &str) -> usize {
        self.received().iter().filter(|r| r.http_method == http_method).count()
    }
}

impl State {
    fn modern(&self) -> bool {
        self.version == CURRENT
    }

    fn serve(&self, stream: TcpStream) -> Result<()> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut words = line.split(' ').map(str::to_string);
        let (http_method, path) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let mut body = vec![0; headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0)];
        reader.read_exact(&mut body)?;
        // A form is kept as a string.
        let body = serde_json::from_slice(&body).unwrap_or_else(|_| {
            if body.is_empty() {
                Value::Null
            } else {
                json!(String::from_utf8_lossy(&body))
            }
        });
        let request = McpRequest {
            http_method,
            path,
            headers,
            body,
        };
        self.received.lock().unwrap().push(request.clone());
        let mut out = reader.into_inner();
        let always = self.always.lock().unwrap().clone();
        if let Some(reply) = always {
            return self.reply(&mut out, &request, reply);
        }
        // Isolated OAuth metadata and grant server. No real identity is involved.
        let origin = format!("http://{}", request.headers.get("host").map_or("", String::as_str));
        if let Some(path) = request.path.strip_prefix("/.well-known/oauth-protected-resource") {
            return json_reply(
                &mut out,
                &json!({"resource":format!("{origin}{path}"),"authorization_servers":[origin]}).to_string(),
            );
        }
        if request.path == "/.well-known/oauth-authorization-server" {
            return json_reply(
                &mut out,
                &json!({"issuer":origin,"authorization_endpoint":format!("{origin}/authorize"),
                "token_endpoint":format!("{origin}/delegate"),"code_challenge_methods_supported":["S256"]})
                .to_string(),
            );
        }
        if request.path == "/delegate" && request.http_method == "POST" {
            let form = request.body.as_str().unwrap_or_default();
            let mut access = self.access.lock().unwrap();
            let refresh = form.contains("grant_type=refresh_token") && form.contains("refresh_token=SECRETMARK-refresh");
            let initial = form.contains("grant_type=authorization_code") && form.contains("code_verifier=") && form.contains("code=SECRETMARK-code");
            if !(initial || refresh) || !form.contains("client_id=test-app") || !form.contains("client_secret=SECRETMARK-app") || !form.contains("resource=") {
                return http(&mut out, "400 Bad Request", "", "SECRETMARK");
            }
            access.issued += 1;
            access.token = Some(format!("SECRETMARK-access-{}", access.issued));
            return json_reply(
                &mut out,
                &json!({"access_token":access.token,"token_type":"Bearer",
                "expires_in":if refresh {3600} else {10},"refresh_token":"SECRETMARK-refresh","scope":"read"})
                .to_string(),
            );
        }
        // Which cloud an Atlassian site is.
        if request.http_method == "GET" && request.path.contains("/tenant_info?site=") {
            if request.path.ends_with("=missing.atlassian.net") {
                return http(&mut out, "404 Not Found", "", "SECRETMARK");
            }
            return json_reply(&mut out, r#"{"cloudId":"f4e70953-9c71-44c4-a22f-44596c690863"}"#);
        }
        if request.http_method != "POST" {
            return http(&mut out, "405 Method Not Allowed", "", "");
        }
        if request.path.ends_with("/token") {
            return self.issue_token(&mut out, &request);
        }
        let expected = self.access.lock().unwrap().token.as_ref().map(|t| format!("Bearer {t}"));
        if expected.is_some_and(|expected| request.headers.get("authorization") != Some(&expected)) {
            // Quotes what it was sent, as a careless server might.
            let sent = request.headers.get("authorization").cloned().unwrap_or_default();
            return http(
                &mut out,
                "401 Unauthorized",
                "www-authenticate: Bearer\r\ncontent-type: text/plain\r\n",
                &format!("refused {sent}"),
            );
        }
        self.answer(&mut out, &request)
    }

    fn issue_token(&self, out: &mut TcpStream, request: &McpRequest) -> Result<()> {
        let mut access = self.access.lock().unwrap();
        let form = request.body.as_str().unwrap_or_default();
        let Some((id, secret, expires_in)) = access.account.clone() else {
            return http(out, "404 Not Found", "", "");
        };
        let valid = if request.path == "/mongodb-atlas/token" {
            use base64::{engine::general_purpose::STANDARD, Engine as _};
            let expected = format!("Basic {}", STANDARD.encode(format!("{id}:{secret}")));
            form == "grant_type=client_credentials" && request.headers.get("authorization") == Some(&expected)
        } else {
            form == format!("grant_type=client_credentials&client_id={id}&client_secret={secret}")
        };
        if !valid {
            return http(
                out,
                "401 Unauthorized",
                "content-type: application/json\r\n",
                &json!({ "error": "invalid_client", "error_description": form }).to_string(),
            );
        }
        access.issued += 1;
        let token = format!("access-token-{}", access.issued);
        access.token = Some(token.clone());
        json_reply(
            out,
            &json!({ "access_token": token, "token_type": "Bearer", "expires_in": expires_in }).to_string(),
        )
    }

    fn answer(&self, out: &mut TcpStream, request: &McpRequest) -> Result<()> {
        let id = &request.body["id"];
        if !self.modern() {
            // An older server knows only its own session.
            let in_session = request.headers.get("mcp-session-id").map(String::as_str) == Some(SESSION);
            if request.method() == "initialize" {
                let result = json!({ "protocolVersion": self.version, "capabilities": { "tools": {} }, "serverInfo": { "name": "mock", "version": "1" }, "instructions": "SERVER-SAID-THIS" });
                return http(
                    out,
                    "200 OK",
                    &format!("content-type: application/json\r\nmcp-session-id: {SESSION}\r\n"),
                    &rpc(id, result),
                );
            }
            if !in_session {
                return http(
                    out,
                    "400 Bad Request",
                    "content-type: text/plain\r\n",
                    "Bad Request: no valid session ID provided",
                );
            }
        }
        match request.method() {
            "server/discover" if self.modern() => {
                let result = json!({
                    "resultType": "complete", "supportedVersions": [self.version], "capabilities": { "tools": {} },
                    "_meta": { "io.modelcontextprotocol/serverInfo": { "name": "mock", "version": "1" } }, "instructions": "SERVER-SAID-THIS",
                    "ttlMs": 0, "cacheScope": "private",
                });
                json_reply(out, &rpc(id, result))
            }
            method if method.starts_with("notifications/") => http(out, "202 Accepted", "", ""),
            "tools/list" => {
                let start = request.body["params"]["cursor"]
                    .as_str()
                    .and_then(|c| c.strip_prefix("page-"))
                    .and_then(|c| c.parse::<usize>().ok())
                    .unwrap_or(0);
                let end = (start + self.page_size).min(self.tools.len());
                let mut result = json!({ "resultType": "complete", "tools": self.tools[start..end], "ttlMs": 0, "cacheScope": "private" });
                if end < self.tools.len() {
                    result["nextCursor"] = json!(format!("page-{end}"));
                }
                json_reply(out, &rpc(id, result))
            }
            "tools/call" => {
                let reply = self.script.lock().unwrap().pop_front().unwrap_or_else(|| McpReply::Json(text_result("ok")));
                self.reply(out, request, reply)
            }
            _ => http(
                out,
                "404 Not Found",
                "content-type: application/json\r\n",
                &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } }).to_string(),
            ),
        }
    }

    fn reply(&self, out: &mut TcpStream, request: &McpRequest, reply: McpReply) -> Result<()> {
        let id = &request.body["id"];
        let progress = |message: &str| {
            format!(
                "data: {}\n\n",
                json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": 1, "progress": 1, "message": message } })
            )
        };
        const STREAM: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        match reply {
            McpReply::SlowJson(delay, result) => {
                thread::sleep(delay);
                json_reply(out, &rpc(id, result))
            }
            McpReply::Json(result) => json_reply(out, &rpc(id, result)),
            McpReply::Sse(result) => {
                write!(out, "{STREAM}: keep-alive\n\n{}data: {}\n\n", progress("working"), rpc(id, result))?;
                Ok(())
            }
            McpReply::Raw(status, headers, body) => http(out, status, &headers, &body),
            McpReply::Drop => Ok(()),
            McpReply::DropMidStream => {
                // Declares more than it sends, so the end is a broken connection, not an end.
                write!(
                    out,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 100000\r\nconnection: close\r\n\r\nid: event-1\nretry: 1\n{}",
                    progress("working")
                )?;
                Ok(())
            }
            McpReply::Stall(time) => {
                thread::sleep(time);
                Ok(())
            }
            McpReply::Flood(size, times) => {
                out.write_all(STREAM.as_bytes())?;
                let event = progress(&"x".repeat(size));
                for _ in 0..times {
                    out.write_all(event.as_bytes())?;
                }
                write!(out, "data: {}\n\n", rpc(id, text_result("after the flood")))?;
                Ok(())
            }
        }
    }
}

fn rpc(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn json_reply(out: &mut TcpStream, body: &str) -> Result<()> {
    http(out, "200 OK", "content-type: application/json\r\n", body)
}

fn http(out: &mut TcpStream, status: &str, headers: &str, body: &str) -> Result<()> {
    write!(
        out,
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}
