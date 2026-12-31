// HexDB Core MCP client: one conversation with one server
//
// The protocol itself (requests, sessions, which revision a server speaks) is the
// official Rust SDK's, `rmcp`. Everything about the network is decided here:
//
//   where      https only, a host on the caller's list, every address it resolves to
//              public (see `crate::egress`), the connection pinned to those addresses,
//              redirects never followed
//   how long   one deadline for the whole conversation, name lookup included
//   how much   a limit on each answer, whether it's one JSON body or an event stream
//   how often  a tool call is sent once. Each call gets one permit, which its request
//              uses up; whatever the SDK or the server does next, a second request for
//              it is refused here, before the network. The SDK's own ways to try again
//              (reopening a broken stream, starting an expired session over) are off too.
//
// Servers on the current revision (2026-07-28) have no handshake or session; older
// ones (2025-03-26 to 2025-11-25) need both. The SDK asks `server/discover` first and
// falls back to `initialize` when the server doesn't know it. The older transport with
// a separate event stream (2024-11-05) isn't supported.
//
// A server's requests to us (sampling, elicitation, file system roots) aren't offered,
// and an answer that asks for input is refused.
//
// What a server sends never reaches a log or an error: a `Failure` is a fixed code,
// and the SDK's log lines, which quote servers, are dropped (see `crate::logging`).

use crate::egress;
use crate::lattice_config::Secret;
use futures::StreamExt;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::Url;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig, ClientJsonRpcMessage, ClientRequest, ContentBlock, ErrorCode, ErrorData, Implementation, JsonObject,
    PaginatedRequestParams, ProtocolVersion, ResultType,
};
use rmcp::service::{ClientInitializeError, ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService, ServiceError};
use rmcp::transport::common::client_side_sse::{BoxedSseResponse, NeverRetry};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransport, StreamableHttpClientTransportConfig, StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// The revisions HexDB speaks: the current one, then those with a handshake.
const CURRENT: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const NEWEST_WITH_HANDSHAKE: ProtocolVersion = ProtocolVersion::V_2025_11_25;
const SUPPORTED: [ProtocolVersion; 4] = [CURRENT, NEWEST_WITH_HANDSHAKE, ProtocolVersion::V_2025_06_18, ProtocolVersion::V_2025_03_26];
/// Most of an error answer that is read (only to tell an old server from a broken one).
const MAX_ERROR_BODY: usize = 8 * 1024;
/// Most events in one streamed answer.
const MAX_EVENTS: usize = 1_000;
/// How long ending a conversation may take (an older server's session is deleted).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest wait a server may ask for, in ms, and the wait when it doesn't say.
const MAX_RETRY_AFTER_MS: u64 = 3_600_000;
const DEFAULT_RETRY_AFTER_MS: u64 = 10_000;

/// Why a conversation failed. Holds nothing the server said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The address isn't one HexDB may call, or the server answered with a redirect.
    Blocked,
    /// 401: the credential is missing, wrong, revoked or expired.
    Reauthorize,
    /// 403: the credential doesn't allow this.
    Denied,
    /// 429, and how long to wait (ms).
    Throttled(u64),
    /// The deadline passed.
    Timeout,
    /// The server couldn't be reached, failed, or stopped mid-answer (which).
    Unavailable(&'static str),
    /// The server speaks no protocol revision HexDB does.
    UnsupportedVersion,
    /// The answer is over the size limit.
    TooLarge,
    /// The answer isn't valid.
    InvalidResponse,
    /// The server refused the request with a JSON-RPC error (its code).
    Rejected(i32),
    /// The tool ran and reported an error.
    ToolError,
    /// The tool wants more input, which HexDB never gives.
    NeedsInput,
}

impl Failure {
    /// A 429, from its Retry-After header: seconds, or a date.
    pub(super) fn throttled(retry_after: Option<&str>) -> Failure {
        let wait = retry_after.and_then(|v| {
            let v = v.trim();
            v.parse::<u64>().ok().map(|s| s.saturating_mul(1000)).or_else(|| {
                let at = jiff::fmt::rfc2822::parse(v).ok()?.timestamp().as_millisecond();
                Some((at - jiff::Timestamp::now().as_millisecond()).max(0) as u64)
            })
        });
        Failure::Throttled(wait.unwrap_or(DEFAULT_RETRY_AFTER_MS).min(MAX_RETRY_AFTER_MS))
    }

