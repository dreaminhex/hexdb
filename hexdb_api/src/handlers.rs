// HexDB HTTP handlers.
//
// Documents are returned as plain JSON: `{"id": "...", ...fields}`, plus
// `_expires_at` when a TTL is set. Errors are returned as
// `{"error": {"code": "...", "message": "..."}}`.
//
// Writes accept an `Idempotency-Key` header. Repeating a request with the same
// key returns the original result (with `Idempotent-Replayed: true`) instead of
// writing again; reusing a key with a different request returns 422.

// Handlers take one argument per Axum extractor.
#![allow(clippy::too_many_arguments)]

use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        Path, Query, State,
    },
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Extension, Json,
};
use crate::auth::{Auth, MaybeAuth};
use hexdb_core::{
    constant_time_eq, Action, Permission,
    engine::HexDBEngine,
    metrics::{collect, HexMeta},
    users::{self, NewUser, UserChanges},
    Document, DocumentQuery, EngineError, Filter, IdempotencyKey, Outcome, SortKey, TessellationInfo,
    SHUTDOWN_TOKEN_HEADER,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{error, info, warn};
use ulid::Ulid;

/// Header carrying the client's idempotency key.
pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
/// The error code of a write an Overseer refused, untouched, as it started handing its role over.
pub const STEPPING_DOWN_CODE: &str = "stepping_down";
/// The error code of a write refused, untouched, because its slice is fenced for a move.
pub const SLICE_MOVING_CODE: &str = "slice_moving";
/// Response header set when a result is replayed from an idempotency record.
pub const IDEMPOTENT_REPLAYED_HEADER: &str = "idempotent-replayed";

pub(crate) const DEFAULT_PAGE_SIZE: usize = 100;
pub(crate) const MAX_PAGE_SIZE: usize = 1000;

pub(crate) type Engine = State<Arc<HexDBEngine>>;
pub(crate) type ApiResult = Result<Response, ApiError>;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// An API error rendered as `{"error": {"code", "message"}}`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after: Option<u64>,
}

impl ApiError {
    /// The message, for callers that pass errors on as text (the AI tools).
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    /// Ask the client to retry after this many seconds.
    pub(crate) fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub(crate) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        ApiError { status, code, message: message.into(), retry_after: None }
    }
    pub(crate) fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }
    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }
    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }
    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    fn from_status(status: StatusCode, message: String) -> Self {
        let code = match status {
            StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
            StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
            _ => "invalid_request",
        };
        // Report malformed or mistyped JSON as a plain 400.
        let status = if status == StatusCode::UNPROCESSABLE_ENTITY { StatusCode::BAD_REQUEST } else { status };
        ApiError::new(status, code, message)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        match e.downcast_ref::<EngineError>() {
            Some(EngineError::NotFound(m)) => ApiError::not_found(m.clone()),
            Some(EngineError::Invalid(m)) => ApiError::invalid(m.clone()),
            Some(EngineError::Conflict(m)) => ApiError::conflict(m.clone()),
            Some(EngineError::Unprocessable(m)) => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "idempotency_key_reused", m.clone())
            }
            Some(EngineError::ReadOnly(m)) => ApiError::new(StatusCode::MISDIRECTED_REQUEST, "read_only_replica", m.clone()),
            Some(EngineError::Unauthorized(m)) => ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", m.clone()),
            Some(EngineError::MfaRequired(m)) => ApiError::new(StatusCode::UNAUTHORIZED, "mfa_required", m.clone()),
            Some(EngineError::PasswordChangeRequired(m)) => ApiError::new(StatusCode::FORBIDDEN, "password_change_required", m.clone()),
            Some(EngineError::ReplicationTimeout(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "replication_timeout", m.clone()),
            Some(EngineError::NoQuorum(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "no_quorum", m.clone()),
            Some(EngineError::Unavailable(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "content_unavailable", m.clone()),
            Some(EngineError::PartitionUnavailable(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "partition_unavailable", m.clone()).with_retry_after(2),
            Some(EngineError::SliceMoving(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, SLICE_MOVING_CODE, m.clone()).with_retry_after(1),
            Some(EngineError::SteppingDown(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, STEPPING_DOWN_CODE, m.clone()).with_retry_after(2),
            Some(EngineError::QuotaExceeded(m)) => ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "quota_exceeded", m.clone()),
            Some(EngineError::ScannerUnavailable(m)) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "scanner_unavailable", m.clone()).with_retry_after(10),
            Some(EngineError::Quarantined(m)) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "file_quarantined", m.clone()),
            Some(EngineError::TooLarge(m)) => ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "document_too_large", m.clone()),
            Some(EngineError::FilterRequired(m)) => ApiError::new(StatusCode::BAD_REQUEST, "filter_required", m.clone()),
            Some(EngineError::CountChanged(m)) => ApiError::new(StatusCode::CONFLICT, "count_changed", m.clone()),
            Some(EngineError::HasChildren(m)) => ApiError::new(StatusCode::CONFLICT, "has_children", m.clone()),
            Some(EngineError::TooMany(m)) => ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_many", m.clone()),
            Some(EngineError::ParentMissing(m)) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "parent_missing", m.clone()),
            Some(EngineError::SchemaViolation(m)) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "schema_violation", m.clone()),
            Some(EngineError::TriggerRejected(m)) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "trigger_rejected", m.clone()),
            Some(EngineError::DiskFull(m)) => ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "disk_full", m.clone()),
            Some(EngineError::Forbidden(m)) => ApiError::forbidden(m.clone()),
            Some(EngineError::RateLimited(m, retry)) => {
                ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", m.clone()).with_retry_after(*retry)
            }
            None => {
                error!("❌ Request failed: {:#}", e);
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "The request failed; see the server log.")
            }
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(r: JsonRejection) -> Self {
        ApiError::from_status(r.status(), r.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(r: QueryRejection) -> Self {
        ApiError::from_status(r.status(), r.body_text())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(json!({ "error": { "code": self.code, "message": self.message } }))).into_response();
        if let Some(seconds) = self.retry_after {
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Optional query parameters for writes.
#[derive(Debug, Default, Deserialize)]
pub struct WriteParams {
    /// Time to live in seconds. The document expires this long after the write.
    pub ttl: Option<u64>,
}

impl WriteParams {
    /// The expiry time in epoch milliseconds, if a TTL was given.
    fn expiry(&self) -> Option<i64> {
        self.ttl.map(|secs| {
            let millis = secs.min(i64::MAX as u64 / 1000) as i64 * 1000;
            jiff::Timestamp::now().as_millisecond().saturating_add(millis)
        })
    }
}

/// Query-string options for listing documents:
/// `?filter=<JSON>&sort=-views,title&limit=100&offset=0&after=<id>`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    /// A filter as URL-encoded JSON (see the README's "Filters").
    pub filter: Option<String>,
    /// Comma-separated field paths; prefix with `-` for descending.
    pub sort: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub after: Option<String>,
    /// Comma-separated field paths to return (default: all fields).
    pub fields: Option<String>,
    /// `false` skips counting every match (`total` is null), so sorted and
    /// filtered queries stop reading once the page is full.
    pub total: Option<bool>,
}

/// JSON body for `POST /{tessellation}/_query`, for filters too long for a URL.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    #[serde(default)]
    pub filter: Value,
    pub sort: Option<SortSpec>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub after: Option<String>,
    /// Field paths to return: `["name", "address.city"]` or `"name,address.city"`.
    pub fields: Option<FieldList>,
    /// `false` skips counting every match (`total` is null).
    pub total: Option<bool>,
    /// Similarity search: `{"field", "vector" | "text", "k", "min_score"}`;
    /// the k nearest matches of `filter`, best first, each with `_score`.
    pub near: Option<hexdb_core::engine::SimilarQuery>,
}

/// Field paths as a list or a comma-separated string.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum FieldList {
    Text(String),
    List(Vec<String>),
}

impl FieldList {
    pub(crate) fn paths(self) -> Vec<String> {
        match self {
            FieldList::Text(t) => split_fields(&t),
            FieldList::List(l) => l.into_iter().filter(|f| !f.trim().is_empty()).collect(),
        }
    }
}

pub(crate) fn split_fields(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|f| !f.is_empty()).map(String::from).collect()
}

/// Sort keys as `"-views,title"` or `[{"field": "views", "descending": true}]`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum SortSpec {
    Text(String),
    Keys(Vec<SortKey>),
}

/// Query-string options for counting documents: `?filter=<JSON>`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountParams {
    pub filter: Option<String>,
}

pub(crate) fn parse_filter_param(filter: Option<&str>) -> Result<Value, ApiError> {
    match filter.map(str::trim) {
        None | Some("") => Ok(Value::Null),
        Some(text) => serde_json::from_str(text).map_err(|e| ApiError::invalid(format!("filter is not valid JSON: {}", e))),
    }
}

