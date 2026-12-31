use crate::auth::Auth;
use crate::handlers::{ApiError, ApiResult, Engine};
use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    response::IntoResponse,
    Json,
};
use hexdb_core::integrations::{
    DeliveryIntent, ImportJob, IntegrationConnection, NotificationRule, RestoredWork,
};
use hexdb_core::mcp_client::read::McpRead;
use hexdb_core::mcp_client::store::{McpConnectionChange, NewMcpConnection, NewMcpCredential, PROVIDERS};
use serde_json::json;
use serde::Deserialize;
use ulid::Ulid;

fn require_manage(principal: &hexdb_core::Principal) -> Result<(), ApiError> {
    principal.require_action(hexdb_core::Action::Integrations).map_err(Into::into)
}

pub async fn mcp_start(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    let mut response = Json(engine.start_mcp_sign_in(&id, &principal).await?).into_response();
    response.headers_mut().insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    Ok(response)
}

pub async fn mcp_finish(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<hexdb_core::mcp_client::oauth::Finish>, JsonRejection>) -> ApiResult {
    Ok(Json(engine.finish_mcp_sign_in(&id, &principal, input(body)?).await?).into_response())
}

/// Pass a short-lived code back to the initiating Admin tab. The exchange
/// requires an authenticated POST from that same principal.
pub async fn mcp_callback() -> impl IntoResponse {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let nonce = STANDARD.encode(hexdb_core::random_bytes(24));
    let policy = format!("default-src 'none'; script-src 'nonce-{nonce}'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'");
    let page = r#"<!doctype html><meta charset="utf-8"><title>HexDB sign-in</title>
<p>Return to the HexDB tab to finish signing in.</p>
<script nonce="NONCE">
const params = new URLSearchParams(location.search);
history.replaceState(null, "", location.pathname);
const one = key => params.getAll(key).length === 1 ? params.get(key) : null;
const state = one("state");
if (state) {
  const result = {type:"hexdb-mcp-oauth", state};
  const code = one("code"), iss = one("iss");
  if (code && iss && !params.has("error")) Object.assign(result, {code, iss});
  // Cross-origin navigation can sever the reference to the initiating tab.
  if (window.opener) {
    window.opener.postMessage(result, location.origin);
  } else if (typeof BroadcastChannel !== "undefined") {
    const channel = new BroadcastChannel(result.type);
    channel.postMessage(result);
    channel.close();
  }
  window.close();
}
</script>"#.replace("NONCE", &nonce);
    ([("content-security-policy", policy)], axum::response::Html(page))
}

fn input<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value).map_err(|_| ApiError::invalid("Invalid integration request."))
}

pub async fn list(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    let connections = engine.list_integration_connections().await?;
    let rules = engine.list_notification_rules().await?;
    let imports = engine.list_import_jobs().await?;
    Ok(Json(json!({"connections": connections, "rules": rules, "import_jobs": imports})).into_response())
}

pub async fn connections(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(json!({"connections": engine.list_integration_connections().await?})).into_response())
}

pub async fn create_connection(State(engine): Engine, Auth(principal): Auth, body: Result<Json<IntegrationConnection>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let connection = engine.save_integration_connection(input(body)?, &principal, true).await?;
    engine.audit(&principal.login, "integration.connection.create", &connection.id, json!({"provider": connection.provider, "owner": connection.owner, "revision": connection.revision, "credential_set": connection.credential_ref.is_some()})).await;
    Ok(Json(connection).into_response())
}

pub async fn get_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    match engine.get_integration_connection(&id).await? {
        Some(connection) => Ok(Json(connection).into_response()),
        None => Err(ApiError::not_found("Integration connection not found.")),
    }
}

pub async fn update_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<IntegrationConnection>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let mut connection = input(body)?;
    connection.id = id;
    let connection = engine.save_integration_connection(connection, &principal, false).await?;
    engine.audit(&principal.login, "integration.connection.update", &connection.id, json!({"provider": connection.provider, "owner": connection.owner, "revision": connection.revision, "credential_set": connection.credential_ref.is_some()})).await;
    Ok(Json(connection).into_response())
}