    /// The stable code the API reports.
    pub fn code(&self) -> &'static str {
        match self {
            Failure::Blocked => "mcp_destination_blocked",
            Failure::Reauthorize => "mcp_reauthorization_required",
            Failure::Denied => "mcp_denied",
            Failure::Throttled(_) => "mcp_throttled",
            Failure::Timeout => "mcp_timeout",
            Failure::Unavailable(_) => "mcp_unavailable",
            Failure::UnsupportedVersion => "mcp_unsupported_version",
            Failure::TooLarge => "mcp_response_too_large",
            Failure::InvalidResponse => "mcp_invalid_response",
            Failure::Rejected(_) => "mcp_rejected",
            Failure::ToolError => "mcp_tool_error",
            Failure::NeedsInput => "mcp_input_required",
        }
    }
}

/// What a conversation may use.
#[derive(Debug, Clone)]
pub struct Limits {
    pub connect: Duration,
    /// For everything from the name lookup to the last answer.
    pub total: Duration,
    /// Bytes in one answer.
    pub response: usize,
    pub pages: usize,
    pub tools: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { connect: Duration::from_secs(3), total: Duration::from_secs(10), response: 1024 * 1024, pages: 10, tools: 200 }
    }
}

/// A server, and what to show it.
#[derive(Debug, Clone)]
pub struct Target {
    pub endpoint: Url,
    /// Hosts the endpoint may be on.
    pub hosts: Vec<String>,
    /// Bearer token, or encoded API key pair for HTTP Basic.
    pub credential: Option<Secret>,
    /// Allow private addresses and plain http (`integrations.private_networks`: a relay, or a test).
    pub private_networks: bool,
}

/// A tool as the server describes it. All of it is the server's word: data, not instructions.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// The server's claim that the tool only reads. Never enough to approve it.
    pub says_read_only: bool,
}

/// The tools a server offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub tools: Vec<Tool>,
    /// False when the limits cut the list short.
    pub complete: bool,
}

/// A tool's answer: its structured result, if it gave one, and its text blocks.
/// Images, audio and embedded resources are left out.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub structured: Option<Value>,
    pub text: Vec<String>,
}

/// An open conversation. One request at a time.
pub struct Connection {
    service: RunningService<RoleClient, ClientConfig>,
    gate: Gate,
    deadline: Instant,
    limits: Limits,
}

impl Connection {
    /// Reach the server and agree on a protocol revision.
    pub async fn open(target: &Target, limits: Limits) -> Result<Connection, Failure> {
        Self::open_for(target, limits, super::store::AuthKind::Bearer).await
    }

    pub(super) async fn open_for(target: &Target, limits: Limits, auth: super::store::AuthKind) -> Result<Connection, Failure> {
        let deadline = Instant::now() + limits.total;
        in_time(deadline, Self::open_inner(target, limits, deadline, auth == super::store::AuthKind::Basic)).await
    }