/// Parse `"-views,title"` into sort keys.
pub(crate) fn parse_sort_text(text: &str) -> Result<Vec<SortKey>, ApiError> {
    text.split(',')
        // Quotes around a key are dropped: callers (and models) sometimes copy them from JSON examples.
        .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`').trim())
        .filter(|part| !part.is_empty())
        .map(|part| {
            // "-total", "+total", or "total desc" / "total asc" (as SQL writes it).
            let lower = part.to_ascii_lowercase();
            let (descending, field) = if lower.ends_with(" desc") {
                (true, part[..part.len() - 5].trim_end())
            } else if lower.ends_with(" asc") {
                (false, part[..part.len() - 4].trim_end())
            } else {
                match part.strip_prefix('-') {
                    Some(field) => (true, field),
                    None => (false, part.strip_prefix('+').unwrap_or(part)),
                }
            };
            if field.is_empty() {
                return Err(ApiError::invalid(format!("sort: invalid key '{}'.", part)));
            }
            Ok(SortKey { field: field.to_string(), descending })
        })
        .collect()
}

/// Run a document query and render `{"documents", "total", "next"}`.
#[allow(clippy::too_many_arguments)]
async fn run_query(
    engine: &HexDBEngine,
    tess: &str,
    filter: &Value,
    sort: Vec<SortKey>,
    limit: Option<usize>,
    offset: Option<usize>,
    after: Option<&str>,
    fields: Option<Vec<String>>,
    with_total: bool,
) -> ApiResult {
    existing_tessellation(engine, tess)?;
    let limit = limit.unwrap_or(DEFAULT_PAGE_SIZE);
    if limit > MAX_PAGE_SIZE {
        return Err(ApiError::invalid(format!("limit must be 0-{}.", MAX_PAGE_SIZE)));
    }
    let after = match after {
        Some(a) => Some(Ulid::from_string(a).map_err(|_| ApiError::invalid("after must be a document ID."))?),
        None => None,
    };
    let query = DocumentQuery {
        filter: Filter::parse(filter)?,
        sort,
        offset: offset.unwrap_or(0),
        limit,
        after,
        with_total,
    };

    let page = engine.query_documents(tess, &query).await?;
    let documents = match &fields {
        Some(f) if !f.is_empty() => Value::Array(page.documents.iter().map(|d| hexdb_core::project(&d.to_api_json(), f)).collect()),
        _ => docs_json(&page.documents),
    };
    Ok(Json(json!({
        "documents": documents,
        "total": page.total,
        "next": page.next.map(|id| id.to_string()),
        "plan": {
            "indexes": page.indexes,
            "scanned": page.scanned,
            "index_entries": page.index_entries,
            "path": (!page.path.is_empty()).then_some(page.path),
            "estimated_rows": page.estimated_rows,
            "millis": page.millis,
        },
    }))
    .into_response())
}

/// Build an idempotency key from the request, if the client sent one. The
/// fingerprint covers the method, path, query and canonical JSON body.
pub(crate) fn idempotency(
    principal: &hexdb_core::Principal,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    body: Option<&Value>,
) -> Result<Option<IdempotencyKey>, ApiError> {
    let Some(value) = headers.get(IDEMPOTENCY_KEY_HEADER) else { return Ok(None) };
    let key = value
        .to_str()
        .map_err(|_| ApiError::invalid("Idempotency-Key must be printable ASCII."))?;

    let mut request = format!("{} {}\n", method, uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path())).into_bytes();
    if let Some(body) = body {
        // serde_json orders object keys, so this is canonical.
        request.extend(serde_json::to_vec(body).map_err(|e| ApiError::invalid(e.to_string()))?);
    }
    Ok(Some(IdempotencyKey::new(key, &request)?.scoped_to(&principal.user_id)))
}

/// A JSON response, marked as replayed if it came from an idempotency record.
pub(crate) fn respond(status: StatusCode, body: Value, replayed: bool) -> Response {
    let mut response = (status, Json(body)).into_response();
    if replayed {
        response
            .headers_mut()
            .insert(IDEMPOTENT_REPLAYED_HEADER, HeaderValue::from_static("true"));
    }
    response
}

pub(crate) fn with_location(mut response: Response, location: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

pub(crate) fn no_content(replayed: bool) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    if replayed {
        response
            .headers_mut()
            .insert(IDEMPOTENT_REPLAYED_HEADER, HeaderValue::from_static("true"));
    }
    response
}

fn millis_to_rfc3339(millis: i64) -> Value {
    hexdb_core::clock::from_millis(millis)
        .map(|t| Value::String(hexdb_core::clock::rfc3339_millis(t)))
        .unwrap_or(Value::Null)
}

/// Reject names that aren't valid user tessellations. System tessellations
/// (users, roles, idempotency records) have their own APIs.
pub(crate) fn user_tessellation(engine: &HexDBEngine, tess: &str) -> Result<(), ApiError> {
    hexdb_core::validate_tessellation_name(tess).map_err(|e| ApiError::invalid(e.to_string()))?;
    if engine.is_system_tessellation(tess) {
        return Err(ApiError::forbidden(format!(
            "'{}' is a system tessellation; use its dedicated API (e.g. /users, /roles).",
            tess
        )));
    }
    Ok(())
}

pub(crate) fn existing_tessellation(engine: &HexDBEngine, tess: &str) -> Result<(), ApiError> {
    user_tessellation(engine, tess)?;
    if !engine.tessellation_exists(tess) {
        return Err(ApiError::not_found(format!("Tessellation '{}' not found.", tess)));
    }
    Ok(())
}

pub(crate) fn docs_json(docs: &[Document]) -> Value {
    Value::Array(docs.iter().map(Document::to_api_json).collect())
}

/// Accept a bare array or `{"documents": [...]}`.
fn bulk_items(body: Value) -> Result<Vec<Value>, ApiError> {
    match body {
        Value::Array(items) => Ok(items),
        Value::Object(mut map) => match map.remove("documents") {
            Some(Value::Array(items)) => Ok(items),
            _ => Err(ApiError::invalid("Expected a JSON array of documents, or {\"documents\": [...]}.")),
        },
        _ => Err(ApiError::invalid("Expected a JSON array of documents, or {\"documents\": [...]}.")),
    }
}

/// Split bulk update items into (id, fields); each item must have an "id".
fn bulk_targets(items: Vec<Value>) -> Result<Vec<(String, Value)>, ApiError> {
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::invalid(format!("documents[{}]: missing \"id\".", i)))?
                .to_string();
            Ok((id, item))
        })
        .collect()
}

fn ids_json(docs: &[Document]) -> Value {
    json!({ "count": docs.len(), "ids": docs.iter().map(|d| d.id.to_string()).collect::<Vec<_>>() })
}

// ---------------------------------------------------------------------------
// Utility
// ---------------------------------------------------------------------------

/// The OpenAPI description of this API (generated by scripts/openapi.py).
pub async fn openapi() -> Response {
    ([(header::CONTENT_TYPE, "application/json")], include_str!("../openapi.json")).into_response()
}

/// Lets the shutdown endpoint request the server's graceful shutdown (an
/// Overseer may hand its role over first; see `hexdb_core::updates`).
/// The token is generated at startup and written to the runtime file in the data directory.
#[derive(Clone)]
pub struct ShutdownHandle {
    pub token: Arc<String>,
    pub trigger: Arc<watch::Sender<()>>,
}

/// Liveness check. Does not lock the storage engine.
/// Without credentials it only says the server is up; signed-in users also
/// see the hex's identity and version.
pub async fn health(State(engine): Engine, MaybeAuth(principal): MaybeAuth) -> Json<Value> {
    // `ui.notice` is public by design: the sign-in screen shows it before anyone is signed in.
    let notice = engine.config.ui.notice.trim();
    if principal.is_none() {
        let mut body = json!({ "status": "ok" });
        if !notice.is_empty() {
            body["notice"] = Value::String(notice.to_string());
        }
        return Json(body);
    }
    let mut body = json!({
        "status": "ok",
        "id": engine.id.to_string(),
        "name": engine.name,
        "hex_type": engine.role(),
        "version": engine.version,
        "uptime_seconds": hexdb_core::clock::UtcTime::now().since(engine.start_datetime).as_secs().max(0),
    });
    if !notice.is_empty() {
        body["notice"] = Value::String(notice.to_string());
    }
    Json(body)
}

/// Whether this hex should get traffic: 200 when it can serve requests, 503
/// with the reason while a replica copies the data for the first time (or
/// again) or a new Overseer collects slices. For a load balancer's readiness
/// check; `/health` says only that the process is up.
pub async fn ready(State(engine): Engine) -> (StatusCode, Json<Value>) {
    match not_ready(&engine) {
        None => (StatusCode::OK, Json(json!({ "status": "ready" }))),
        Some(reason) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "not_ready", "reason": reason }))),
    }
}

fn not_ready(engine: &HexDBEngine) -> Option<String> {
    if let Some(note) = engine.rebuilding() {
        return Some(note);
    }
    if engine.is_writable() {
        return None;
    }
    let status = engine.replication.lock().unwrap();
    if status.state == "syncing" {
        return Some("This hex is copying the lattice's data from the Overseer.".into());
    }
    if status.history.is_none() {
        return Some("This hex hasn't copied the lattice's data yet.".into());
    }
    None
}

/// Begin a graceful shutdown. Requires the token from the runtime file in the `x-hexdb-shutdown-token` header.
/// An administrator's session or API key also works.
pub async fn shutdown(State(engine): Engine, Extension(handle): Extension<ShutdownHandle>, MaybeAuth(principal): MaybeAuth, headers: HeaderMap) -> StatusCode {
    let presented = headers
        .get(SHUTDOWN_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token_ok = !presented.is_empty() && constant_time_eq(presented.as_bytes(), handle.token.as_bytes());
    let admin = principal.as_ref().is_some_and(|p| p.is_admin());

    if !token_ok && !admin {
        warn!("⚠️ Rejected shutdown request without a valid token or admin credentials.");
        return if principal.is_some() { StatusCode::FORBIDDEN } else { StatusCode::UNAUTHORIZED };
    }

    match &principal {
        Some(p) if !token_ok => info!("🛑 Shutdown requested through the API by '{}'...", p.login),
        _ => info!("🛑 Shutdown requested through the API..."),
    }
    let actor = principal.as_ref().filter(|_| !token_ok).map(|p| p.login.clone()).unwrap_or_else(|| "shutdown-token".into());
    engine.audit(&actor, "server.shutdown", &engine.name, json!({})).await;
    let _ = handle.trigger.send(());
    StatusCode::ACCEPTED
}

pub async fn status(State(engine): Engine, Auth(principal): Auth) -> Result<Json<HexMeta>, ApiError> {
    principal.require_action(Action::Status)?;
    Ok(Json(collect(&engine).await))
}

/// Flush unflushed writes to SSTables.
pub async fn flush(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    let stats = engine.flush().await?;
    engine.audit(&principal.login, "maintenance.flush", &engine.name, json!({ "entries": stats.entries })).await;
    Ok(Json(json!({
        "entries": stats.entries,
        "tessellations": stats.tessellations,
        "wal_segments_deleted": stats.wal_segments_deleted,
    }))
    .into_response())
}

/// Options for `POST /backup`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupRequest {
    /// Folder name inside the backup directory (default: time and sequence).
    pub name: Option<String>,
}

/// `?scope=` for `POST /backup`.
#[derive(Debug, Default, Deserialize)]
pub struct BackupQuery {
    /// `lattice` (default): the whole lattice's data, on a hex that holds it (any
    /// other hex forwards the request to the Overseer); `hex`: what this hex holds.
    pub scope: Option<String>,
}

/// The scope a `POST /backup` asks for. Err: an unknown one.
pub fn backup_scope(scope: Option<&str>) -> Result<hexdb_core::engine::BackupScope, ApiError> {
    match scope.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("lattice") => Ok(hexdb_core::engine::BackupScope::Lattice),
        Some("hex") => Ok(hexdb_core::engine::BackupScope::Hex),
        Some(other) => Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", format!("Unknown backup scope '{}': use 'lattice' or 'hex'.", other))),
    }
}

/// Write a consistent backup while the hex keeps running: of the whole lattice
/// (default) or of what this hex holds (`?scope=hex`).
pub async fn backup(State(engine): Engine, Auth(principal): Auth, Query(query): Query<BackupQuery>, body: Option<Json<BackupRequest>>) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    let scope = backup_scope(query.scope.as_deref())?;
    let request = body.map(|Json(b)| b).unwrap_or_default();
    // A task of its own, not the request's: if the request times out or the caller
    // goes away, the backup still finishes with flushes and compaction held off,
    // and the audit log records how it ended.
    let job = {
        let engine = engine.clone();
        let login = principal.login.clone();
        tokio::spawn(async move {
            let result = engine.backup(request.name.as_deref(), scope).await;
            let event = hexdb_core::audit::AuditEvent::new(&login, "maintenance.backup", &engine.name);
            let event = match &result {
                Ok(info) => event.details(json!({ "name": info.name, "scope": info.scope, "sequence": info.sequence, "files": info.files, "complete": info.complete })),
                Err(e) => event.outcome("failed").details(json!({ "name": request.name, "scope": scope.as_str(), "error": format!("{:#}", e) })),
            };
            engine.record_audit(event).await;
            result
        })
    };
    let info = job.await.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("The backup task failed: {}", e)))??;
    Ok((StatusCode::CREATED, Json(json!(info))).into_response())
}

/// Continuous shipping for point-in-time restore: what's in the store, the oldest
/// moment a restore can reach, and the last error (on the Overseer, which ships).
pub async fn continuous_backups(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    let mut status = engine.continuous_status();
    status["this_hex_ships"] = json!(engine.is_writable());
    // A split lattice restores to cuts: partition 0's Overseer takes them.
    if !engine.partition_map().is_single() {
        status["cuts"] = json!({
            "last": engine.last_cut_ms(),
            "interval_ms": engine.config.partitioning.cut_interval_ms,
            "taken_here": engine.my_partition() == Some(0) && engine.is_writable(),
        });
    }
    Ok(Json(status).into_response())
}

/// This hex's restore drill: the last one, whether one is running, and when the next is due.
pub async fn backup_drill(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    Ok(Json(engine.drill_state().await).into_response())
}

/// Start a drill of the point-in-time history on this hex now: it downloads the whole history
/// from the store (which its owner pays for), restores the newest moment, and reads it back.
pub async fn run_history_drill(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    if engine.drill_state().await.running {
        return Err(ApiError::new(StatusCode::CONFLICT, "conflict", "A restore drill is already running on this hex."));
    }
    if engine.continuous_config().is_none() {
        return Err(ApiError::new(StatusCode::CONFLICT, "not_configured", "Point-in-time restore isn't set up (backup.continuous), so there's no history to check."));
    }
    engine.audit(&principal.login, "backup.drill_started", &engine.name, json!({ "history": true })).await;
    let worker = engine.clone();
    tokio::spawn(async move {
        if let Err(e) = worker.run_history_drill(true).await {
            tracing::warn!("⚠️ The history drill couldn't run: {:#}", e);
        }
    });
    Ok((StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response())
}

/// Start a restore drill of this hex's newest backup now. It runs in the background
/// (a copy is opened and read back); `GET /backups/drill` shows the outcome.
pub async fn run_backup_drill(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    if engine.drill_state().await.running {
        return Err(ApiError::new(StatusCode::CONFLICT, "conflict", "A restore drill is already running on this hex."));
    }
    if engine.list_backups()?.is_empty() {
        return Err(ApiError::new(StatusCode::CONFLICT, "no_backup", "This hex has no backup to check (storage.backup_path)."));
    }
    engine.audit(&principal.login, "backup.drill_started", &engine.name, json!({})).await;
    let worker = engine.clone();
    tokio::spawn(async move {
        if let Err(e) = worker.run_drill(true).await {
            tracing::warn!("⚠️ The restore drill couldn't run: {:#}", e);
        }
    });
    Ok((StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response())
}

/// Backups in the backup directory, newest first.
pub async fn list_backups(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    let backups = engine.list_backups()?;
    Ok(Json(json!({ "directory": engine.backup_dir().display().to_string(), "backups": backups })).into_response())
}

/// Compact SSTables now. Also re-encrypts files written with a previous key,
/// and deletes file chunks and vault tokens nothing references.
pub async fn compact(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    let stats = engine.compact().await?;
    let chunks = engine.collect_file_garbage().await?;
    let vault_tokens_deleted = engine.collect_vault_garbage().await?;
    engine.audit(&principal.login, "maintenance.compact", &engine.name, json!({ "files_merged": stats.files_merged })).await;
    Ok(Json(json!({
        "tessellations": stats.tessellations,
        "files_merged": stats.files_merged,
        "entries_kept": stats.entries_kept,
        "entries_dropped": stats.entries_dropped,
        "sstable_files_on_old_keys": engine.sst_files_needing_rewrite().await,
        "chunks": chunks,
        "chunks_on_old_keys": engine.blobs().stats().chunks_on_old_keys,
        "vault_tokens_deleted": vault_tokens_deleted,
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrubParams {
    /// Take thumbnails that exist on no hex off their files (with `files.extract` off, they
    /// aren't made again and lattice backups wait for them).
    #[serde(default)]
    pub drop_lost_thumbnails: bool,
}

/// Verify every shard in the chunk store now, and repair bad ones. On the Overseer, missing
/// thumbnails too.
pub async fn scrub(params: Result<Query<ScrubParams>, QueryRejection>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Maintenance)?;
    let Query(params) = params?;
    let report = engine.scrub_files(params.drop_lost_thumbnails).await?;
    let mut details = json!(report);
    details["drop_lost_thumbnails"] = json!(params.drop_lost_thumbnails);
    engine.audit(&principal.login, "maintenance.scrub", &engine.name, details).await;
    Ok(Json(json!(report)).into_response())
}

// ---------------------------------------------------------------------------
// Tessellations
// ---------------------------------------------------------------------------

fn tessellation_json(name: &str, info: &TessellationInfo) -> Value {
    json!({
        "name": name,
        "kind": info.kind,
        "created": millis_to_rfc3339(info.created),
        "indexes": info.indexes.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
        "schema_version": info.schemas.last().map(|s| s.version),
        "schema_pending": info.pending_schema.is_some(),
        "quota": info.quota,
    })
}

// ---------------------------------------------------------------------------
// Schemas
// ---------------------------------------------------------------------------

fn schemas_json(engine: &HexDBEngine, name: &str) -> Value {
    let versions = engine.schemas(name);
    // The saved version, with the number it would get now, or why it no longer fits.
    let pending = engine.pending_schema(name).map(|p| {
        let check = hexdb_core::schema::new_version(&versions, p.schema.clone());
        let mut value = json!(p);
        value["version"] = json!(check.as_ref().ok().map(|v| v.version));
        value["error"] = json!(check.err().map(|e| format!("{:#}", e)));
        value
    });
    json!({
        "tessellation": name,
        "current": versions.last().map(|v| v.version),
        "versions": versions,
        "pending": pending,
        "migration": engine.schema_migration(name),
    })
}

/// A tessellation's schema versions and migration progress.
pub async fn get_schemas(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Read, &name)?;
    existing_tessellation(&engine, &name)?;
    Ok(Json(schemas_json(&engine, &name)).into_response())
}

/// Register a schema version: `{"fields": {...}, "additional_fields": true, "migration": [...]}`.
/// Existing documents are migrated in the background.
pub async fn add_schema(
    Path(name): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<hexdb_core::schema::SchemaInput>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Json(input) = body?;
    existing_tessellation(&engine, &name)?;
    let version = engine.add_schema(&name, input, &principal).await?;
    engine.audit(&principal.login, "schema.create", &name, json!({ "version": version.version })).await;
    let migrating = engine.clone();
    let tess = name.clone();
    tokio::spawn(async move { migrating.migrate_schema(&tess).await });
    Ok((StatusCode::CREATED, Json(json!(version))).into_response())
}

/// Check a schema without registering it: whether it's compatible with the
/// current version, and how many existing documents wouldn't fit.
pub async fn check_schema(
    Path(name): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<hexdb_core::schema::SchemaInput>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Json(input) = body?;
    existing_tessellation(&engine, &name)?;
    let versions = engine.schemas(&name);
    let mut candidate = match hexdb_core::schema::new_version(&versions, input) {
        Ok(v) => v,
        Err(e) => return Ok(Json(json!({ "compatible": false, "error": format!("{:#}", e) })).into_response()),
    };
    // Migration functions in the candidate run as the caller.
    candidate.created_by = principal.user_id.clone();
    let mut all = versions.clone();
    all.push(candidate.clone());
    let (mut checked, mut failing, mut errors) = (0u64, 0u64, Vec::new());
    let mut after = None;
    // Up to 100,000 documents are checked, migrated exactly as they would be
    // (migration functions included).
    while checked < 100_000 {
        let page = engine.list_documents(&name, after, 1000).await?;
        let batch: Vec<(u32, serde_json::Map<String, Value>)> = page
            .documents
            .iter()
            .map(|doc| {
                let mut map: serde_json::Map<String, Value> = doc.data_json().as_object().cloned().unwrap_or_default();
                let from = map.remove(hexdb_core::schema::SCHEMA_FIELD).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                (from, map)
            })
            .collect();
        let migrated = match engine.migrate_maps(&name, &all, batch).await {
            Ok(maps) => maps,
            Err(e) => return Ok(Json(json!({ "compatible": false, "error": format!("{:#}", e) })).into_response()),
        };
        for (doc, map) in page.documents.iter().zip(migrated) {
            checked += 1;
            let problems = candidate.validate(&map);
            if !problems.is_empty() {
                failing += 1;
                if errors.len() < 20 {
                    errors.push(json!({ "id": doc.id.to_string(), "problems": problems }));
                }
            }
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    Ok(Json(json!({ "compatible": true, "version": candidate.version, "checked": checked, "would_not_fit": failing, "errors": errors })).into_response())
}

/// A first schema inferred from up to 1,000 of the tessellation's documents:
/// every field with its type, nothing required, other fields allowed, so it
/// accepts every document there today. `present` counts the documents with
/// each field, for deciding what to make required.
pub async fn infer_schema(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    existing_tessellation(&engine, &name)?;
    let page = engine.list_documents(&name, None, 1000).await?;
    let docs: Vec<serde_json::Map<String, Value>> = page.documents.iter().map(|d| d.data_json().as_object().cloned().unwrap_or_default()).collect();
    Ok(Json(json!(hexdb_core::schema::infer(&docs))).into_response())
}

/// Options for `POST /tessellations/{name}/schemas/rollback`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaRollback {
    /// The version whose fields to restore.
    pub to: u32,
    /// Steps to run after the automatic inverse ones (e.g. set_default for removed fields).
    #[serde(default)]
    pub migration: Vec<hexdb_core::schema::Step>,
}

/// Roll back to an earlier version: a new version with its fields and the
/// inverse migration; existing documents are migrated in the background.
pub async fn rollback_schema(
    Path(name): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<SchemaRollback>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Json(input) = body?;
    existing_tessellation(&engine, &name)?;
    let version = engine.rollback_schema(&name, input.to, input.migration, &principal).await?;
    engine.audit(&principal.login, "schema.rollback", &name, json!({ "to": input.to, "version": version.version })).await;
    let migrating = engine.clone();
    let tess = name.clone();
    tokio::spawn(async move { migrating.migrate_schema(&tess).await });
    Ok((StatusCode::CREATED, Json(json!(version))).into_response())
}

/// Save the next version to apply later (same body as registering one). It
/// replaces any version saved before; writes keep following the current version.
pub async fn save_pending_schema(
    Path(name): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<hexdb_core::schema::SchemaInput>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Json(input) = body?;
    existing_tessellation(&engine, &name)?;
    let (_, version) = engine.save_pending_schema(&name, input, &principal).await?;
    engine.audit(&principal.login, "schema.save", &name, json!({ "version": version })).await;
    Ok(Json(schemas_json(&engine, &name)).into_response())
}

/// Apply the saved version: register it and migrate existing documents in the background.
pub async fn apply_pending_schema(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    existing_tessellation(&engine, &name)?;
    let version = engine.apply_pending_schema(&name, &principal).await?;
    engine.audit(&principal.login, "schema.create", &name, json!({ "version": version.version, "saved": true })).await;
    let migrating = engine.clone();
    let tess = name.clone();
    tokio::spawn(async move { migrating.migrate_schema(&tess).await });
    Ok((StatusCode::CREATED, Json(json!(version))).into_response())
}

/// Discard the saved version.
pub async fn discard_pending_schema(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    existing_tessellation(&engine, &name)?;
    if !engine.discard_pending_schema(&name)? {
        return Err(ApiError::not_found(format!("'{}' has no schema version waiting to be applied.", name)));
    }
    engine.audit(&principal.login, "schema.discard", &name, json!({})).await;
    Ok(no_content(false))
}

/// Remove every schema version (the tessellation becomes schemaless).
pub async fn drop_schemas(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    existing_tessellation(&engine, &name)?;
    if !engine.drop_schemas(&name)? {
        return Err(ApiError::not_found(format!("'{}' has no schema.", name)));
    }
    engine.audit(&principal.login, "schema.drop", &name, json!({})).await;
    Ok(no_content(false))
}

// ---------------------------------------------------------------------------
// Updates
// ---------------------------------------------------------------------------

/// The newest release, this hex's version, and on a hosted lattice what the
/// hosting service would install and the rolling update's progress. Replicas
/// pass this to the Overseer, which runs rollouts.
pub async fn get_updates(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let config = &engine.config.updates;
    let offer = if config.hosted() {
        match hexdb_core::updates::offer(&engine, config).await {
            Ok(offer) => json!(offer),
            Err(e) => json!({ "error": format!("{:#}", e) }),
        }
    } else {
        Value::Null
    };
    let target = hexdb_core::updates::target_release(&engine, config).await.ok();
    let plan = match &target {
        Some(t) if engine.is_writable() => json!(hexdb_core::updates::rollout_plan(&engine, config, t).await),
        _ => Value::Null,
    };
    Ok(Json(json!({
        "running": engine.version,
        "release": hexdb_core::updates::ReleaseCheck { hosted: config.hosted(), ..hexdb_core::updates::last_check() },
        "hosted": config.hosted(),
        "offer": offer,
        "target": target,
        "plan": plan,
        "rollout": hexdb_core::updates::rollout(),
    }))
    .into_response())
}

/// Start a rolling update to the newest release (on a hosted lattice, the one the hosting
/// service offers), one hex at a time.
pub async fn start_rollout(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let rollout = hexdb_core::updates::start_rollout(engine.clone(), engine.config.updates.clone(), &principal.login)
        .await
        .map_err(|e| ApiError::new(StatusCode::CONFLICT, "update_refused", format!("{:#}", e)))?;
    Ok((StatusCode::ACCEPTED, Json(json!(rollout))).into_response())
}

/// `GET /retire`: the retiring hexes, and whether each can be removed (administrators).
pub async fn list_retiring(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    Ok(Json(json!({ "hexes": engine.retiring_hexes().await })).into_response())
}

/// `POST /retire/{hex}`: start retiring a hex (by ID or name) before removing it (administrators; on the Overseer).
pub async fn retire_hex(Path(hex): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let view = engine.retire_hex(&hex, &principal.login).await?;
    Ok((StatusCode::ACCEPTED, Json(json!(view))).into_response())
}

/// `DELETE /retire/{hex}`: cancel a retirement (administrators; on the Overseer).
pub async fn unretire_hex(Path(hex): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    engine.unretire_hex(&hex, &principal.login).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Text analyzers: the built-in ones and those defined in hexdb.toml.
pub async fn list_analyzers(State(engine): Engine, Auth(_principal): Auth) -> ApiResult {
    let analyzers: Vec<Value> = hexdb_core::analysis::all(&engine.config.analyzers)
        .iter()
        .map(|a| json!({ "name": a.name, "description": a.description, "pipeline": a.pipeline(), "builtin": a.builtin }))
        .collect();
    Ok(Json(json!({ "analyzers": analyzers })).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyzeRequest {
    #[serde(default)]
    pub analyzer: Option<String>,
    pub text: String,
}

/// Show what an analyzer makes of some text: `{"analyzer": "english", "text": "..."}`.
pub async fn analyze(State(engine): Engine, Auth(_principal): Auth, body: Result<Json<AnalyzeRequest>, JsonRejection>) -> ApiResult {
    let Json(input) = body?;
    if input.text.len() > 100_000 {
        return Err(ApiError::invalid("text must be at most 100,000 bytes."));
    }
    let analyzer = hexdb_core::analysis::find(input.analyzer.as_deref(), &engine.config.analyzers).map_err(|e| ApiError::invalid(e.to_string()))?;
    Ok(Json(json!({
        "analyzer": analyzer.name,
        "pipeline": analyzer.pipeline(),
        "index_tokens": analyzer.index_tokens(&input.text),
        "query_tokens": analyzer.query_tokens(&input.text),
    }))
    .into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdviceParams {
    /// Also ask Claude (needs `[ai]` and an API key in the server's environment).
    #[serde(default)]
    pub ai: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShapesParams {
    pub limit: Option<usize>,
}

/// `GET /queries/shapes`: the query shapes that cost this hex the most time, across the
/// tessellations the caller manages: how often each ran, its average and slowest time,
/// documents read per match, and the indexes it used.
pub async fn query_shapes(params: Result<Query<ShapesParams>, QueryRejection>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    let Query(params) = params?;
    let limit = params.limit.unwrap_or(50).clamp(1, 500);
    let shapes: Vec<Value> = engine
        .query_stats
        .costliest(usize::MAX)
        .into_iter()
        .filter(|(tess, _)| principal.can(Permission::Manage, tess) && engine.tessellation_exists(tess))
        .take(limit)
        .map(|(tess, s)| {
            let runs = s.count.max(1) as f64;
            json!({
                "tessellation": tess,
                "shape": s.shape,
                "description": s.shape.describe(),
                "count": s.count,
                "total_millis": s.millis,
                "avg_millis": s.millis / runs,
                "max_millis": s.max_millis,
                "avg_scanned": s.scanned as f64 / runs,
                "avg_returned": s.returned as f64 / runs,
                "indexes": s.indexes,
                "last_seen": s.last_seen,
            })
        })
        .collect();
    Ok(Json(json!({ "hex": engine.name, "shapes": shapes })).into_response())
}

/// Index suggestions from the queries this tessellation has received.
pub async fn advice(
    Path(name): Path<String>,
    params: Result<Query<AdviceParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Query(params) = params?;
    existing_tessellation(&engine, &name)?;
    let shapes = engine.query_stats.shapes(&name);
    let indexes = engine.list_indexes(&name);
    let documents = engine.count_documents(&name).await?;
    let suggestions = hexdb_core::advisor::suggest(&shapes, &indexes, documents);
    let ai = if params.ai {
        match hexdb_core::advisor::ai_suggestions(&engine, &name, &shapes).await {
            Ok(list) => json!({ "available": true, "model": engine.ai_summary().get("model").cloned().unwrap_or_else(|| json!(engine.config.ai.model)), "suggestions": list }),
            Err(e) => json!({ "available": false, "error": format!("{:#}", e) }),
        }
    } else {
        Value::Null
    };
    Ok(Json(json!({
        "tessellation": name,
        "documents": documents,
        "queries_observed": shapes.iter().map(|s| s.count).sum::<u64>(),
        "suggestions": suggestions,
        "ai": ai,
        "shapes": shapes.iter().take(25).map(|s| json!({
            "shape": s.shape,
            "count": s.count,
            "avg_scanned": s.scanned as f64 / s.count.max(1) as f64,
            "avg_returned": s.returned as f64 / s.count.max(1) as f64,
            "avg_ms": s.millis / s.count.max(1) as f64,
            "indexes_used": s.indexes,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// A tessellation's indexes with their statistics.
pub async fn list_indexes(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Read, &name)?;
    existing_tessellation(&engine, &name)?;
    let indexes: Vec<Value> = engine.list_indexes(&name).iter().map(|i| index_json(&engine, &name, i)).collect();
    Ok(Json(json!({ "indexes": indexes })).into_response())
}

/// An index as the caller may see it: its counts include rows (and values) a narrower role
/// can't see, so such a caller gets null for them.
fn index_json(engine: &HexDBEngine, tess: &str, info: &hexdb_core::IndexInfo) -> Value {
    let mut index = json!(info);
    if !engine.caller_sees_all(tess) {
        index["documents"] = Value::Null;
        index["keys"] = Value::Null;
    }
    index
}

/// Create an index: `{"fields": ["status"], "name"?, "kind"?: "field" | "text", "unique"?: bool}`.
/// Builds it from the existing documents before returning 201.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetokenizeRequest {
    pub tokens: Vec<String>,
}

/// `POST /tessellations/{name}/detokenize`: `{"tokens": [...]}` gives
/// `{"values": {token: value | null}}` for vault tokens of this tessellation.
/// Needs the detokenize permission there, and a role that neither hides nor
/// masks the tokenized fields (nor a field around them). With a row filter,
/// a token gives its value only if a document the caller may read holds it.
/// Audited (the count, never the values).
pub async fn detokenize(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<DetokenizeRequest>, JsonRejection>) -> ApiResult {
    principal.require(Permission::Detokenize, &name)?;
    existing_tessellation(&engine, &name)?;
    let Json(request) = body?;
    if request.tokens.is_empty() || request.tokens.len() > 1000 {
        return Err(ApiError::invalid("Send 1-1000 tokens."));
    }
    let scope = principal.scope(&name, hexdb_core::Action::Read);
    let schemas = engine.schemas(&name);
    let vault_fields: Vec<&String> = schemas
        .last()
        .map(|v| v.fields.iter().filter(|(_, r)| r.tokenize == Some(hexdb_core::schema::Tokenize::Vault)).map(|(p, _)| p).collect())
        .unwrap_or_default();
    if vault_fields.iter().any(|f| scope.protects(f)) {
        return Err(ApiError::forbidden("Your role hides or masks a tokenized field here, so it can't read the values behind its tokens."));
    }
    let values = engine.detokenize_for(&name, &request.tokens, &scope).await?;
    let found = values.iter().filter(|v| v.is_some()).count();
    engine
        .audit(&principal.login, "token.detokenize", &name, json!({ "tokens": request.tokens.len(), "found": found }))
        .await;
    let map: serde_json::Map<String, Value> = request.tokens.iter().cloned().zip(values.into_iter().map(|v| v.map(Value::String).unwrap_or(Value::Null))).collect();
    Ok(Json(json!({ "values": map })).into_response())
}

pub async fn create_index(
    Path(name): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<hexdb_core::IndexDef>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Json(def) = body?;
    existing_tessellation(&engine, &name)?;
    let info = engine.create_index(&name, def).await?;
    engine.audit(&principal.login, "index.create", &name, json!({ "index": info.def.name, "fields": info.def.fields })).await;
    Ok((StatusCode::CREATED, Json(index_json(&engine, &name, &info))).into_response())
}

/// Drop an index.
pub async fn drop_index(Path((name, index)): Path<(String, String)>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    existing_tessellation(&engine, &name)?;
    if !engine.drop_index(&name, &index)? {
        return Err(ApiError::not_found(format!("'{}' has no index named '{}'.", name, index)));
    }
    engine.audit(&principal.login, "index.drop", &name, json!({ "index": index })).await;
    Ok(no_content(false))
}

/// List tessellations.
/// Tessellations the caller can read (administrators see all, including system ones).
pub async fn list_tessellations(State(engine): Engine, Auth(principal): Auth) -> Json<Value> {
    let list: Vec<Value> = engine
        .tessellation_details()
        .iter()
        .filter(|(name, info)| {
            if principal.is_admin() {
                return !name.starts_with('_');
            }
            info.is_user_data() && principal.can(Permission::Read, name)
        })
        .map(|(name, info)| tessellation_json(name, info))
        .collect();
    Json(json!({ "tessellations": list }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTessellation {
    pub name: String,
    pub kind: Option<String>,
}

/// Create a tessellation: `{"name": "...", "kind": "user"}` (documents, the
/// default) or `"kind": "files"` (binary files).
pub async fn create_tessellation(
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<NewTessellation>, JsonRejection>,
) -> ApiResult {
    let Json(input) = body?;
    principal.require(Permission::Write, &input.name)?;
    let kind = input.kind.as_deref().unwrap_or("user");
    if kind != "user" && kind != hexdb_core::files::FILES_KIND {
        return Err(ApiError::invalid("A tessellation's kind is \"user\" (documents) or \"files\" (binary files)."));
    }
    if kind == hexdb_core::files::FILES_KIND {
        principal.require(Permission::Upload, &input.name)?;
    }
    user_tessellation(&engine, &input.name)?;
    let created = if kind == "user" { engine.create_tessellation(&input.name, "user")? } else { engine.create_files_tessellation(&input.name).await? };
    if !created {
        return Err(ApiError::conflict(format!("Tessellation '{}' already exists.", input.name)));
    }
    let info = engine.tessellation_info(&input.name).ok_or_else(|| ApiError::not_found("Tessellation vanished."))?;
    engine.audit(&principal.login, "tessellation.create", &input.name, json!({})).await;
    let response = respond(StatusCode::CREATED, tessellation_json(&input.name, &info), false);
    Ok(with_location(response, &format!("/tessellations/{}", input.name)))
}

/// One tessellation, with its document count.
pub async fn get_tessellation(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    if engine.is_system_tessellation(&name) {
        principal.require_action(Action::Status)?;
    } else {
        principal.require(Permission::Read, &name)?;
    }
    let info = engine
        .tessellation_info(&name)
        .ok_or_else(|| ApiError::not_found(format!("Tessellation '{}' not found.", name)))?;
    let mut body = tessellation_json(&name, &info);
    body["links"] = json!(engine
        .parent_links(&name)
        .into_iter()
        .map(|(field, link)| json!({ "field": field, "tessellation": link.tessellation, "on_delete": link.on_delete, "enforce": link.enforce }))
        .collect::<Vec<_>>());
    body["children"] = json!(engine.child_links(&name));
    if info.quota.is_some() {
        let usage = engine.tessellation_usage(&name).await?;
        body["quota_used"] = json!({ "bytes": usage.bytes, "files": usage.files });
    }
    // Whether uploads here wait for review, so clients can say so up front.
    if let Some(rule) = engine.approval_rule(&name).await? {
        body["approvals"] = json!({ "enabled": true, "required": rule.required, "reviewers": rule.reviewers.len() });
    }
    // Counted as the caller sees it (a role's row filter narrows it).
    body["document_count"] = json!(engine.count_matching(&name, &hexdb_core::filter::Filter::all()).await?);
    Ok(Json(body).into_response())
}

/// `PUT /tessellations/{name}/quota`: `{"mb", "files"}` (either may be left
/// out or 0), or `null` to remove the limits. Files tessellations; needs manage.
pub async fn set_quota(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<Value>, JsonRejection>) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    let Json(body) = body?;
    let quota: Option<hexdb_core::catalog::TessQuota> = serde_json::from_value(body).map_err(|e| ApiError::invalid(e.to_string()))?;
    engine.set_tessellation_quota(&name, quota.clone())?;
    engine.audit(&principal.login, "tessellation.quota", &name, json!({ "quota": quota })).await;
    let usage = engine.tessellation_usage(&name).await?;
    Ok(Json(json!({ "quota": engine.tessellation_quota(&name), "used_bytes": usage.bytes, "used_files": usage.files })).into_response())
}

/// Delete a tessellation and all of its documents.
pub async fn delete_tessellation(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require(Permission::Manage, &name)?;
    if engine.tessellation_exists(&name) && engine.is_system_tessellation(&name) {
        return Err(ApiError::forbidden(format!("'{}' is a system tessellation and can't be deleted.", name)));
    }
    if !engine.delete_tessellation(&name).await? {
        return Err(ApiError::not_found(format!("Tessellation '{}' not found.", name)));
    }
    engine.audit(&principal.login, "tessellation.delete", &name, json!({})).await;
    Ok(no_content(false))
}

// ---------------------------------------------------------------------------
// Documents
// ---------------------------------------------------------------------------

/// List documents, with optional filter, sort and paging:
/// `?filter=<JSON>&sort=-views,title&limit=100&offset=0&after=<id>`.
/// Without `sort`, results are in ID order and `next` pages forward via `after`.
pub async fn list_docs(
    Path(tess): Path<String>,
    params: Result<Query<ListParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    principal.require(Permission::Read, &tess)?;
    let Query(params) = params?;
    let filter = parse_filter_param(params.filter.as_deref())?;
    let sort = parse_sort_text(params.sort.as_deref().unwrap_or(""))?;
    let fields = params.fields.as_deref().map(split_fields);
    run_query(&engine, &tess, &filter, sort, params.limit, params.offset, params.after.as_deref(), fields, params.total.unwrap_or(true)).await
}

/// Query documents with a JSON body:
/// `{"filter": {...}, "sort": "-views" | [{"field", "descending"}], "limit", "offset", "after"}`.
pub async fn query_docs(
    Path(tess): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<QueryRequest>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Read, &tess)?;
    let Json(request) = body?;
    if let Some(mut near) = request.near {
        if request.sort.is_some() || request.offset.is_some() || request.after.is_some() || request.limit.is_some() {
            return Err(ApiError::invalid("A similarity search (near) returns the k best matches in order; it takes no sort, limit, offset or after."));
        }
        existing_tessellation(&engine, &tess)?;
        near.filter = Some(Filter::parse(&request.filter)?);
        let page = engine.similar_documents(&tess, &near).await?;
        let fields = request.fields.map(FieldList::paths);
        let documents = match &fields {
            Some(f) if !f.is_empty() => {
                let mut f = f.clone();
                f.push("_score".into());
                Value::Array(page.documents.iter().map(|d| hexdb_core::project(&d.to_api_json(), &f)).collect())
            }
            _ => docs_json(&page.documents),
        };
        return Ok(Json(json!({ "documents": documents, "total": null, "next": null, "plan": { "indexes": page.indexes, "scanned": page.scanned, "index_entries": page.index_entries } })).into_response());
    }
    let sort = match request.sort {
        Some(SortSpec::Text(text)) => parse_sort_text(&text)?,
        Some(SortSpec::Keys(keys)) => keys,
        None => Vec::new(),
    };
    let fields = request.fields.map(FieldList::paths);
    run_query(&engine, &tess, &request.filter, sort, request.limit, request.offset, request.after.as_deref(), fields, request.total.unwrap_or(true)).await
}

/// Count documents, optionally only those matching `?filter=<JSON>`.
pub async fn count_docs(
    Path(tess): Path<String>,
    params: Result<Query<CountParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    principal.require(Permission::Read, &tess)?;
    let Query(params) = params?;
    existing_tessellation(&engine, &tess)?;
    let filter = Filter::parse(&parse_filter_param(params.filter.as_deref())?)?;
    Ok(Json(json!({ "count": engine.count_matching(&tess, &filter).await? })).into_response())
}

/// Get a document.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetParams {
    /// Comma-separated field paths to return.
    pub fields: Option<String>,
}

pub async fn get_doc(
    Path((tess, id)): Path<(String, String)>,
    params: Result<Query<GetParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    principal.require(Permission::Read, &tess)?;
    let Query(params) = params?;
    user_tessellation(&engine, &tess)?;
    match engine.get_document_versioned(&tess, &id).await? {
        Some((doc, version)) => {
            let json = match params.fields.as_deref().map(split_fields) {
                Some(f) if !f.is_empty() => hexdb_core::project(&doc.to_api_json(), &f),
                _ => doc.to_api_json(),
            };
            let mut response = Json(json).into_response();
            let version = Ulid::from_string(&id).map_or(hexdb_core::partitioning::DocVersion { generation: 0, seq: version }, |id| engine.doc_version(&tess, id, version));
            if let Ok(etag) = HeaderValue::from_str(&format!("\"{}\"", version)) {
                response.headers_mut().insert(header::ETAG, etag);
            }
            Ok(response)
        }
        None => Err(ApiError::not_found(format!("Document {} not found in '{}'.", id, tess))),
    }
}

/// Insert a document. Returns 201 with the stored document.
pub async fn insert_doc(
    Path(tess): Path<String>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?;

    let outcome = engine.insert_documents(&tess, vec![body], params.expiry(), idem).await?;
    let doc = &outcome.value[0];
    let response = respond(StatusCode::CREATED, doc.to_api_json(), outcome.replayed);
    Ok(with_location(response, &format!("/{}/{}", tess, doc.id)))
}

/// Replace a document's fields.
pub async fn replace_doc(
    Path((tess, id)): Path<(String, String)>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?;
    let outcome = engine.replace_document(&tess, &id, body, params.expiry(), idem).await?;
    Ok(respond(StatusCode::OK, outcome.value.to_api_json(), outcome.replayed))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpsertRequest {
    /// Field(s) that identify a document, e.g. `["external_id"]` or `"sku"`.
    pub key: FieldList,
    pub documents: Vec<Value>,
}

/// Insert or replace documents matched by key fields:
/// `{"key": ["external_id"], "documents": [...]}` returns `{"inserted", "replaced", "ids"}`.
pub async fn upsert_docs(
    Path(tess): Path<String>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?.map(IdempotencyKey::compact);
    let input: UpsertRequest = serde_json::from_value(body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let key = input.key.paths();
    let outcome = engine.upsert_documents(&tess, &key, input.documents, params.expiry(), idem).await?;
    Ok(respond(StatusCode::OK, serde_json::to_value(&outcome.value).unwrap_or_default(), outcome.replayed))
}

/// Merge fields into a document (a `null` field removes it).
pub async fn patch_doc(
    Path((tess, id)): Path<(String, String)>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?;
    let outcome = engine.patch_document(&tess, &id, body, params.expiry(), idem).await?;
    Ok(respond(StatusCode::OK, outcome.value.to_api_json(), outcome.replayed))
}

/// Delete a document. Returns 204, or 404 if it doesn't exist.
pub async fn delete_doc(
    Path((tess, id)): Path<(String, String)>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult {
    // Deleting a file (a move to the trash) needs `delete`; deleting a document needs `write`.
    let files = engine.tessellation_info(&tess).is_some_and(|i| i.is_files());
    principal.require(if files { Permission::Delete } else { Permission::Write }, &tess)?;
    user_tessellation(&engine, &tess)?;
    let idem = idempotency(&principal, &headers, &method, &uri, None)?;
    let batch = ulid::Ulid::generate();
    let context = hexdb_core::engine::deletes::DeleteContext { batch: Some(batch), ..Default::default() };
    let outcome = hexdb_core::engine::deletes::with_delete_context(context, engine.delete_document(&tess, &id, idem)).await?;
    if !outcome.value {
        return Err(ApiError::not_found(format!("Document {} not found in '{}'.", id, tess)));
    }
    let mut response = no_content(outcome.replayed);
    if !outcome.replayed {
        audit_batch(&engine, &principal, &batch, "data.delete.cascade", &tess).await;
        if let Ok(value) = HeaderValue::from_str(&batch.to_string()) {
            response.headers_mut().insert(DELETE_BATCH_HEADER, value);
        }
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// Bulk
// ---------------------------------------------------------------------------

/// `DELETE /{tess}/_folders/{*path}?recursive=true&dry_run=true&expect=N&all=true`.
#[derive(Deserialize, Default)]
pub struct FolderDeleteParams {
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub dry_run: bool,
    pub expect: Option<usize>,
}

impl FolderDeleteParams {
    fn options(&self) -> hexdb_core::engine::deletes::DeleteOptions {
        hexdb_core::engine::deletes::DeleteOptions { all: self.all, dry_run: self.dry_run, expect: self.expect }
    }
}

/// `DELETE /{tess}/_folders`: the root folder (recursive needs all=true).
pub async fn delete_root_folder(
    Path(tess): Path<String>,
    params: Result<Query<FolderDeleteParams>, QueryRejection>,
    state: State<Arc<HexDBEngine>>,
    auth: Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult {
    delete_folder(Path((tess, String::new())), params, state, auth, method, uri, headers).await
}

/// Delete the files in a folder (with `recursive`, everything below it too)
/// as one restorable delete batch.
pub async fn delete_folder(
    Path((tess, path)): Path<(String, String)>,
    params: Result<Query<FolderDeleteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult {
    principal.require(Permission::Delete, &tess)?;
    let Query(params) = params?;
    existing_tessellation(&engine, &tess)?;
    let idem = if params.dry_run { None } else { idempotency(&principal, &headers, &method, &uri, None)? };
    let outcome = engine.delete_folder(&tess, &path, params.recursive, params.options(), idem).await?;
    let summary = outcome.value;
    if let (Some(batch), false) = (&summary.batch, outcome.replayed) {
        let details = json!({ "batch": batch, "folder": format!("/{}", path.trim_start_matches('/')), "recursive": params.recursive, "total": summary.total, "deleted": summary.deleted });
        engine.audit(&principal.login, "data.delete.folder", &tess, details).await;
    }
    Ok(respond(StatusCode::OK, serde_json::to_value(&summary).unwrap_or_default(), outcome.replayed))
}

/// Record a batch in the audit trail if it was more than one plain delete
/// (several documents, a cascade, or detached links).
async fn audit_batch(engine: &HexDBEngine, principal: &hexdb_core::auth::Principal, batch: &ulid::Ulid, action: &str, target: &str) {
    let Ok(Some(record)) = engine.delete_batch(&batch.to_string()).await else { return };
    let fields = record.data_json();
    let total: u64 = fields["counts"].as_object().map(|c| c.values().filter_map(Value::as_u64).sum()).unwrap_or(0);
    let detached = fields["detached"].as_array().is_some_and(|d| !d.is_empty());
    if total > 1 || detached {
        let details = json!({ "batch": batch.to_string(), "deleted": fields["counts"], "detached": fields["detached"].as_array().map_or(0, Vec::len) });
        engine.audit(&principal.login, action, target, details).await;
    }
}

/// Who may see a delete batch: the auditors, whoever deleted it, and anyone
/// who can read every tessellation it deleted from.
fn may_see_batch(principal: &hexdb_core::auth::Principal, record: &Value) -> bool {
    principal.has(Action::Audit)
        || record["by"].as_str() == Some(principal.login.as_str())
        || record["counts"].as_object().is_some_and(|c| c.keys().all(|t| principal.can(Permission::Read, t)))
}

/// `GET /deletes`: delete batches, newest first. Auditors see every batch;
/// others see their own.
pub async fn list_deletes(params: Result<Query<hexdb_core::engine::deletes::DeletesQuery>, QueryRejection>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    let Query(mut query) = params?;
    if !principal.has(Action::Audit) {
        query.by = Some(principal.login.clone());
    }
    let (batches, total) = engine.delete_batches(&query).await?;
    Ok(Json(json!({ "batches": batches, "total": total })).into_response())
}

/// `GET /deletes/{batch}`: the record, and what's still in the trash.
pub async fn get_delete(Path(batch): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    let missing = || ApiError::not_found(format!("There's no delete batch {}.", batch));
    let record = engine.delete_batch(&batch).await?.ok_or_else(missing)?;
    let mut body = hexdb_core::engine::deletes::batch_json(&record);
    if !may_see_batch(&principal, &body) {
        return Err(missing());
    }
    let trashed: Vec<Value> = engine
        .trashed_documents(&batch)
        .await?
        .iter()
        .map(|d| json!({ "tessellation": d.tessellation, "id": d.id.to_string() }))
        .collect();
    body["in_trash"] = json!(trashed);
    Ok(Json(body).into_response())
}

/// The permissions a restore or purge of a batch needs: write on its
/// document tessellations, `restore` or `delete` on its files tessellations.
fn require_batch(engine: &HexDBEngine, principal: &hexdb_core::auth::Principal, record: &Value, files_permission: Permission) -> Result<(), ApiError> {
    for tess in record["counts"].as_object().map(|c| c.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        let files = engine.tessellation_info(&tess).is_some_and(|i| i.is_files());
        principal.require(if files { files_permission } else { Permission::Write }, &tess)?;
    }
    Ok(())
}

#[derive(Deserialize, Default)]
pub struct RestoreBatchParams {
    #[serde(default)]
    pub skip_existing: bool,
}

/// `POST /deletes/{batch}/restore`: put back everything the batch deleted, in one commit.
pub async fn restore_delete(
    Path(batch): Path<String>,
    params: Result<Query<RestoreBatchParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    let Query(params) = params?;
    let record = engine.delete_batch(&batch).await?.ok_or_else(|| ApiError::not_found(format!("There's no delete batch {}.", batch)))?;
    require_batch(&engine, &principal, &record.data_json(), Permission::Restore)?;
    let summary = engine.restore_batch(&batch, params.skip_existing).await?;
    engine.audit(&principal.login, "data.restore", &batch, json!({ "restored": summary.restored, "skipped": summary.skipped.len(), "relinked": summary.relinked })).await;
    Ok(Json(json!(summary)).into_response())
}

/// `DELETE /deletes/{batch}`: delete what the batch still has in the trash, for good.
pub async fn purge_delete(Path(batch): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    let record = engine.delete_batch(&batch).await?.ok_or_else(|| ApiError::not_found(format!("There's no delete batch {}.", batch)))?;
    require_batch(&engine, &principal, &record.data_json(), Permission::Delete)?;
    let purged = engine.purge_batch(&batch).await?;
    engine.audit(&principal.login, "data.purge", &batch, json!({ "purged": purged })).await;
    Ok(Json(json!({ "batch": batch, "purged": purged })).into_response())
}

/// The delete batch a `DELETE /{tess}/{id}` made, to restore it.
pub const DELETE_BATCH_HEADER: &str = "x-hexdb-delete-batch";

/// Insert many documents atomically. Body: an array, or `{"documents": [...]}`.
pub async fn bulk_insert(
    Path(tess): Path<String>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    // The response lists IDs only, so the stored result does too.
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?.map(IdempotencyKey::compact);
    let outcome = engine.insert_documents(&tess, bulk_items(body)?, params.expiry(), idem).await?;
    Ok(respond(StatusCode::CREATED, ids_json(&outcome.value), outcome.replayed))
}

/// Replace many documents atomically. Each item must include its `id`.
pub async fn bulk_replace(
    Path(tess): Path<String>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    // The response lists IDs only, so the stored result does too.
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?.map(IdempotencyKey::compact);
    let targets = bulk_targets(bulk_items(body)?)?;
    let outcome = engine.replace_documents(&tess, targets, params.expiry(), idem).await?;
    Ok(respond(StatusCode::OK, ids_json(&outcome.value), outcome.replayed))
}

/// Merge-patch many documents atomically. Each item must include its `id`.
pub async fn bulk_patch(
    Path(tess): Path<String>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    user_tessellation(&engine, &tess)?;
    // The response lists IDs only, so the stored result does too.
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?.map(IdempotencyKey::compact);
    let targets = bulk_targets(bulk_items(body)?)?;
    let outcome = engine.patch_documents(&tess, targets, params.expiry(), idem).await?;
    Ok(respond(StatusCode::OK, ids_json(&outcome.value), outcome.replayed))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequest {
    #[serde(default)]
    pub filter: Value,
    pub update: Value,
    /// Required with a missing or empty filter: yes, every document.
    #[serde(default)]
    pub all: bool,
}

/// `POST /{tess}/_delete`: `{"filter", "all", "dry_run", "expect"}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRequest {
    #[serde(default)]
    pub filter: Value,
    #[serde(flatten)]
    pub options: hexdb_core::engine::deletes::DeleteOptions,
}

/// Delete every document matching a filter, and what cascades from them, as
/// one atomic delete batch that can be restored. A missing or empty filter
/// needs `"all": true`; `dry_run` previews; `expect` guards against deleting
/// more than a preview showed.
pub async fn delete_where(
    Path(tess): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let files = engine.tessellation_info(&tess).is_some_and(|i| i.is_files());
    principal.require(if files { Permission::Delete } else { Permission::Write }, &tess)?;
    let Json(body) = body?;
    existing_tessellation(&engine, &tess)?;
    let request: DeleteRequest = serde_json::from_value(body.clone()).map_err(|e| ApiError::invalid(e.to_string()))?;
    let idem = if request.options.dry_run { None } else { idempotency(&principal, &headers, &method, &uri, Some(&body))? };
    let outcome = engine.delete_where(&tess, &request.filter, request.options, idem).await?;
    let summary = outcome.value;
    if let (Some(batch), false) = (&summary.batch, outcome.replayed) {
        let details = json!({ "batch": batch, "total": summary.total, "deleted": summary.deleted, "detached": summary.detached, "all": request.options.all });
        engine.audit(&principal.login, "data.delete.filter", &tess, details).await;
    }
    Ok(respond(StatusCode::OK, serde_json::to_value(&summary).unwrap_or_default(), outcome.replayed))
}

/// Merge-patch every document matching a filter, atomically:
/// `{"filter": {"status": "draft"}, "update": {"status": "published"}}`.
pub async fn update_where(
    Path(tess): Path<String>,
    params: Result<Query<WriteParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Write, &tess)?;
    let (Query(params), Json(body)) = (params?, body?);
    existing_tessellation(&engine, &tess)?;
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?;
    let request: UpdateRequest = serde_json::from_value(body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let outcome = engine
        .update_where(&tess, &request.filter, &request.update, params.expiry(), request.all, idem)
        .await?;
    Ok(respond(StatusCode::OK, serde_json::to_value(&outcome.value).unwrap_or_default(), outcome.replayed))
}

// ---------------------------------------------------------------------------
// Users and roles
// ---------------------------------------------------------------------------

fn user_response(outcome: Outcome<users::UserView>, status: StatusCode) -> Response {
    respond(status, serde_json::to_value(&outcome.value).unwrap_or_default(), outcome.replayed)
}

/// List users.
pub async fn list_users(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    Ok(Json(json!({ "users": users::list_users(&engine).await? })).into_response())
}

/// Create a user: `{"login", "password", "email_address", "roles": [{"name", "tessellations": [...]}]}`.
pub async fn create_user(
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(body) = body?;
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?;
    let input: NewUser = serde_json::from_value(body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let outcome = users::create_user(&engine, input, idem).await?;
    if !outcome.replayed {
        engine.audit(&principal.login, "user.create", &outcome.value.login, json!({ "roles": outcome.value.roles })).await;
    }
    let location = format!("/users/{}", outcome.value.id);
    Ok(with_location(user_response(outcome, StatusCode::CREATED), &location))
}

/// Get a user by ID or login.
pub async fn get_user(Path(user): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    match users::get_user(&engine, &user).await? {
        Some(view) => Ok(Json(view).into_response()),
        None => Err(ApiError::not_found(format!("User '{}' not found.", user))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn change_user(
    principal: &hexdb_core::Principal,
    engine: &HexDBEngine,
    user: &str,
    full_replace: bool,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(body) = body?;
    let idem = idempotency(principal, headers, method, uri, Some(&body))?;
    let fields: Vec<String> = body.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let changes: UserChanges = serde_json::from_value(body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let outcome = users::update_user(engine, user, changes, full_replace, idem).await?;
    if !outcome.replayed {
        // Which fields changed, and the resulting roles and lock state (never the password).
        let details = json!({ "fields": fields, "roles": outcome.value.roles, "is_locked": outcome.value.is_locked, "use_mfa": outcome.value.use_mfa });
        engine.audit(&principal.login, "user.update", &outcome.value.login, details).await;
    }
    Ok(user_response(outcome, StatusCode::OK))
}

/// Replace a user's editable fields (`email_address` and `roles` required).
pub async fn replace_user(
    Path(user): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    change_user(&principal, &engine, &user, true, &method, &uri, &headers, body).await
}

/// Change some of a user's fields.
pub async fn patch_user(
    Path(user): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    change_user(&principal, &engine, &user, false, &method, &uri, &headers, body).await
}

/// Delete a user.
pub async fn delete_user(
    Path(user): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult {
    principal.require_admin()?;
    let idem = idempotency(&principal, &headers, &method, &uri, None)?;
    let outcome = users::delete_user(&engine, &user, idem).await?;
    if !outcome.value {
        return Err(ApiError::not_found(format!("User '{}' not found.", user)));
    }
    if !outcome.replayed {
        engine.audit(&principal.login, "user.delete", &user, json!({})).await;
    }
    Ok(no_content(outcome.replayed))
}

// ---------------------------------------------------------------------------
// Joining the lattice
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinRequest {
    /// The administrator's password again: the answer contains the lattice secret.
    pub password: String,
}

fn host_part(endpoint: &str) -> &str {
    endpoint.rsplit_once(':').map(|(h, _)| h).unwrap_or(endpoint)
}

fn port_part(endpoint: &str) -> &str {
    endpoint.rsplit_once(':').map(|(_, p)| p).unwrap_or("7702")
}

/// What another hex needs to join this lattice: the lattice name, seed
/// addresses, and the shared secret, as config snippets (admins, with password).
pub async fn join_info(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<JoinRequest>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    // It hands out the lattice secret: the password re-check is under the sign-in lockout.
    hexdb_core::auth::check_reauth(&engine, &principal.login, &client).await?;
    if !users::verify_password(&engine, &principal.user_id, &input.password).await? {
        hexdb_core::auth::reauth_failed(&engine, &principal.login, &client, "lattice.join_info").await;
        return Err(ApiError::forbidden("The password is wrong."));
    }
    let config = &engine.config;
    // Seeds: this hex's discovery address as others can reach it, plus every active peer's.
    let own_host = config
        .network
        .advertise_host
        .clone()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| host_part(&config.network.discovery_endpoint).to_string());
    let mut seeds = vec![format!("{}:{}", own_host, port_part(&config.network.discovery_endpoint))];
    for member in engine.peers.lock().await.iter().filter(|m| m.status == "active") {
        if !seeds.contains(&member.hex.ip) {
            seeds.push(member.hex.ip.clone());
        }
    }
    let loopback = matches!(own_host.as_str(), "127.0.0.1" | "localhost" | "::1" | "0.0.0.0");
    let (secret_key, secret_value) = if config.network.lattice_secret.trim().is_empty() {
        ("storage.encryption_key", config.storage.encryption_key.clone())
    } else {
        ("network.lattice_secret", config.network.lattice_secret.clone())
    };
    let peers = seeds.iter().map(|s| format!("\"{}\"", s)).collect::<Vec<_>>().join(", ");
    let main_toml = format!(
        "[network]\nlattice_name = \"{}\"\npeers = [{}]\n# This hex's own addresses; on another machine, bind 0.0.0.0 and set advertise_host.\napi_endpoint = \"0.0.0.0:7700\"\ndiscovery_endpoint = \"0.0.0.0:7702\"\n",
        config.network.lattice_name, peers
    );
    let local_toml = if secret_key == "network.lattice_secret" && config.storage.key.is_set() {
        // A customer-managed key: the new hex keeps its data under the same key, so revoking it covers every hex.
        format!("[network]
lattice_secret = \"{}\"

# This lattice's data is under a customer-managed key: the new hex needs the same
# wrapped key, and credentials for the key service in its environment.
{}", secret_value, config.storage.key.toml())
    } else if secret_key == "network.lattice_secret" {
        format!("[network]\nlattice_secret = \"{}\"\n\n[storage]\n# Its own key for data at rest; generate one with the CLI: hexdb secret\nencryption_key = \"\"\n", secret_value)
    } else if config.storage.key.is_set() {
        // A customer-managed key: hand out the wrapped key, never the unwrapped one.
        format!("# This lattice authenticates hexes with a key derived from the storage key,\n# a customer-managed key: the new hex needs the same wrapped key, and\n# credentials for the key service in its environment.\n{}", config.storage.key.toml())
    } else {
        format!("# This lattice authenticates hexes with a key derived from the storage key,\n# so the new hex needs the same one. Setting network.lattice_secret on every\n# hex instead lets each keep its own storage key.\n[storage]\nencryption_key = \"{}\"\n", secret_value)
    };
    let mut notes = vec![
        "Put the first snippet in the new hex's hexdb.toml and the second in hexdb.local.toml (keep that file private).".to_string(),
        "The new hex finds the lattice through the seed addresses, takes a full copy of the data, and then follows the Overseer.".to_string(),
        "To try a second hex on this machine: hexdb lattice spawn --count 1 (from the folder with this hex's hexdb.toml).".to_string(),
        "To make it the lattice's Oracle (it answers the AI questions and keeps no data), add [identity] role = \"oracle\".".to_string(),
    ];
    if loopback {
        notes.push(format!(
            "This hex's discovery address is {}, which only this machine can reach. For hexes on other machines, bind discovery_endpoint to 0.0.0.0 (or the machine's address) and set network.advertise_host.",
            config.network.discovery_endpoint
        ));
    }
    if config.tls.enabled() {
        notes.push("This lattice uses TLS: the new hex needs [tls] with a certificate, and tls.ca_file if the certificates are private.".into());
    }
    engine.audit(&principal.login, "lattice.join_info", &config.network.lattice_name, json!({ "secret": secret_key })).await;
    Ok(Json(json!({
        "lattice_name": config.network.lattice_name,
        "seeds": seeds,
        "tls": config.tls.enabled(),
        "secret_setting": secret_key,
        "hexdb_toml": main_toml,
        "hexdb_local_toml": local_toml,
        "notes": notes,
    }))
    .into_response())
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

fn settings_json(engine: &HexDBEngine) -> Result<Value, ApiError> {
    use hexdb_core::settings;
    let overrides = settings::load_overrides(&engine.config.storage_dir(), &engine.keys())?;
    let defaults = hexdb_core::HexConfig::default();
    let live = engine.live();
    let mut pending = false;
    let list: Vec<Value> = settings::SETTINGS
        .iter()
        .map(|def| {
            // What the running hex uses: live settings change immediately, others at startup.
            let running = match def.key {
                "limits.max_document_kb" => json!(live.max_document_kb),
                "storage.disk_mb" => json!(live.disk_mb),
                "security.session_hours" => json!(live.session_hours),
                "security.audit_retention_days" => json!(live.audit_retention_days),
                "security.access_log_days" => json!(live.access_log_days),
                "storage.change_history_hours" => json!(live.change_history_hours),
                "storage.change_history_mb" => json!(live.change_history_mb),
                "replication.min_acks" => json!(live.min_acks),
                "replication.ack_timeout_ms" => json!(live.ack_timeout_ms),
                key => settings::get(&engine.config, key).unwrap_or(Value::Null),
            };
            let saved = overrides.get(def.key).cloned();
            let restart = saved.as_ref().is_some_and(|s| *s != running);
            pending |= restart;
            json!({
                "key": def.key,
                "kind": def.kind,
                "min": def.min,
                "max": def.max,
                "unit": def.unit,
                "live": def.live,
                "description": def.description,
                "value": running,
                "saved": saved,
                "default": settings::get(&defaults, def.key),
                "restart_required": restart,
            })
        })
        .collect();
    Ok(json!({
        "settings": list,
        "restart_required": pending,
        "config_file": engine.config.source.as_ref().map(|p| p.display().to_string()),
        "config": settings::redacted(&engine.config),
        "disk_used_bytes": engine.disk_used_bytes(),
    }))
}

/// Runtime settings, and the effective configuration with secrets hidden (admins).
/// The partition map this hex routes by (administrators). In 2.6 every lattice is one
/// partition; see `hexdb_core::partitioning`.
pub async fn get_partitions(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let map = engine.partition_map();
    // Names for the map's hexes, and the hexes that could form a new partition (stage 4).
    let mut names = serde_json::Map::new();
    for member in engine.peers.lock().await.iter() {
        names.insert(member.hex.id.clone(), json!(member.hex.name));
    }
    names.insert(engine.id.to_string(), json!(engine.name));
    let candidates: Vec<Value> = engine
        .partition_candidates()
        .await
        .into_iter()
        .map(|h| json!({ "id": h.id, "name": h.name, "join_as": h.join_as, "role": h.role, "version": h.version, "region": h.region, "ram_mb": h.ram_mb, "disk_mb": h.disk_mb }))
        .collect();
    // Slice moves, newest first (the last 20).
    let moves: Vec<Value> = engine.slice_moves().await.unwrap_or_default().into_iter().take(20).map(|m| json!(m)).collect();
    Ok(Json(json!({
        "names": names,
        "candidates": candidates,
        "moves": moves,
        "rebalancing": engine.rebalancing().await.ok(),
        "cut_interval_ms": engine.config.partitioning.cut_interval_ms,
        "enabled": engine.config.partitioning.enabled,
        "epoch": map.epoch,
        "partitions": map.partitions.iter().map(|p| json!({ "id": p.id, "slices": hexdb_core::slicing::list(p.slices), "hexes": p.hexes })).collect::<Vec<_>>(),
        "this_hex": map.partition_of_hex(&engine.id.to_string()),
        "sends_epochs": engine.sends_partition_epochs().await,
        "rejected_versions": engine.rejected_partition_maps(),
        "last_cut_ms": engine.last_cut_ms(),
    }))
    .into_response())
}

#[derive(Deserialize)]
pub struct PartitionInput {
    pub id: u32,
    /// Slice numbers, 0 to 63.
    pub slices: Vec<u32>,
    /// Hex IDs.
    pub hexes: Vec<String>,
}

#[derive(Deserialize)]
pub struct SetPartitions {
    /// The administrator's password again: this changes where every write goes.
    pub password: String,
    pub partitions: Vec<PartitionInput>,
}

/// Sets the partitions, their hexes and slices (administrators, on the Overseer of partition
/// 0). An empty lattice takes the layout at once; one with documents gets the hexes now and
/// its slices move to the layout one at a time (see `apply_partition_layout`).
pub async fn put_partitions(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<SetPartitions>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    hexdb_core::auth::check_reauth(&engine, &principal.login, &client).await?;
    if !users::verify_password(&engine, &principal.user_id, &input.password).await? {
        hexdb_core::auth::reauth_failed(&engine, &principal.login, &client, "partitions.set").await;
        return Err(ApiError::forbidden("The password is wrong."));
    }
    if input.partitions.len() > 64 {
        return Err(ApiError::invalid("A lattice can have at most 64 partitions."));
    }
    let mut partitions = Vec::with_capacity(64);
    for p in input.partitions {
        if p.slices.len() > hexdb_core::slicing::SLICES as usize {
            return Err(ApiError::invalid("A partition can hold at most 64 slices."));
        }
        if p.hexes.len() > 10_000 {
            return Err(ApiError::invalid("A partition can have at most 10,000 hex IDs."));
        }
        let mut mask: hexdb_core::slicing::SliceMask = 0;
        for slice in p.slices {
            if slice >= hexdb_core::slicing::SLICES {
                return Err(ApiError::invalid(format!("Slice {} doesn't exist: slices are 0 to {}.", slice, hexdb_core::slicing::SLICES - 1)));
            }
            mask |= 1u64 << slice;
        }
        partitions.push(hexdb_core::partitioning::Partition { id: p.id, slices: mask, hexes: p.hexes });
    }
    let map = engine.apply_partition_layout(partitions).await?;
    engine
        .audit(&principal.login, "partitions.set", "partition map", json!({ "epoch": map.epoch, "partitions": map.partitions.iter().map(|p| json!({ "id": p.id, "slices": hexdb_core::slicing::count(p.slices), "hexes": p.hexes })).collect::<Vec<_>>() }))
        .await;
    get_partitions(State(engine), Auth(principal)).await
}

#[derive(Deserialize)]
pub struct FormPartition {
    /// The administrator's password again, as for any map change.
    pub password: String,
    /// IDs of waiting hexes (from `candidates` in `GET /status/partitions`).
    pub hexes: Vec<String>,
}

/// Forms a new partition of waiting hexes (stage 4; administrators, on the Overseer of
/// partition 0). It owns no slices until slices move to it.
pub async fn form_partition(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<FormPartition>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    hexdb_core::auth::check_reauth(&engine, &principal.login, &client).await?;
    if !users::verify_password(&engine, &principal.user_id, &input.password).await? {
        hexdb_core::auth::reauth_failed(&engine, &principal.login, &client, "partitions.form").await;
        return Err(ApiError::forbidden("The password is wrong."));
    }
    let (id, map) = engine.form_partition(input.hexes.clone()).await?;
    engine.audit(&principal.login, "partitions.form", "partition map", json!({ "epoch": map.epoch, "partition": id, "hexes": input.hexes })).await;
    get_partitions(State(engine), Auth(principal)).await
}

#[derive(Deserialize)]
pub struct MoveSlice {
    pub password: String,
    pub slice: u32,
    /// The partition the slice moves to.
    pub to: u32,
}

/// Starts moving a slice to another partition (stage 4; administrators, on the Overseer of
/// partition 0). One slice moves at a time; `GET /status/partitions` shows how it goes.
pub async fn move_slice(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<MoveSlice>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    hexdb_core::auth::check_reauth(&engine, &principal.login, &client).await?;
    if !users::verify_password(&engine, &principal.user_id, &input.password).await? {
        hexdb_core::auth::reauth_failed(&engine, &principal.login, &client, "partitions.move").await;
        return Err(ApiError::forbidden("The password is wrong."));
    }
    let mv = engine.start_move(input.slice, input.to).await?;
    engine.audit(&principal.login, "partitions.move", "partition map", json!({ "slice": mv.slice, "from": mv.from, "to": mv.to, "move": mv.id.to_string() })).await;
    Ok((StatusCode::ACCEPTED, Json(json!(mv))).into_response())
}

#[derive(Deserialize)]
pub struct AbortMove {
    pub password: String,
}

/// The administrator's password again, for a change to where the lattice's data lives.
async fn partition_reauth(engine: &HexDBEngine, principal: &hexdb_core::Principal, client: &str, password: &str, action: &str) -> Result<(), ApiError> {
    principal.require_admin()?;
    hexdb_core::auth::check_reauth(engine, &principal.login, client).await?;
    if !users::verify_password(engine, &principal.user_id, password).await? {
        hexdb_core::auth::reauth_failed(engine, &principal.login, client, action).await;
        return Err(ApiError::forbidden("The password is wrong."));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct UndoMove {
    pub password: String,
    /// The finished move to undo (its `id` in `moves`).
    pub id: String,
}

/// Moves a finished move's slice back, pausing rebalancing so it isn't moved again.
pub async fn undo_slice_move(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<UndoMove>, JsonRejection>,
) -> ApiResult {
    let Json(input) = body?;
    partition_reauth(&engine, &principal, &client, &input.password, "partitions.move.undo").await?;
    let id = ulid::Ulid::from_string(&input.id).map_err(|_| ApiError::invalid("id must be a move's ID."))?;
    let mv = engine.undo_move(id).await?;
    engine.audit(&principal.login, "partitions.move.undo", "partition map", json!({ "undone": input.id, "move": mv.id.to_string(), "slice": mv.slice, "to": mv.to })).await;
    Ok((StatusCode::ACCEPTED, Json(json!(mv))).into_response())
}

#[derive(Deserialize)]
pub struct SetRebalancing {
    pub password: String,
    pub paused: bool,
}

/// Pauses or resumes automatic rebalancing (the move under way finishes either way).
pub async fn set_rebalancing(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<SetRebalancing>, JsonRejection>,
) -> ApiResult {
    let Json(input) = body?;
    partition_reauth(&engine, &principal, &client, &input.password, "partitions.rebalance").await?;
    let settings = engine.pause_rebalancing(input.paused).await?;
    engine.audit(&principal.login, "partitions.rebalance", "partition map", json!({ "paused": input.paused })).await;
    Ok(Json(json!(settings)).into_response())
}

#[derive(Deserialize)]
pub struct RemovePartition {
    pub password: String,
    pub partition: u32,
}

/// Starts removing a partition: its slices move out, then it leaves the map.
pub async fn remove_partition(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<RemovePartition>, JsonRejection>,
) -> ApiResult {
    let Json(input) = body?;
    partition_reauth(&engine, &principal, &client, &input.password, "partitions.remove").await?;
    let settings = engine.remove_partition(input.partition).await?;
    engine.audit(&principal.login, "partitions.remove", "partition map", json!({ "partition": input.partition })).await;
    Ok((StatusCode::ACCEPTED, Json(json!(settings))).into_response())
}

/// Stops the slice move under way, if it hasn't flipped yet: the slice stays where it was.
pub async fn abort_slice_move(
    State(engine): Engine,
    Auth(principal): Auth,
    crate::client::ClientIp(client): crate::client::ClientIp,
    body: Result<Json<AbortMove>, JsonRejection>,
) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    hexdb_core::auth::check_reauth(&engine, &principal.login, &client).await?;
    if !users::verify_password(&engine, &principal.user_id, &input.password).await? {
        hexdb_core::auth::reauth_failed(&engine, &principal.login, &client, "partitions.move.abort").await;
        return Err(ApiError::forbidden("The password is wrong."));
    }
    let mv = engine.abort_move().await?;
    engine.audit(&principal.login, "partitions.move.abort", "partition map", json!({ "slice": mv.slice, "move": mv.id.to_string() })).await;
    Ok(Json(json!(mv)).into_response())
}

pub async fn get_settings(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    Ok(Json(settings_json(&engine)?).into_response())
}

/// Change settings: `{"limits.max_document_kb": 2048, ...}`. Live settings apply
/// now; the rest at the next restart. A `null` value removes the override.
pub async fn put_settings(State(engine): Engine, Auth(principal): Auth, body: Result<Json<serde_json::Map<String, Value>>, JsonRejection>) -> ApiResult {
    use hexdb_core::settings;
    principal.require_admin()?;
    let Json(changes) = body?;
    let dir = engine.config.storage_dir();
    let mut overrides = settings::load_overrides(&dir, &engine.keys())?;
    for (key, value) in &changes {
        if value.is_null() {
            overrides.remove(key);
            continue;
        }
        let value = settings::validate(key, value).map_err(|e| ApiError::invalid(e.to_string()))?;
        overrides.insert(key.clone(), value);
    }
    // Apply live settings: the file config plus every override.
    let mut config = engine.config.clone();
    // Start from the file's values for keys whose override was removed.
    settings::apply(&mut config, &overrides).map_err(|e| ApiError::invalid(e.to_string()))?;
    for key in changes.keys() {
        if changes[key].is_null() {
            if let Some(original) = settings::get(&engine.file_config(), key) {
                let mut single = std::collections::BTreeMap::new();
                single.insert(key.clone(), original);
                let _ = settings::apply(&mut config, &single);
            }
        }
    }
    settings::save_overrides(&dir, &engine.keys(), &overrides)?;
    let old_retention = engine.live().audit_retention_days;
    let live = settings::LiveSettings::from_config(&config);
    let new_retention = live.audit_retention_days;
    engine.set_live(live);
    if hexdb_core::audit::retention_lowered(old_retention, new_retention) {
        engine.audit_retention_lowered(&principal.login, old_retention, new_retention).await;
    }
    engine.audit(&principal.login, "settings.update", &engine.name, json!({ "changes": changes })).await;
    info!("⚙️ '{}' changed settings: {}", principal.login, changes.keys().cloned().collect::<Vec<_>>().join(", "));
    Ok(Json(settings_json(&engine)?).into_response())
}

/// The audit trail, newest first: `?actor=&action=auth.&target=&outcome=&since=&until=&limit=&offset=`
/// (`since`/`until` in epoch milliseconds; an action ending in '.' matches that area).
pub async fn audit(params: Result<Query<hexdb_core::AuditQuery>, QueryRejection>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Audit)?;
    let Query(query) = params?;
    let (events, total) = engine.audit_events(&query).await?;
    Ok(Json(json!({ "events": events, "total": total })).into_response())
}

/// The access log (`GET /audit/access`), newest first: `?login=&outcome=&country=&since=&until=&limit=&offset=`
/// (administrators).
pub async fn access_log(params: Result<Query<hexdb_core::access_log::AccessQuery>, QueryRejection>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let Query(query) = params?;
    let (entries, total) = engine.access_entries(&query).await?;
    Ok(Json(json!({ "entries": entries, "total": total, "retention_days": engine.live().access_log_days })).into_response())
}

/// Send the daily digest now (administrators): the last 24 hours, to its recipients. Returns
/// the text.
pub async fn send_digest(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let text = engine.send_digest(&principal.login).await.map_err(|e| ApiError::invalid(format!("{:#}", e)))?;
    Ok(Json(json!({ "sent": true, "text": text })).into_response())
}

/// Verify the audit trail's hash chain on this hex (administrators). A problem found here
/// is raised as well (audited, emailed, alerted), once.
pub async fn audit_verify(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let report = engine.verify_audit_and_alert().await?;
    Ok(Json(json!(report)).into_response())
}

/// The audit archive: configured or not, and how shipping goes (administrators).
pub async fn audit_archive_status(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    Ok(Json(engine.audit_archive_status()).into_response())
}

/// Check the configured archive bucket now: Object Lock in compliance mode, long enough,
/// and a test write. Then ship what's new (administrators; the Configuration page calls
/// it after saving).
pub async fn audit_archive_check(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    match engine.check_audit_archive().await {
        Ok(summary) => {
            engine.audit(&principal.login, "audit.archive_checked", &engine.name, json!({ "object_lock": summary })).await;
            let shipping = engine.clone();
            tokio::spawn(async move { shipping.ship_audit_archive().await });
            Ok(Json(json!({ "ok": true, "object_lock": summary })).into_response())
        }
        Err(e) => Err(ApiError::invalid(format!("The audit archive's bucket isn't ready: {:#}", e))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveReadCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
}

/// Check the trail against the archive, read with credentials given now and not kept
/// (administrators). A problem is raised like a broken chain.
pub async fn audit_archive_verify(State(engine): Engine, Auth(principal): Auth, body: Result<Json<ArchiveReadCredentials>, JsonRejection>) -> ApiResult {
    principal.require_admin()?;
    let Json(credentials) = body?;
    let report = engine.verify_against_archive(&credentials.access_key_id, &credentials.secret_access_key).await.map_err(|e| ApiError::invalid(format!("{:#}", e)))?;
    engine.audit(&principal.login, "audit.archive_verified", &engine.name, json!({ "archived": report.archived, "problems": report.problems.len() })).await;
    if !report.problems.is_empty() {
        engine.raise_audit_problems(&report.problems).await;
    }
    Ok(Json(json!(report)).into_response())
}

/// List roles, and the permissions a role can hold.
pub async fn list_roles(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let permissions: Vec<Value> = Action::ALL
        .iter()
        .map(|a| json!({ "name": a.name(), "description": a.description(), "scoped": a.is_scoped() }))
        .collect();
    Ok(Json(json!({ "roles": users::list_roles(&engine).await?, "permissions": permissions })).into_response())
}

/// Create a custom role: `{"name", "description"?, "permissions": ["read", "status", ...]}`.
pub async fn create_role(State(engine): Engine, Auth(principal): Auth, body: Result<Json<users::RoleInput>, JsonRejection>) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    let role = users::create_role(&engine, input).await?;
    engine.audit(&principal.login, "role.create", &role.name, json!({ "permissions": role.permissions })).await;
    let location = format!("/roles/{}", role.name);
    Ok(with_location(respond(StatusCode::CREATED, json!(role), false), &location))
}

/// Change a custom role's description or permissions.
pub async fn update_role(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<users::RoleInput>, JsonRejection>) -> ApiResult {
    principal.require_admin()?;
    let Json(input) = body?;
    let role = users::update_role(&engine, &name, input).await?;
    engine.audit(&principal.login, "role.update", &role.name, json!({ "permissions": role.permissions })).await;
    Ok(Json(role).into_response())
}

/// Delete a custom role that nobody holds.
pub async fn delete_role(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    if !users::delete_role(&engine, &name).await? {
        return Err(ApiError::not_found(format!("Role '{}' not found.", name)));
    }
    engine.audit(&principal.login, "role.delete", &name, json!({})).await;
    Ok(no_content(false))
}

/// Get a role by name.
pub async fn get_role(Path(name): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    match users::get_role(&engine, &name).await? {
        Some(role) => Ok(Json(role).into_response()),
        None => Err(ApiError::not_found(format!("Role '{}' not found.", name))),
    }
}

// ---------------------------------------------------------------------------
// GraphQL
// ---------------------------------------------------------------------------

/// Execute a GraphQL request: `{"query": "...", "variables": {...}, "operationName": "..."}`.
pub async fn graphql(
    Extension(schema): Extension<hexdb_query::HexDBSchema>,
    Auth(principal): Auth,
    body: Result<Json<async_graphql::Request>, JsonRejection>,
) -> ApiResult {
    let Json(request) = body?;
    let (response, replays) = hexdb_query::execute(&schema, request.data(principal)).await;
    // Replayed mutations are also listed in `extensions.idempotentReplays`.
    Ok(respond_graphql(response, !replays.is_empty()))
}

fn respond_graphql(response: async_graphql::Response, replayed: bool) -> Response {
    let mut http = Json(response).into_response();
    if replayed {
        http.headers_mut()
            .insert(IDEMPOTENT_REPLAYED_HEADER, HeaderValue::from_static("true"));
    }
    http
}

// ---------------------------------------------------------------------------
// Metrics history
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryParams {
    /// How far back to return samples, 1-360 minutes (default 60).
    pub minutes: Option<i64>,
}

/// Recent metrics samples: `{"interval_seconds", "samples": [...]}`. Kept in memory for 6 hours.
pub async fn status_history(
    params: Result<Query<HistoryParams>, QueryRejection>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    principal.require_action(Action::Status)?;
    let Query(params) = params?;
    let minutes = params.minutes.unwrap_or(60).clamp(1, 360);
    let since = hexdb_core::clock::UtcTime::now().minus(jiff::SignedDuration::from_mins(minutes));
    Ok(Json(json!({
        "interval_seconds": hexdb_core::metrics::HISTORY_INTERVAL_SECONDS,
        "samples": engine.history.since(since),
    }))
    .into_response())
}

#[derive(Deserialize)]
pub struct LogParams {
    /// Minimum level: error, warn, info, debug, or trace.
    pub level: Option<String>,
    /// Only records after this sequence number (for tailing).
    pub after: Option<u64>,
    /// Only records before this sequence number (for paging back).
    pub before: Option<u64>,
    /// Case-insensitive text search.
    pub q: Option<String>,
    /// Target module prefix, e.g. `hexdb_core::network`.
    pub target: Option<String>,
    pub limit: Option<usize>,
}

/// Loaded plugins and their delivery state: `{"plugins": [...], "registry"}`.
/// `POST /plugins/{id}/resync` `{"from": "end" | "snapshot"}`: let a plugin that's waiting for a
/// resync (the history no longer reaches its position) continue.
pub async fn plugin_resync(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: axum::body::Bytes) -> ApiResult {
    principal.require_action(Action::Plugins)?;
    let body: Value = serde_json::from_slice(&body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let from = body["from"].as_str().ok_or_else(|| ApiError::invalid("from is required: \"end\" or \"snapshot\"."))?;
    hexdb_core::plugins::resync_plugin(&engine, &id, from).await?;
    engine.audit(&principal.login, "plugin.resync", &id, json!({ "from": from })).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn plugins(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Plugins)?;
    Ok(Json(json!({
        "plugins": engine.plugins.list(),
        "registry": hexdb_core::plugins::registry_path(&engine).display().to_string(),
        "enabled": engine.config.plugins.enabled,
        // What the sandbox actually enforces on this hex, and whether plugins refuse to run with less.
        "sandbox": hexdb_core::sandbox::capability(),
        "require_full_sandbox": engine.config.plugins.require_full_sandbox,
    }))
    .into_response())
}

/// IP addresses in `text` with their host part hidden: `66.177.x.x`,
/// `2a09:8280:…`. Anything that doesn't parse as an address (times, versions,
/// IDs) is left alone.
fn mask_addresses(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        // A sentence can end right after an address: "from 66.177.89.188."
        let (body, tail) = match run.parse::<std::net::IpAddr>() {
            Ok(_) => (run.as_str(), ""),
            Err(_) => {
                let trimmed = run.trim_end_matches(['.', ':']);
                (trimmed, &run[trimmed.len()..])
            }
        };
        let tail = tail.to_string();
        match body.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => {
                let [a, b, ..] = ip.octets();
                out.push_str(&format!("{}.{}.x.x", a, b));
            }
            Ok(std::net::IpAddr::V6(ip)) => {
                let s = ip.segments();
                out.push_str(&format!("{:x}:{:x}:…", s[0], s[1]));
            }
            Err(_) => {
                out.push_str(run);
                run.clear();
                return;
            }
        }
        out.push_str(&tail);
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_hexdigit() || c == '.' || c == ':' {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Recent server log records: `{"records": [...], "last_seq", "capacity"}`.
/// Records are oldest first. Poll with `after=<last seq seen>` to tail.
pub async fn logs(params: Result<Query<LogParams>, QueryRejection>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_action(Action::Logs)?;
    let Query(params) = params?;
    let level = match params.level.as_deref().filter(|l| !l.is_empty()) {
        Some(l) => Some(
            hexdb_core::parse_level(l)
                .ok_or_else(|| ApiError::invalid(format!("Unknown level '{}'. Use error, warn, info, debug, or trace.", l)))?,
        ),
        None => None,
    };
    let buffer = hexdb_core::log_buffer();
    let mut records = buffer.query(&hexdb_core::LogQuery {
        level,
        after: params.after,
        before: params.before,
        search: params.q,
        target: params.target.filter(|t| !t.is_empty()),
        limit: params.limit.unwrap_or(200).clamp(1, 1000),
    });
    // On a public demo, visitors who can read the logs don't see each other's addresses,
    // or anyone's email address.
    if crate::demo::is_visitor(&engine, &principal) {
        for record in &mut records {
            record.message = mask_addresses(&crate::demo::mask_emails(&record.message));
            for value in record.fields.values_mut() {
                *value = mask_addresses(&crate::demo::mask_emails(value));
            }
        }
    }
    Ok(Json(json!({
        "records": records,
        "last_seq": buffer.last_seq(),
        "capacity": buffer.capacity(),
    }))
    .into_response())
}

/// Group and summarize matching documents:
/// `{"filter", "group_by": [...], "aggregates": {"name": {"$sum": "field"}}, "sort", "offset", "limit"}`.
/// Returns `{"rows": [...], "total_groups", "matched"}`.
pub async fn aggregate_docs(
    Path(tess): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    principal.require(Permission::Read, &tess)?;
    let Json(mut body) = body?;
    existing_tessellation(&engine, &tess)?;
    // Accept the same "field desc, other" sort text as the query endpoints.
    if let Some(Value::String(text)) = body.get("sort") {
        let keys = parse_sort_text(text)?;
        body["sort"] = serde_json::to_value(keys).unwrap_or(Value::Null);
    }
    let aggregation = hexdb_core::Aggregation::from_json(&body)?;
    Ok(Json(engine.aggregate(&tess, &aggregation).await?).into_response())
}

/// Run operations across tessellations atomically:
/// `{"operations": [{"op": "insert|replace|patch|delete|get|check", "tessellation", "id", "data", "ttl", "if_version", "if_match"}]}`.
/// Every operation succeeds or nothing is written. Returns `{"results": [...], "writes"}`;
/// a failed precondition is a 409 and a missing document a 404.
pub async fn transaction(
    State(engine): Engine,
    Auth(principal): Auth,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    let ops = hexdb_core::parse_transaction(&body)?;
    for op in &ops {
        let needed = match op.kind {
            hexdb_core::TxOpKind::Get | hexdb_core::TxOpKind::Check => Permission::Read,
            _ => Permission::Write,
        };
        principal.require(needed, &op.tessellation)?;
    }
    let idem = idempotency(&principal, &headers, &method, &uri, Some(&body))?;
    let batch = ulid::Ulid::generate();
    let context = hexdb_core::engine::deletes::DeleteContext { kind: "transaction".into(), batch: Some(batch), ..Default::default() };
    let outcome = hexdb_core::engine::deletes::with_delete_context(context, engine.transaction(&ops, idem)).await?;
    if !outcome.replayed {
        audit_batch(&engine, &principal, &batch, "data.delete.transaction", "transaction").await;
    }
    Ok(respond(StatusCode::OK, serde_json::to_value(&outcome.value).unwrap_or(Value::Null), outcome.replayed))
}

#[cfg(test)]
mod log_tests {
    use super::mask_addresses;

    #[test]
    fn addresses_are_masked_and_nothing_else() {
        assert_eq!(mask_addresses("'playground' signed in from 66.177.89.188."), "'playground' signed in from 66.177.x.x.");
        assert_eq!(mask_addresses("client 2a09:8280:1::4f:2"), "client 2a09:8280:…");
        assert_eq!(mask_addresses("at 19:08:44 on 1.6.0, chunk ab12cd, 6 entries"), "at 19:08:44 on 1.6.0, chunk ab12cd, 6 entries");
    }
}

#[cfg(test)]
mod sort_tests {
    use super::parse_sort_text;

    #[test]
    fn sort_text_takes_minus_and_desc_forms() {
        let keys = |s: &str| parse_sort_text(s).unwrap().into_iter().map(|k| (k.field, k.descending)).collect::<Vec<_>>();
        assert_eq!(keys("-total, name"), vec![("total".to_string(), true), ("name".to_string(), false)]);
        assert_eq!(keys("revenue desc, country ASC"), vec![("revenue".to_string(), true), ("country".to_string(), false)]);
        assert_eq!(keys("\"count desc\""), vec![("count".to_string(), true)]);
        // A field may be called "desc": only " desc" after a field name means descending.
        assert_eq!(keys("desc"), vec![("desc".to_string(), false)]);
    }
}
