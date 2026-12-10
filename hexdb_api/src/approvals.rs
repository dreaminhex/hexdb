// HexDB API: file approvals (see hexdb_core::engine::files::approvals and design/file-approvals.md)
//
//   GET  /approvals                          submissions you take part in (?status=, ?tessellation=, ?waiting=true)
//   GET  /approvals/rules                    the rules, and whether outbound email is set up (administrators)
//   PUT  /approvals/rules                    replace them (administrators; audited)
//   GET  /approvals/{id}                     one submission
//   GET  /approvals/{id}/content             its content, while it holds it (Range, ETag, ?download=true)
//   POST /approvals/{id}/approve             {"note"?} (a reviewer, never the uploader)
//   POST /approvals/{id}/decline             {"note"?} one decline declines it
//   POST /approvals/{id}/withdraw            the uploader or an administrator
//   PUT  /approvals/{id}/reviewers           {"reviewers": [email...]} (administrators)
//   POST /approvals/{id}/comments            {"body", "thread"?} a new thread, or a reply
//   POST /approvals/{id}/threads/{thread}/resolve   (or /reopen)
//   POST /approvals/{id}/rollback            undo an approved submission (administrators, its reviewers)
//
// An upload to a tessellation with approvals on answers 202 with its submission.
//
// Partitioned lattices (forward.rs): `/approvals/{id}/...` runs in the partition of
// the submission's slice (it shares its file's), the rules are partition 0's, and the
// list is every partition's, merged.