    async fn open_inner(target: &Target, limits: Limits, deadline: Instant, basic: bool) -> Result<Connection, Failure> {
        let (host, addrs) = check_destination(&target.endpoint, &target.hosts, target.private_networks).await?;
        let mut headers = reqwest::header::HeaderMap::new();
        if basic {
            let secret = target.credential.as_ref().ok_or(Failure::Reauthorize)?;
            let mut value = HeaderValue::from_str(&format!("Basic {}", secret.expose())).map_err(|_| Failure::Reauthorize)?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        let http = egress::pinned_builder(&host, &addrs, limits.total)
            // Snowflake rejects requests without User-Agent. Match MCP clientInfo.
            .user_agent(concat!("HexDB/", env!("CARGO_PKG_VERSION")))
            .default_headers(headers)
            .connect_timeout(limits.connect)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Failure::Unavailable("client"))?;
        let gate = Gate { http, permit: Arc::default(), failure: Arc::default(), max_response: limits.response };

        let mut config = StreamableHttpClientTransportConfig::with_uri(target.endpoint.as_str());
        config.retry_config = Arc::new(NeverRetry::default());
        config.reinit_on_expired_session = false;
        config.max_concurrent_requests = 1;
        config.control_request_timeout = CLOSE_TIMEOUT;
        config.max_sse_event_size = limits.response;
        config.max_json_response_size = limits.response;
        config.max_error_response_size = MAX_ERROR_BODY;
        if !basic {
            config.auth_header = target.credential.as_ref().map(|secret| secret.expose().to_string());
        }

        let transport = StreamableHttpClientTransport::with_client(gate.clone(), config);
        // No capabilities: servers may not ask us for anything.
        let client = ClientConfig::new(ClientCapabilities::default(), Implementation::new("HexDB", env!("CARGO_PKG_VERSION")));
        let mode = ClientLifecycleMode::Auto { preferred_versions: vec![CURRENT], legacy_version: Some(NEWEST_WITH_HANDSHAKE) };
        let service = client.serve_with_lifecycle(transport, mode).await.map_err(|e| gate.failure().unwrap_or_else(|| startup_failure(&e)))?;
        let connection = Connection { service, gate, deadline, limits };
        if !connection.service.peer_info().is_some_and(|info| SUPPORTED.contains(&info.protocol_version)) {
            connection.close().await;
            return Err(Failure::UnsupportedVersion);
        }
        Ok(connection)
    }

    /// The protocol revision agreed on, such as `2026-07-28`.
    pub fn protocol_version(&self) -> String {
        self.service.peer_info().map(|info| info.protocol_version.to_string()).unwrap_or_default()
    }

    /// The server's tools, page by page, up to the limits.
    pub async fn tools(&mut self) -> Result<Listing, Failure> {
        in_time(self.deadline, self.tools_inner()).await
    }

    async fn tools_inner(&self) -> Result<Listing, Failure> {
        let (mut tools, mut names, mut cursors) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
        let mut cursor: Option<String> = None;
        for _ in 0..self.limits.pages {
            self.gate.reset();
            let params = PaginatedRequestParams::default().with_cursor(cursor.take());
            let page = self.service.list_tools(Some(params)).await.map_err(|e| self.gate.failure().unwrap_or_else(|| service_failure(&e)))?;
            for tool in page.tools {
                // Two tools with one name: which one an approval means would be a guess.
                if !names.insert(tool.name.to_string()) {
                    return Err(Failure::InvalidResponse);
                }
                if tools.len() == self.limits.tools {
                    return Ok(Listing { tools, complete: false });
                }
                tools.push(Tool {
                    name: tool.name.into_owned(),
                    description: tool.description.unwrap_or_default().into_owned(),
                    input_schema: Value::Object(tool.input_schema.as_ref().clone()),
                    says_read_only: tool.annotations.is_some_and(|a| a.read_only_hint == Some(true)),
                });
            }
            // An empty cursor is a cursor; only a missing one ends the list.
            let Some(next) = page.next_cursor else { return Ok(Listing { tools, complete: true }) };
            if !cursors.insert(next.clone()) {
                return Err(Failure::InvalidResponse);
            }
            cursor = Some(next);
        }
        Ok(Listing { tools, complete: false })
    }

    /// Call a tool, once. After a failure it may have run: the caller decides what that means.
    pub async fn call(&mut self, tool: &str, arguments: JsonObject) -> Result<Reply, Failure> {
        in_time(self.deadline, self.call_inner(tool, arguments)).await
    }

