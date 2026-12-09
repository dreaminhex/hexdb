// HexDB API: change feed
//
//   GET /changes?after=<seq>&tessellation=<name>&limit=<n>&wait=<seconds>
//       Changes after a sequence number, oldest first:
//       {"changes": [...], "last_seq": <cursor>, "available_after": <seq>}.
//       Pass `last_seq` back as `after` to continue. Without `after`, starts
//       from now. With `wait`, blocks up to that many seconds (max 60) until a
//       change arrives (long polling).
//
//   GET /changes/stream?after=<seq>&tessellation=<name>
//       The same changes as Server-Sent Events (`event: change`, `id: <seq>`),
//       live. Reconnecting clients resume from the `Last-Event-ID` header.
//
// Recent changes come from memory; older ones from the change history on disk
// (`storage.change_history_hours`). Both return 410 (`history_expired`) when
// the requested position is older than that history; re-read the data and
// start from `last_seq` of a fresh request. System tessellations (users,
// roles, ...) are left out, and so are tessellations the caller can't read.

use crate::auth::Auth;
use crate::handlers::{ApiError, ApiResult, Engine};
use hexdb_core::{Permission, Principal};
use axum::{
    extract::{rejection::QueryRejection, Query},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use futures::stream::{self, Stream, StreamExt};
use hexdb_core::{engine::HexDBEngine, Change, ChangeKind, HistoryExpired};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::broadcast::{self, error::RecvError};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1000;
const MAX_WAIT_SECONDS: u64 = 60;
/// Changes a stream sends from the on-disk history before going live.
const MAX_DISK_BACKLOG: usize = 50_000;
/// How often a live stream re-checks its credentials.
const REAUTH_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeParams {
    pub after: Option<u64>,
    pub tessellation: Option<String>,
    pub limit: Option<usize>,
    pub wait: Option<u64>,
}

fn expired(e: HistoryExpired) -> ApiError {
    ApiError::new(
        StatusCode::GONE,
        "history_expired",
        format!(
            "Changes before sequence {} are no longer kept. Re-read the data you need, then follow changes after {}.",
            e.available_after + 1,
            e.available_after
        ),
    )
}

/// True if the public feed shows this change.
fn visible(engine: &HexDBEngine, principal: &Principal, change: &Change, tessellation: Option<&str>) -> bool {
    if tessellation.is_some_and(|t| t != change.tessellation) {
        return false;
    }
    if !principal.can(Permission::Read, &change.tessellation) {
        return false;
    }
    // A slice move copies and releases documents: nothing changed for clients.
    if change.origin.as_deref() == Some(hexdb_core::engine::moves::MOVE_ORIGIN) {
        return false;
    }
    // A dropped tessellation is no longer in the catalog; judge it by name.
    if change.kind == ChangeKind::DropTessellation {
        return !change.tessellation.starts_with('_');
    }
    !engine.is_system_tessellation(&change.tessellation)
}

/// The change as this principal may see it: `None` if it's not visible at
/// all, or the document is outside their role's row filter; hidden fields
/// removed. A delete carries no document: a reader whose role has a row
/// filter sees it only if the deleted version (kept in the trash, written in
/// the delete's own commit) was within the filter, so deletes don't reveal
/// documents the reader couldn't see. Without that version (the trash is off,
/// or the entry was purged or restored), such a reader doesn't see it.
async fn render(engine: &HexDBEngine, principal: &Principal, change: &Change, tessellation: Option<&str>) -> Option<Value> {
    if !visible(engine, principal, change, tessellation) {
        return None;
    }
    let mut json = change.to_api_json();
    if change.kind == ChangeKind::Delete {
        let scope = principal.scope(&change.tessellation, hexdb_core::Action::Read);
        if !scope.is_full() {
            let deleted = match change.id { Some(id) => engine.deleted_version(&change.tessellation, &id.to_string()).await, None => None };
            if !deleted.is_some_and(|doc| scope.allows(&doc)) {
                return None;
            }
        }
    }
    if let Some(doc) = change.document_open() {
        let scope = principal.scope(&change.tessellation, hexdb_core::Action::Read);
        if !scope.allows(&doc) {
            return None;
        }
        if let Some(document) = json.get_mut("document") {
            scope.mask_json(document);
        }
    }
    Some(json)
}

/// Changes after a sequence number (see the module docs).
pub async fn changes(
    params: Result<Query<ChangeParams>, QueryRejection>,
    axum::extract::State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    let Query(params) = params?;
    if let Some(t) = params.tessellation.as_deref().filter(|t| !t.is_empty()) {
        principal.require(Permission::Read, t)?;
    }
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let tessellation = params.tessellation.as_deref().filter(|t| !t.is_empty());
    let wait = Duration::from_secs(params.wait.unwrap_or(0).min(MAX_WAIT_SECONDS));
    let mut cursor = params.after.unwrap_or_else(|| engine.changes.published_seq());
    let deadline = tokio::time::Instant::now() + wait;

    let respond = |changes: Vec<Value>, cursor: u64| {
        Ok(Json(json!({
            "changes": changes,
            "last_seq": cursor,
            "available_after": engine.history_available_after(),
        }))
        .into_response())
    };
    // Older than the in-memory feed: read pages of the history on disk.
    if cursor < engine.changes.available_after() {
        let mut out = Vec::new();
        for _ in 0..16 {
            let page = engine.changes_after(cursor, limit).await.map_err(expired)?;
            if page.is_empty() {
                break;
            }
            for change in &page {
                if out.len() == limit {
                    break;
                }
                cursor = change.seq;
                if let Some(json) = render(&engine, &principal, change, tessellation).await {
                    out.push(json);
                }
            }
            if !out.is_empty() || cursor >= engine.changes.available_after() {
                break;
            }
        }
        return respond(out, cursor);
    }
    loop {
        // Subscribe before reading so a change published in between isn't missed.
        let (backlog, mut receiver) = engine.changes.follow(cursor).map_err(expired)?;
        let mut out = Vec::new();
        for change in &backlog {
            if out.len() == limit {
                break;
            }
            cursor = change.seq;
            if let Some(json) = render(&engine, &principal, change, tessellation).await {
                out.push(json);
            }
        }
        if !out.is_empty() || wait.is_zero() {
            return respond(out, cursor);
        }
        // Long poll: wait for anything new, then look again.
        if tokio::time::timeout_at(deadline, receiver.recv()).await.is_err() {
            return respond(out, cursor);
        }
    }
}

/// Live changes as Server-Sent Events.
pub async fn change_stream(
    params: Result<Query<ChangeParams>, QueryRejection>,
    headers: HeaderMap,
    axum::extract::State(engine): Engine,
    Auth(principal): Auth,
) -> Result<axum::response::Response, ApiError> {
    let events = change_events(params, &headers, engine, principal).await?;
    Ok(crate::live::sse(events).into_response())
}

/// Live changes over a WebSocket (`{"event": "change", "id", "data"}` frames).
pub async fn change_socket(
    upgrade: axum::extract::ws::WebSocketUpgrade,
    params: Result<Query<ChangeParams>, QueryRejection>,
    headers: HeaderMap,
    axum::extract::State(engine): Engine,
    Auth(principal): Auth,
) -> Result<axum::response::Response, ApiError> {
    crate::live::check_origin(&headers)?;
    let events = change_events(params, &headers, engine, principal).await?;
    Ok(crate::live::websocket(upgrade, events))
}

/// The change feed from a cursor, then live: the same events for SSE and WebSocket.
async fn change_events(
    params: Result<Query<ChangeParams>, QueryRejection>,
    headers: &HeaderMap,
    engine: Arc<HexDBEngine>,
    principal: Principal,
) -> Result<impl Stream<Item = crate::live::LiveEvent> + Send + 'static, ApiError> {
    let Query(params) = params?;
    if let Some(t) = params.tessellation.as_deref().filter(|t| !t.is_empty()) {
        principal.require(Permission::Read, t)?;
    }
    if params.limit.is_some() || params.wait.is_some() {
        return Err(ApiError::invalid("limit and wait don't apply to the stream."));
    }
    let resume = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut after = resume.or(params.after).unwrap_or_else(|| engine.changes.published_seq());
    // A cursor older than the in-memory feed: send the history from disk
    // first (up to MAX_DISK_BACKLOG changes; a client further behind resumes
    // from the last ID it got).
    let mut disk_backlog: Vec<Arc<Change>> = Vec::new();
    while after < engine.changes.available_after() && disk_backlog.len() < MAX_DISK_BACKLOG {
        let page = engine.changes_after(after, MAX_LIMIT).await.map_err(expired)?;
        let Some(last) = page.last() else { break };
        after = last.seq;
        disk_backlog.extend(page);
    }
    let (memory_backlog, receiver) = engine.changes.follow(after).map_err(expired)?;
    let backlog: Vec<Arc<Change>> = disk_backlog.into_iter().chain(memory_backlog).collect();
    let tessellation = params.tessellation.filter(|t| !t.is_empty());

    let event = |change: &Change, json: Value| crate::live::LiveEvent::new("change", Some(change.seq.to_string()), json);

    let mut rendered = Vec::new();
    for c in backlog {
        if let Some(json) = render(&engine, &principal, &c, tessellation.as_deref()).await {
            rendered.push(event(&c, json));
        }
    }
    let backlog = stream::iter(rendered);

    struct Live {
        engine: Arc<HexDBEngine>,
        principal: Principal,
        credential: String,
        checked: Instant,
        receiver: broadcast::Receiver<Arc<Change>>,
        tessellation: Option<String>,
        done: bool,
    }
    // The stream outlives the request, so the credential is re-checked
    // periodically: a locked user, a revoked session, or removed roles end it.
    let credential = crate::auth::request_credential(headers).unwrap_or_default();
    let start = Live { engine, principal, credential, checked: Instant::now(), receiver, tessellation, done: false };
    let live = stream::unfold(start, move |mut s| async move {
        if s.done {
            return None;
        }
        loop {
            if s.checked.elapsed() >= REAUTH_EVERY {
                match hexdb_core::auth::authenticate(&s.engine, &s.credential).await {
                    Ok(Some(principal)) => {
                        s.principal = principal;
                        s.checked = Instant::now();
                    }
                    _ => {
                        s.done = true;
                        let notice = crate::live::LiveEvent::new("unauthorized", None, json!({ "message": "The credentials are no longer valid." }));
                        return Some((notice, s));
                    }
                }
            }
            let next = match tokio::time::timeout(REAUTH_EVERY, s.receiver.recv()).await {
                Ok(next) => next,
                Err(_) => continue,
            };
            match next {
                Ok(change) => {
                    if let Some(json) = render(&s.engine, &s.principal, &change, s.tessellation.as_deref()).await {
                        return Some((event(&change, json), s));
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    // The client fell too far behind; tell it and close so it resumes from its last ID.
                    s.done = true;
                    let notice = crate::live::LiveEvent::new("lagged", None, json!({ "message": "Fell behind the change feed; reconnect to resume." }));
                    return Some((notice, s));
                }
                Err(RecvError::Closed) => return None,
            }
        }
    });

    Ok(backlog.chain(live))
}