pub async fn delete_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    if !engine.delete_integration_connection(&id, &principal).await? { return Err(ApiError::not_found("Integration connection not found.")); }
    engine.audit(&principal.login, "integration.connection.delete", &id, json!({})).await;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

pub async fn rules(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(json!({"rules": engine.list_notification_rules().await?})).into_response())
}

pub async fn create_rule(State(engine): Engine, Auth(principal): Auth, body: Result<Json<NotificationRule>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let rule = engine.save_notification_rule(input(body)?, &principal, true).await?;
    engine.audit(&principal.login, "integration.rule.create", &rule.id, json!({"connection": rule.connection_id, "event": rule.event, "revision": rule.revision})).await;
    Ok(Json(rule).into_response())
}

pub async fn get_rule(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    match engine.get_notification_rule(&id).await? {
        Some(rule) => Ok(Json(rule).into_response()),
        None => Err(ApiError::not_found("Integration rule not found.")),
    }
}

pub async fn update_rule(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<NotificationRule>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let mut rule = input(body)?;
    rule.id = id;
    let rule = engine.save_notification_rule(rule, &principal, false).await?;
    engine.audit(&principal.login, "integration.rule.update", &rule.id, json!({"connection": rule.connection_id, "event": rule.event, "revision": rule.revision})).await;
    Ok(Json(rule).into_response())
}

pub async fn delete_rule(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    if !engine.delete_notification_rule(&id, &principal).await? { return Err(ApiError::not_found("Integration rule not found.")); }
    engine.audit(&principal.login, "integration.rule.delete", &id, json!({})).await;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

pub async fn imports(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(json!({"imports": engine.list_import_jobs().await?})).into_response())
}

pub async fn create_import(State(engine): Engine, Auth(principal): Auth, body: Result<Json<ImportJob>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let job = engine.save_import_job(input(body)?, &principal, true).await?;
    engine.audit(&principal.login, "integration.import.create", &job.id, json!({"connection": job.source_connection_id, "destination": job.destination_tessellation, "revision": job.revision})).await;
    Ok(Json(job).into_response())
}

pub async fn get_import(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    match engine.get_import_job(&id).await? {
        Some(job) => Ok(Json(job).into_response()),
        None => Err(ApiError::not_found("Import job not found.")),
    }
}

pub async fn update_import(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<ImportJob>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let mut job = input(body)?;
    job.id = id;
    let job = engine.save_import_job(job, &principal, false).await?;
    engine.audit(&principal.login, "integration.import.update", &job.id, json!({"connection": job.source_connection_id, "destination": job.destination_tessellation, "revision": job.revision})).await;
    Ok(Json(job).into_response())
}

pub async fn delete_import(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    if !engine.delete_import_job(&id, &principal).await? { return Err(ApiError::not_found("Import job not found.")); }
    engine.audit(&principal.login, "integration.import.delete", &id, json!({})).await;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

/// Call the provider once with the connection's credential (works while paused).
pub async fn test_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(engine.test_integration_connection(&id, &principal).await?).into_response())
}