    async fn call_inner(&self, tool: &str, arguments: JsonObject) -> Result<Reply, Failure> {
        self.gate.reset();
        self.gate.permit.store(true, Ordering::SeqCst);
        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
        let outcome = self.service.call_tool_once(params).await;
        self.gate.permit.store(false, Ordering::SeqCst);
        let result = match outcome.map_err(|e| self.gate.failure().unwrap_or_else(|| service_failure(&e)))? {
            CallToolResponse::Complete(result) => result,
            CallToolResponse::InputRequired(_) => return Err(Failure::NeedsInput),
            _ => return Err(Failure::InvalidResponse),
        };
        // Older revisions don't name the kind of result; any other kind is unknown to us.
        if result.result_type.is_some_and(|kind| kind != ResultType::COMPLETE) {
            return Err(Failure::InvalidResponse);
        }
        if result.is_error == Some(true) {
            return Err(Failure::ToolError);
        }
        let text = result.content.into_iter().filter_map(|block| if let ContentBlock::Text(text) = block { Some(text.text) } else { None }).collect();
        Ok(Reply { structured: result.structured_content, text })
    }

    /// End the conversation (and an older server's session), without waiting long for it.
    pub async fn close(mut self) {
        let _ = self.service.close_with_timeout(CLOSE_TIMEOUT).await;
    }
}

async fn in_time<T>(deadline: Instant, work: impl Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
    tokio::time::timeout_at(deadline, work).await.unwrap_or(Err(Failure::Timeout))
}

/// An address's host and what it resolves to, if HexDB may call it.
pub(super) async fn check_destination(url: &Url, hosts: &[String], private_networks: bool) -> Result<(String, Vec<std::net::SocketAddr>), Failure> {
    let scheme_ok = url.scheme() == "https" || (private_networks && url.scheme() == "http");
    let host = url.host_str().ok_or(Failure::Blocked)?;
    if !scheme_ok || url.fragment().is_some() || !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) || crate::lattice_config::is_metadata_host(url.as_str()) {
        return Err(Failure::Blocked);
    }
    match egress::check(url, private_networks, "integrations.private_networks").await {
        Ok(checked) => Ok(checked),
        Err(_) if egress::resolve(url).await.is_err() => Err(Failure::Unavailable("dns")),
        Err(_) => Err(Failure::Blocked),
    }
}

fn rejected(error: &ErrorData) -> Failure {
    match error.code {
        ErrorCode::UNSUPPORTED_PROTOCOL_VERSION => Failure::UnsupportedVersion,
        code => Failure::Rejected(code.0),
    }
}

fn service_failure(error: &ServiceError) -> Failure {
    match error {
        ServiceError::McpError(error) => rejected(error),
        ServiceError::Timeout { .. } => Failure::Timeout,
        ServiceError::TransportSend(_) | ServiceError::TransportClosed | ServiceError::Cancelled { .. } => Failure::Unavailable("interrupted"),
        _ => Failure::InvalidResponse,
    }
}

fn startup_failure(error: &ClientInitializeError) -> Failure {
    match error {
        ClientInitializeError::JsonRpcError(error) => rejected(error),
        ClientInitializeError::NoCompatibleProtocolVersion { .. } => Failure::UnsupportedVersion,
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => startup_failure(fallback),
        ClientInitializeError::ConnectionClosed(_) | ClientInitializeError::TransportError { .. } | ClientInitializeError::Cancelled => Failure::Unavailable("interrupted"),
        _ => Failure::InvalidResponse,
    }
}

/// The HTTP client the SDK sends through. It counts tool calls and answers' sizes, and
/// remembers why a request failed: the SDK passes errors on as text, server's words included.
#[derive(Clone)]
struct Gate {
    http: reqwest::Client,
    /// Whether a tool call may be sent: set for each call, cleared by its request.
    permit: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<Failure>>>,
    max_response: usize,
}

type HttpError = StreamableHttpError<reqwest::Error>;

impl Gate {
    fn reset(&self) {
        *self.failure.lock().unwrap() = None;
    }

    /// The first failure since the last request started.
    fn failure(&self) -> Option<Failure> {
        self.failure.lock().unwrap().clone()
    }

    fn note(&self, failure: Failure) {
        self.failure.lock().unwrap().get_or_insert(failure);
    }

