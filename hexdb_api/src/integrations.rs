use crate::auth::Auth;
use crate::handlers::{ApiError, ApiResult, Engine};
use axum::{
    extract::{rejection::JsonRejection, Path, State},
    response::IntoResponse,
    Json,
};
use hexdb_core::integrations::{
    AdapterOutcome, DeliveryState, ImportJob, IntegrationConnection, NotificationRule,
};
use serde_json::json;

fn require_manage(principal: &hexdb_core::Principal) -> Result<(), ApiError> {
    principal.require_action(hexdb_core::Action::Integrations).map_err(Into::into)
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

pub async fn delivery(State(engine): Engine, Auth(principal): Auth) -> ApiResult {
    require_manage(&principal)?;
    let intents = engine.list_integration_delivery_intents().await?;
    let outbox = engine.list_integration_outbox().await?;
    let outbox: Vec<_> = outbox.iter().map(|record| json!({
        "event_id": record.event_id,
        "partition": record.partition,
        "history_id": record.history_id,
        "commit_seq": record.commit_seq,
        "operation": record.operation,
        "slice": record.slice,
        "created": record.created,
    })).collect();
    Ok(Json(json!({"intents": intents, "outbox": outbox})).into_response())
}

pub async fn delivery_attempts(
    Path(id): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    require_manage(&principal)?;
    let attempts = engine.list_integration_delivery_attempts(Some(&id)).await?;
    Ok(Json(json!({"attempts": attempts})).into_response())
}

pub async fn record_attempt(
    Path(id): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
    Json(outcome): Json<AdapterOutcome>,
) -> ApiResult {
    require_manage(&principal)?;
    let intent = engine.record_integration_delivery_attempt(&id, outcome, &principal.login).await?;
    Ok(Json(intent).into_response())
}

pub async fn pause_delivery(
    Path(id): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    require_manage(&principal)?;
    let intent = engine.set_integration_delivery_state(&id, DeliveryState::Paused, &principal.login).await?;
    Ok(Json(intent).into_response())
}

pub async fn replay_delivery(
    Path(id): Path<String>,
    State(engine): Engine,
    Auth(principal): Auth,
) -> ApiResult {
    require_manage(&principal)?;
    let intent = engine.replay_integration_delivery(&id, &principal.login).await?;
    Ok(Json(intent).into_response())
}