/// What the connection's user may do where the connection reads and writes.
pub async fn connection_grants(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(engine.integration_connection_grants(&id, &principal).await?).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRule {
    document_id: String,
}

/// The exact Slack message a document would produce under the rule now.
pub async fn preview_rule(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<PreviewRule>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let request = input(body)?;
    Ok(Json(engine.preview_integration_rule(&id, &request.document_id, &principal).await?).into_response())
}

/// The first contacts as the job would import them, masked as the caller may read them.
pub async fn preview_import(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(engine.preview_import(&id, &principal).await?).into_response())
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RunImport {
    #[serde(default)]
    reconcile: bool,
}

/// Run an import now (with `reconcile`, a full reconciliation).
pub async fn run_import(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Option<Json<RunImport>>) -> ApiResult {
    require_manage(&principal)?;
    let reconcile = body.map(|Json(b)| b.reconcile).unwrap_or(false);
    engine.request_import_run(&id, reconcile, &principal).await?;
    Ok(Json(engine.import_status(&id, &principal).await?).into_response())
}

/// An import's checkpoint, last run, lag and rejected records.
pub async fn import_status(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    Ok(Json(engine.import_status(&id, &principal).await?).into_response())
}

/// The delivery endpoints name the partition whose deliveries they act on: those are
/// kept by its own hexes, and requests for them are forwarded there.
fn partition_here(engine: &hexdb_core::HexDBEngine, partition: u32) -> Result<(), ApiError> {
    if engine.my_partition().unwrap_or(0) != partition {
        return Err(ApiError::new(
            axum::http::StatusCode::MISDIRECTED_REQUEST,
            "wrong_partition",
            format!("Partition {partition}'s integration deliveries are kept by its own hexes; send the request to one of them."),
        ));
    }
    Ok(())
}

fn page_cursor(after: Option<String>) -> Result<Option<Ulid>, ApiError> {
    after.map(|s| Ulid::from_string(&s).map_err(|_| ApiError::invalid("Invalid delivery page cursor."))).transpose()
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryPage {
    after: Option<String>,
    /// Finished deliveries (delivered, skipped, discarded) instead of unfinished ones.
    #[serde(default)]
    finished: bool,
}

/// A partition's delivery state (hold, capture overflow, backlog, what it captures) and a
/// page of its deliveries. Captured fields, send tokens and source document IDs are never shown.
pub async fn delivery(Path(partition): Path<u32>, State(engine): Engine, Auth(principal): Auth, Query(page): Query<DeliveryPage>) -> ApiResult {
    require_manage(&principal)?;
    partition_here(&engine, partition)?;
    let after = page_cursor(page.after)?;
    let status = engine.integration_delivery_status().await?;
    let (deliveries, next) = engine.integration_delivery_page(page.finished, after).await?;
    let deliveries: Vec<_> = deliveries.iter().map(DeliveryIntent::summary).collect();
    Ok(Json(json!({ "status": status, "deliveries": deliveries, "next": next })).into_response())
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptPage {
    after: Option<String>,
}

pub async fn delivery_attempts(
    Path((partition, id)): Path<(u32, String)>,
    State(engine): Engine,
    Auth(principal): Auth,
    Query(page): Query<AttemptPage>,
) -> ApiResult {
    require_manage(&principal)?;
    partition_here(&engine, partition)?;
    if engine.get_integration_delivery_intent(&id).await?.is_none() {
        return Err(ApiError::not_found("Integration delivery not found."));
    }
    let (attempts, next) = engine.integration_delivery_attempts_page(&id, page_cursor(page.after)?).await?;
    Ok(Json(json!({ "attempts": attempts, "next": next })).into_response())
}

pub async fn pause_delivery(Path((partition, id)): Path<(u32, String)>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    partition_here(&engine, partition)?;
    Ok(Json(engine.pause_integration_delivery(&id, &principal).await?.summary()).into_response())
}

/// Send a paused, dead-lettered or outcome-unknown delivery again. An outcome-unknown one
/// may already have reached the provider: replaying it can post the message twice.
pub async fn replay_delivery(Path((partition, id)): Path<(u32, String)>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    partition_here(&engine, partition)?;
    Ok(Json(engine.replay_integration_delivery(&id, &principal).await?.summary()).into_response())
}

pub async fn discard_delivery(Path((partition, id)): Path<(u32, String)>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    partition_here(&engine, partition)?;
    Ok(Json(engine.discard_integration_delivery(&id, &principal).await?.summary()).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileDelivery {
    /// `release_hold` (restored or cloned data) or `resume_capture` (after a full backlog).
    action: String,
    /// For `release_hold`: `resume` or `mark_unknown` the deliveries restored from before the hold.
    #[serde(default)]
    restored: Option<RestoredWork>,
    confirm: bool,
}

/// An administrator's reconciliation: release a restored lattice's hold, or accept the
/// events missed while capture was stopped and capture again.
pub async fn reconcile_delivery(Path(partition): Path<u32>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<ReconcileDelivery>, JsonRejection>) -> ApiResult {
    principal.require_admin()?;
    partition_here(&engine, partition)?;
    let request = input(body)?;
    if !request.confirm {
        return Err(ApiError::invalid("Set confirm to true to reconcile integration delivery."));
    }
    let control = match (request.action.as_str(), request.restored) {
        ("release_hold", Some(restored)) => engine.release_integration_hold(restored, &principal).await?,
        ("release_hold", None) => return Err(ApiError::invalid("Say what happens to restored deliveries: restored is resume or mark_unknown.")),
        ("resume_capture", None) => engine.resume_integration_capture(&principal).await?,
        _ => return Err(ApiError::invalid("action must be release_hold (with restored) or resume_capture.")),
    };
    Ok(Json(control).into_response())
}

// --- external MCP servers (see `hexdb_core::mcp_client`) ----------------------------

/// The servers HexDB knows, and how each signs in.
pub async fn mcp_providers(State(_): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    let providers: Vec<_> = PROVIDERS.iter().map(|preset| {
        let mut manifest = json!(preset);
        manifest["version"] = json!(1);
        manifest["only_resources"] = json!(hexdb_core::mcp_client::operations::only_resources(preset.id));
        if preset.endpoint.is_empty() {
            manifest["requires_endpoint"] = json!(true);
            manifest["allowed_hosts"] = json!(preset.tenant_domains().iter().map(|domain| format!("*.{domain}")).collect::<Vec<_>>());
        } else {
            manifest["allowed_hosts"] = json!([reqwest::Url::parse(preset.endpoint).ok().and_then(|u| u.host_str().map(str::to_owned))]);
        }
        manifest["operations"] = json!(hexdb_core::mcp_client::operations::for_provider(preset.id)
            .map(|op| json!({"id":op.id, "title":op.title, "tool":op.tool})).collect::<Vec<_>>());
        manifest
    }).collect();
    Ok(Json(json!({"providers":providers})).into_response())
}

pub async fn mcp_connections(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    Ok(Json(json!({"connections": engine.list_mcp_connections(&principal).await?})).into_response())
}

pub async fn create_mcp_connection(State(engine): Engine, Auth(principal): Auth, body: Result<Json<NewMcpConnection>, JsonRejection>) -> ApiResult {
    Ok(Json(engine.create_mcp_connection(input(body)?, &principal).await?).into_response())
}

pub async fn mcp_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    Ok(Json(engine.get_mcp_connection(&id, &principal).await?).into_response())
}

pub async fn update_mcp_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<McpConnectionChange>, JsonRejection>) -> ApiResult {
    Ok(Json(engine.update_mcp_connection(&id, input(body)?, &principal).await?).into_response())
}

pub async fn delete_mcp_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    engine.delete_mcp_connection(&id, &principal).await?;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

/// Which credentials are stored (never what's in them): the caller's own, or every one
/// for an administrator.
pub async fn mcp_credentials(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    Ok(Json(json!({"credentials": engine.list_mcp_grants(&id, &principal).await?})).into_response())
}

pub async fn put_mcp_credential(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<NewMcpCredential>, JsonRejection>) -> ApiResult {
    Ok(Json(engine.put_mcp_credential(&id, input(body)?, &principal).await?).into_response())
}

#[derive(Deserialize)]
pub struct WhichCredential {
    #[serde(default)]
    shared: bool,
}

pub async fn delete_mcp_credential(Path(id): Path<String>, Query(which): Query<WhichCredential>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    engine.delete_mcp_credential(&id, which.shared, &principal).await?;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

/// The provider's operations HexDB has, and whether the server's tools match (administrators).
pub async fn discover_mcp(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    Ok(Json(engine.discover_mcp(&id, &principal).await?).into_response())
}

/// Run one approved operation, without a model. The caller's own words are the question.
pub async fn read_mcp(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth, body: Result<Json<McpRead>, JsonRejection>) -> ApiResult {
    require_manage(&principal)?;
    let mut read = input(body)?;
    if read.question.is_empty() {
        read.question = read.input["query"].as_str().unwrap_or_default().to_string();
    }
    Ok(Json(engine.read_mcp(&id, &read, &principal, "integration.mcp.read").await?).into_response())
}

/// Reach the server with the stored credential and count its tools; calls none of them.
pub async fn test_mcp_connection(Path(id): Path<String>, State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    Ok(Json(engine.test_mcp_connection(&id, &principal).await?).into_response())
}