use crate::auth::Auth;
use crate::handlers::{with_location, ApiError, ApiResult, Engine};
use axum::{
    extract::{rejection::JsonRejection, rejection::QueryRejection, Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    Json,
};
use hexdb_core::document::Document;
use hexdb_core::engine::{ApprovalEvent, ApprovalRules, HexDBEngine};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

/// Send `event`'s emails in the background: the caller has its answer already.
fn notify(engine: &Arc<HexDBEngine>, event: ApprovalEvent, submission: &Value, by: &str) {
    let (engine, submission, by) = (engine.clone(), submission.clone(), by.to_string());
    tokio::spawn(async move { engine.notify_approval(event, &submission, &by).await });
}

/// The answer to an upload that became a submission: 202, the submission, and where it is.
pub(crate) async fn submitted(engine: Arc<HexDBEngine>, doc: &Document, by: &str) -> ApiResult {
    let id = doc.id.to_string();
    let submission = engine.submission(&id).await?;
    notify(&engine, ApprovalEvent::Submitted, &submission, by);
    Ok(with_location((StatusCode::ACCEPTED, Json(submission)).into_response(), &format!("/approvals/{}", id)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    status: Option<String>,
    tessellation: Option<String>,
    #[serde(default)]
    waiting: bool,
}

/// `GET /approvals`: the caller's submissions (all of them, for administrators), newest first.
pub async fn list(State(engine): Engine, Auth(_principal): Auth, params: Result<Query<ListParams>, QueryRejection>) -> ApiResult {
    let Query(params) = params?;
    let submissions = engine.submissions(params.status.as_deref(), params.tessellation.as_deref(), params.waiting).await?;
    Ok(Json(json!({ "submissions": submissions })).into_response())
}

/// `GET /approvals/rules` (administrators).
pub async fn rules(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    principal.require_admin()?;
    let rules = engine.approval_rules().await?;
    Ok(Json(json!({ "rules": rules, "email": hexdb_core::email::configured(&engine) })).into_response())
}

/// `PUT /approvals/rules` (administrators): reviewer addresses must be users'.
/// Turning a tessellation's approvals off leaves its pending submissions pending.
pub async fn set_rules(State(engine): Engine, Auth(principal): Auth, body: Result<Json<ApprovalRules>, JsonRejection>) -> ApiResult {
    principal.require_admin()?;
    let Json(rules) = body?;
    let rules = engine.set_approval_rules(rules, &principal.login).await?;
    Ok(Json(json!({ "rules": rules, "email": hexdb_core::email::configured(&engine) })).into_response())
}

/// `GET /approvals/{id}`.
pub async fn get(Path(id): Path<String>, State(engine): Engine, Auth(_principal): Auth) -> ApiResult {
    Ok(Json(engine.submission(&id).await?).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct ContentParams {
    #[serde(default)]
    download: bool,
}

/// `GET /approvals/{id}/content`: what was uploaded, for the submission's participants.
pub async fn content(Path(id): Path<String>, params: Result<Query<ContentParams>, QueryRejection>, State(engine): Engine, Auth(_principal): Auth, method: Method, headers: HeaderMap) -> ApiResult {
    let Query(params) = params?;
    let content = engine.submission_content(&id).await?;
    crate::files::send_content(engine, content, params.download, &method, &headers)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    #[serde(default)]
    note: Option<String>,
}

/// An optional JSON body: none (or empty) is the default.
fn optional<T: Default>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(JsonRejection::MissingJsonContentType(_)) => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

async fn decide(engine: Arc<HexDBEngine>, id: &str, approve: bool, body: Result<Json<Decision>, JsonRejection>, by: &str) -> ApiResult {
    let decision = optional(body)?;
    let submission = engine.decide_submission(id, approve, decision.note.as_deref()).await?;
    // Only a pending submission can be decided, so "approved" now means this approval made it live.
    match submission["status"].as_str() {
        Some("approved") => notify(&engine, ApprovalEvent::Approved, &submission, by),
        Some("declined") => notify(&engine, ApprovalEvent::Declined, &submission, by),
        _ => {}
    }
    Ok(Json(submission).into_response())
}

/// `POST /approvals/{id}/approve`.
pub async fn approve(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<Decision>, JsonRejection>) -> ApiResult {
    decide(engine, &id, true, body, &principal.login).await
}

/// `POST /approvals/{id}/decline`.
pub async fn decline(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<Decision>, JsonRejection>) -> ApiResult {
    decide(engine, &id, false, body, &principal.login).await
}

/// `POST /approvals/{id}/withdraw`.
pub async fn withdraw(Path(id): Path<String>, State(engine): Engine, Auth(_principal): Auth) -> ApiResult {
    Ok(Json(engine.withdraw_submission(&id).await?).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reviewers {
    reviewers: Vec<String>,
}

/// `PUT /approvals/{id}/reviewers` (administrators).
pub async fn set_reviewers(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<Reviewers>, JsonRejection>) -> ApiResult {
    let Json(input) = body?;
    let submission = engine.set_submission_reviewers(&id, &input.reviewers).await?;
    // Only a pending submission's reviewers change, so "approved" means it went live now.
    if submission["status"] == "approved" {
        notify(&engine, ApprovalEvent::Approved, &submission, &principal.login);
    }
    Ok(Json(submission).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Comment {
    body: String,
    #[serde(default)]
    thread: Option<String>,
}

/// `POST /approvals/{id}/comments`: a new thread, or a reply to `thread`.
pub async fn comment(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<Comment>, JsonRejection>) -> ApiResult {
    let Json(input) = body?;
    let submission = engine.comment_on_submission(&id, input.thread.as_deref(), &input.body).await?;
    notify(&engine, ApprovalEvent::Comment { body: input.body.trim().to_string() }, &submission, &principal.login);
    Ok((StatusCode::CREATED, Json(submission)).into_response())
}

async fn set_thread(engine: Arc<HexDBEngine>, id: &str, thread: &str, resolved: bool, by: &str) -> ApiResult {
    let before = engine.submission(id).await?;
    let submission = engine.resolve_thread(id, thread, resolved).await?;
    if before["status"] == "pending" && submission["status"] == "approved" {
        notify(&engine, ApprovalEvent::Approved, &submission, by);
    }
    Ok(Json(submission).into_response())
}

/// `POST /approvals/{id}/threads/{thread}/resolve`: resolving the last open thread of a
/// submission that has its approvals makes it live.
pub async fn resolve(Path((id, thread)): Path<(String, String)>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    set_thread(engine, &id, &thread, true, &principal.login).await
}

/// `POST /approvals/{id}/threads/{thread}/reopen`.
pub async fn reopen(Path((id, thread)): Path<(String, String)>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    set_thread(engine, &id, &thread, false, &principal.login).await
}

/// `POST /approvals/{id}/rollback`: live at once.
pub async fn rollback(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    let submission = engine.rollback_submission(&id).await?;
    notify(&engine, ApprovalEvent::RolledBack, &submission, &principal.login);
    Ok(Json(submission).into_response())
}