    fn classify(error: &HttpError) -> Failure {
        match error {
            StreamableHttpError::AuthRequired(_) => Failure::Reauthorize,
            StreamableHttpError::InsufficientScope(_) => Failure::Denied,
            StreamableHttpError::HttpStatus(status) if status.status == 429 => {
                Failure::throttled(status.retry_after.as_deref())
            }
            StreamableHttpError::HttpStatus(_) => Failure::Unavailable("server_error"),
            StreamableHttpError::Client(e) if e.is_timeout() => Failure::Timeout,
            StreamableHttpError::Client(e) if e.is_connect() => Failure::Unavailable("connect"),
            StreamableHttpError::Client(_) | StreamableHttpError::Io(_) | StreamableHttpError::UnexpectedEndOfStream => Failure::Unavailable("interrupted"),
            StreamableHttpError::SessionExpired => Failure::Unavailable("session_expired"),
            StreamableHttpError::ResponseBodyTooLarge { .. } => Failure::TooLarge,
            // The SDK gives other statuses only in its text: "HTTP 401 Unauthorized: ...".
            StreamableHttpError::UnexpectedServerResponse(text) => match text.strip_prefix("HTTP ").and_then(|t| t.get(..3)).and_then(|s| s.parse::<u16>().ok()) {
                Some(401) => Failure::Reauthorize,
                Some(403) => Failure::Denied,
                Some(300..=399) => Failure::Blocked,
                Some(500..=599) => Failure::Unavailable("server_error"),
                _ => Failure::InvalidResponse,
            },
            _ => Failure::InvalidResponse,
        }
    }

    /// The stream, ended with an error once it's over the limits.
    fn bounded(&self, stream: BoxedSseResponse) -> BoxedSseResponse {
        let (gate, mut bytes, mut events) = (self.clone(), 0usize, 0usize);
        stream
            .map(move |event| {
                match &event {
                    Ok(event) => {
                        bytes = bytes.saturating_add(event.data.as_ref().map_or(0, String::len));
                        events += 1;
                        if bytes > gate.max_response || events > MAX_EVENTS {
                            gate.note(Failure::TooLarge);
                            return Err(SseError::Body(Box::new(std::io::Error::other("the answer is over the size limit"))));
                        }
                    }
                    Err(SseError::Body(e)) if e.downcast_ref::<reqwest::Error>().is_some() => gate.note(Failure::Unavailable("interrupted")),
                    // One event over the limit, or not an event stream at all.
                    Err(_) => gate.note(Failure::InvalidResponse),
                }
                event
            })
            .boxed()
    }
}

impl StreamableHttpClient for Gate {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        self.post_message_with_response_limits(uri, message, session_id, auth_header, custom_headers, StreamableHttpResponseLimits::default()).await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let is_call = matches!(&message, ClientJsonRpcMessage::Request(request) if matches!(request.request, ClientRequest::CallToolRequest(_)));
        if is_call && !self.permit.swap(false, Ordering::SeqCst) {
            self.note(Failure::Unavailable("interrupted"));
            return Err(StreamableHttpError::UnexpectedServerResponse("a tool call is sent only once".into()));
        }
        match self.http.post_message_with_response_limits(uri, message, session_id, auth_header, custom_headers, limits).await {
            Ok(StreamableHttpPostResponse::Sse(stream, session)) => Ok(StreamableHttpPostResponse::Sse(self.bounded(stream), session)),
            Ok(response) => Ok(response),
            Err(error) => {
                self.note(Self::classify(&error));
                Err(error)
            }
        }
    }

    async fn delete_session(&self, uri: Arc<str>, session_id: Arc<str>, auth_header: Option<String>, custom_headers: HashMap<HeaderName, HeaderValue>) -> Result<(), HttpError> {
        self.http.delete_session(uri, session_id, auth_header, custom_headers).await
    }

    /// Never opened: it's how a broken answer would be resumed, or a server would send
    /// us messages of its own.
    async fn get_stream(
        &self,
        _uri: Arc<str>,
        _session_id: Option<Arc<str>>,
        _last_event_id: Option<String>,
        _auth_header: Option<String>,
        _custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, HttpError> {
        Err(StreamableHttpError::ServerDoesNotSupportSse)
    }
}
