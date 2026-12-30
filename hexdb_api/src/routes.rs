use axum::{
    extract::{DefaultBodyLimit, Request},
    http::Method,
    middleware::{self, Next},
    response::{Redirect, Response},
    routing::{get, post, put},
    Extension, Router,
};
use std::{path::PathBuf, sync::Arc};
use hexdb_core::engine::HexDBEngine;
use hexdb_query::HexDBSchema;
use tower_http::services::{ServeDir, ServeFile};
use crate::handlers::*;

/// URL prefix the admin UI is served under. Must match `base` in hexdb_admin/vite.config.ts.
pub const UI_PREFIX: &str = "/ui";
const UI_ROOT: &str = "/ui/";

/// True for the admin UI's paths (`/ui` and below), and not for tessellations
/// whose names merely start with "ui".
pub fn is_ui_path(path: &str) -> bool {
    path == UI_PREFIX || path.starts_with(UI_ROOT)
}

/// Request body limit for bulk endpoints (`limits.max_request_mb`). Single-document writes allow at least `limits.max_document_kb`; other endpoints use axum's 2 MB default.
pub fn bulk_body_limit(engine: &HexDBEngine) -> usize {
    (engine.config.limits.max_request_mb.max(1) as usize).saturating_mul(1024 * 1024)
}

/// Build the HTTP router.
/// `ui_dir` is the built admin UI (Vite `dist`) directory; pass `None` to disable the UI.
pub fn app_router(
    engine: Arc<HexDBEngine>,
    schema: HexDBSchema,
    ui_dir: Option<PathBuf>,
    shutdown_handle: ShutdownHandle,
) -> Router {
    let body_limit = bulk_body_limit(&engine);
    // Single-document writes may carry a document up to limits.max_document_kb
    // (checked by the engine); allow at least that much body, with room for JSON.
    let document_limit = body_limit.max((engine.config.limits.max_document_kb as usize + 64).saturating_mul(1024));
    // Static segments (health, users, _bulk, ...) take priority over the
    // `{tessellation}` and `{id}` parameters, so these names are reserved.
    let mut router = Router::new()
        // Authentication
        .route("/auth/login", post(crate::auth::login))
        .route("/auth/logout", post(crate::auth::logout))
        .route("/auth/me", get(crate::auth::me))
        .route("/auth/password", post(crate::auth::change_password))
        .route("/auth/mfa", get(crate::auth::mfa_status))
        .route("/auth/mfa/setup", post(crate::auth::mfa_setup))
        .route("/auth/mfa/enable", post(crate::auth::mfa_enable))
        .route("/auth/mfa/disable", post(crate::auth::mfa_disable))
        .route("/auth/mfa/backup-codes", post(crate::auth::mfa_backup_codes))
        .route("/auth/keys", get(crate::auth::list_keys).post(crate::auth::create_key))
        .route("/auth/quota", get(crate::auth::quota))
        .route("/auth/keys/{id}", axum::routing::delete(crate::auth::revoke_key))

        // Utility, Health, Status
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/openapi.json", get(openapi))
        .route("/status", get(status))
        .route("/status/history", get(status_history))
        .route("/logs", get(logs))
        .route("/audit", get(audit))
        .route("/audit/verify", get(audit_verify))
        .route("/audit/access", get(access_log))
        .route("/audit/digest", post(send_digest))
        .route("/audit/archive", get(audit_archive_status))
        .route("/audit/archive/check", post(audit_archive_check))
        .route("/audit/archive/verify", post(audit_archive_verify))
        .route("/blocklist", get(crate::blocklist::list).post(crate::blocklist::add))
        .route("/blocklist/{id}", axum::routing::delete(crate::blocklist::remove))
        .route("/deletes", get(list_deletes))
        .route("/deletes/{batch}", get(get_delete).delete(purge_delete))
        .route("/deletes/{batch}/restore", post(restore_delete))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/status/partitions", get(get_partitions).put(put_partitions))
        .route("/status/partitions/form", post(form_partition))
        .route("/status/partitions/move", post(move_slice))
        .route("/status/partitions/move/abort", post(abort_slice_move))
        .route("/status/partitions/move/undo", post(undo_slice_move))
        .route("/status/partitions/rebalance", post(set_rebalancing))
        .route("/status/partitions/remove", post(remove_partition))
        .route("/config", get(crate::config::get_config).put(crate::config::put_config))
        .route("/config/history", get(crate::config::config_history))
        .route("/config/versions/{version}", get(crate::config::config_version))
        .route("/config/rollback", post(crate::config::rollback_config))
        .route("/ai", get(crate::config::ai_status))
        .route("/ai/test", post(crate::config::ai_test))
        .route("/ai/complete", post(crate::config::ai_complete))
        .route("/ai/estimate", get(crate::config::ai_estimate))
        .route("/ai/chat", get(crate::agent::chat_status).post(crate::agent::chat))
        .route("/quarantine", get(crate::quarantine::list))
        .route("/quarantine/rescan", post(crate::quarantine::rescan))
        .route("/quarantine/test-scanner", post(crate::quarantine::test_scanner))
        .route("/quarantine/{id}", axum::routing::delete(crate::quarantine::delete))
        .route("/quarantine/{id}/release", post(crate::quarantine::release))
        .route("/approvals", get(crate::approvals::list))
        .route("/approvals/rules", get(crate::approvals::rules).put(crate::approvals::set_rules))
        .route("/approvals/{id}", get(crate::approvals::get))
        .route("/approvals/{id}/content", get(crate::approvals::content))
        .route("/approvals/{id}/approve", post(crate::approvals::approve))
        .route("/approvals/{id}/decline", post(crate::approvals::decline))
        .route("/approvals/{id}/withdraw", post(crate::approvals::withdraw))
        .route("/approvals/{id}/reviewers", axum::routing::put(crate::approvals::set_reviewers))
        .route("/approvals/{id}/comments", post(crate::approvals::comment))
        .route("/approvals/{id}/threads/{thread}/resolve", post(crate::approvals::resolve))
        .route("/approvals/{id}/threads/{thread}/reopen", post(crate::approvals::reopen))
        .route("/approvals/{id}/rollback", post(crate::approvals::rollback))
        .route("/shares", get(crate::shares::list).post(crate::shares::create))
        .route("/shares/{code}", axum::routing::delete(crate::shares::delete))
        .route("/_s/{code}", get(crate::shares::info))
        .route("/_s/{code}/unlock", post(crate::shares::unlock))
        .route("/_s/{code}/content", get(crate::shares::content))
        .route("/_s/{code}/thumbnail", get(crate::shares::thumbnail))
        .route("/_s/{code}/files", get(crate::shares::files))
        .route("/a2a", post(crate::a2a::post))
        .route("/.well-known/agent-card.json", get(crate::a2a::agent_card))
        .route("/.well-known/oauth-protected-resource", get(crate::auth::protected_resource))
        .route("/.well-known/oauth-protected-resource/mcp", get(crate::auth::protected_resource))
        .route(crate::a2a::JWKS_PATH, get(crate::a2a::jwks))
        .route("/mcp", post(crate::mcp::post).get(crate::mcp::not_offered).delete(crate::mcp::not_offered))
        .route("/join", post(join_info))

        // Streams (publish/subscribe)
        .route("/queues", get(crate::queues::list).post(crate::queues::create))
        .route("/queues/{name}", get(crate::queues::get).put(crate::queues::update).delete(crate::queues::delete))
        .route("/queues/{name}/messages", post(crate::queues::send).layer(DefaultBodyLimit::max(body_limit)))
        .route("/queues/{name}/receive", post(crate::queues::receive))
        .route("/queues/{name}/ack", post(crate::queues::ack))
        .route("/queues/{name}/nack", post(crate::queues::nack))
        .route("/queues/{name}/extend", post(crate::queues::extend))
        .route("/streams", get(crate::streams::list).post(crate::streams::create))
        .route("/streams/{name}", get(crate::streams::get).put(crate::streams::update).delete(crate::streams::delete))
        .route(
            "/streams/{name}/messages",
            get(crate::streams::read).post(crate::streams::publish).layer(DefaultBodyLimit::max(body_limit)),
        )
        .route("/streams/{name}/groups/{group}/commit", post(crate::streams::commit))
        .route("/streams/{name}/subscribe", get(crate::streams::subscribe))
        .route("/streams/{name}/ws", get(crate::streams::subscribe_socket))

        // Functions and schedules
        .route("/functions", get(crate::functions::list).post(crate::functions::create))
        .route("/functions/{name}", get(crate::functions::get).put(crate::functions::update).delete(crate::functions::delete))
        .route("/functions/{name}/run", post(crate::functions::run).layer(DefaultBodyLimit::max(body_limit)))
        .route("/schedules", get(crate::functions::list_schedules).post(crate::functions::create_schedule))
        .route(
            "/schedules/{name}",
            get(crate::functions::get_schedule).put(crate::functions::update_schedule).delete(crate::functions::delete_schedule),
        )
        .route("/schedules/{name}/run", post(crate::functions::run_schedule))

        // Triggers
        .route("/triggers", get(crate::triggers::list).post(crate::triggers::create))
        .route("/triggers/{name}", get(crate::triggers::get).put(crate::triggers::update).delete(crate::triggers::delete))
        .route("/plugins", get(plugins))
        .route("/plugins/{id}/resync", post(crate::handlers::plugin_resync))
        .route("/integrations", get(crate::integrations::list))
        .route("/integrations/connections", get(crate::integrations::connections).post(crate::integrations::create_connection))
        .route("/integrations/connections/{id}", get(crate::integrations::get_connection).put(crate::integrations::update_connection).delete(crate::integrations::delete_connection))
        .route(hexdb_core::mcp_client::oauth::CALLBACK, get(crate::integrations::mcp_callback))
        .route("/integrations/mcp/connections/{id}/oauth/start", post(crate::integrations::mcp_start))
        .route("/integrations/mcp/connections/{id}/oauth/finish", post(crate::integrations::mcp_finish))
        .route("/integrations/mcp/providers", get(crate::integrations::mcp_providers))
        .route("/integrations/mcp/connections", get(crate::integrations::mcp_connections).post(crate::integrations::create_mcp_connection))
        .route("/integrations/mcp/connections/{id}", get(crate::integrations::mcp_connection).patch(crate::integrations::update_mcp_connection).delete(crate::integrations::delete_mcp_connection))
        .route("/integrations/mcp/connections/{id}/credential", get(crate::integrations::mcp_credentials).put(crate::integrations::put_mcp_credential).delete(crate::integrations::delete_mcp_credential))
        .route("/integrations/mcp/connections/{id}/test", post(crate::integrations::test_mcp_connection))
        .route("/integrations/mcp/connections/{id}/discover", post(crate::integrations::discover_mcp))
        .route("/integrations/mcp/connections/{id}/read", post(crate::integrations::read_mcp))
        .route("/integrations/rules", get(crate::integrations::rules).post(crate::integrations::create_rule))
        .route("/integrations/connections/{id}/test", post(crate::integrations::test_connection))
        .route("/integrations/connections/{id}/grants", get(crate::integrations::connection_grants))
        .route("/integrations/rules/{id}", get(crate::integrations::get_rule).put(crate::integrations::update_rule).delete(crate::integrations::delete_rule))
        .route("/integrations/rules/{id}/preview", post(crate::integrations::preview_rule))
        .route("/integrations/imports", get(crate::integrations::imports).post(crate::integrations::create_import))
        .route("/integrations/imports/{id}", get(crate::integrations::get_import).put(crate::integrations::update_import).delete(crate::integrations::delete_import))
        .route("/integrations/imports/{id}/preview", post(crate::integrations::preview_import))
        .route("/integrations/imports/{id}/run", post(crate::integrations::run_import))
        .route("/integrations/imports/{id}/status", get(crate::integrations::import_status))
        .route("/integrations/delivery/{partition}", get(crate::integrations::delivery))
        .route("/integrations/delivery/{partition}/reconcile", post(crate::integrations::reconcile_delivery))
        .route("/integrations/delivery/{partition}/{id}/attempts", get(crate::integrations::delivery_attempts))
        .route("/integrations/delivery/{partition}/{id}/pause", post(crate::integrations::pause_delivery))
        .route("/integrations/delivery/{partition}/{id}/replay", post(crate::integrations::replay_delivery))
        .route("/integrations/delivery/{partition}/{id}/discard", post(crate::integrations::discard_delivery))
        .route("/changes", get(crate::changes::changes))
        .route("/changes/stream", get(crate::changes::change_stream))
        .route("/changes/ws", get(crate::changes::change_socket))

        // Lattice replication (hex to hex, token-protected)
        .route("/lattice/snapshot", get(crate::lattice::snapshot))
        .route("/lattice/catalog", get(crate::lattice::catalog))
        .route("/lattice/snapshot/{tessellation}", get(crate::lattice::snapshot_page))
        .route("/lattice/slice-snapshot/{tessellation}", get(crate::lattice::slice_snapshot))
        .route("/lattice/changes", get(crate::lattice::changes))
        .route("/lattice/chunks/{id}", get(crate::lattice::chunk))
        .route("/lattice/revoke", post(crate::lattice::revoke))
        .route("/lattice/tx/prepare", post(crate::lattice::tx_call))
        .route("/lattice/tx/cut", post(crate::lattice::tx_call))
        .route("/lattice/tx/move", post(crate::lattice::tx_call))
        .route("/lattice/tx/finish", post(crate::lattice::tx_call))
        .route("/lattice/tx/decision", post(crate::lattice::tx_call))
        .route("/lattice/tx/read", post(crate::lattice::tx_call))
        .route("/lattice/tx/match", post(crate::lattice::tx_call))
        .route("/lattice/tx/history", post(crate::lattice::tx_call))
        .route("/lattice/tx/index", post(crate::lattice::tx_call))
        .route("/lattice/audit", post(crate::lattice::audit))
        .route("/lattice/update-self", post(crate::lattice::update_self))
        .route("/lattice/access", post(crate::lattice::access))
        .route("/lattice/ai-usage", post(crate::lattice::ai_usage))
        .route("/lattice/content", post(crate::lattice::content))
        .route(crate::oracle::TOOL_PATH, post(crate::oracle::ai_tool))
        .route(
            crate::oracle::MCP_PATH,
            post(crate::oracle::mcp_read).layer(DefaultBodyLimit::max(crate::oracle::MCP_BODY_LIMIT)),
        )
        .route(hexdb_core::review::STORE_PATH, post(crate::reviews::store))
        .route("/security/reviews", get(crate::reviews::list).post(crate::reviews::run))
        .route("/security/email-test", post(crate::reviews::email_test))
        .route("/security/alert-test", post(crate::reviews::alert_test))
        .route("/lattice/rehash-key", post(crate::lattice::rehash_key))
        .route("/lattice/mfa-step", post(crate::lattice::mfa_step))
        .route("/lattice/first-password", post(crate::lattice::first_password))
        .route("/lattice/share-download", post(crate::lattice::share_download))
        .route("/lattice/throttle", post(crate::lattice::throttle))
        .route("/lattice/elect", post(crate::lattice::elect))
        .route("/lattice/vote", post(crate::lattice::vote))
        .route("/lattice/retire", post(crate::lattice::retire))
        .route("/lattice/control/hexes", get(crate::lattice::control_hexes))
        .route("/lattice/control/retire", post(crate::lattice::control_retire))
        .route("/lattice/control/audit-archive", post(crate::lattice::control_audit_archive))
        .route("/lattice/audit-archive", post(crate::lattice::audit_archive))
        .route("/transactions", post(transaction).layer(DefaultBodyLimit::max(body_limit)))
        .route("/flush", post(flush))
        .route("/backup", post(backup))
        .route("/backups", get(list_backups))
        .route("/backups/continuous", get(continuous_backups))
        .route("/backups/drill", get(backup_drill).post(run_backup_drill))
        .route("/backups/drill/history", post(run_history_drill))
        .route("/compact", post(compact))
        .route("/scrub", post(scrub))
        .route("/shutdown", post(shutdown))

        // GraphQL (the admin UI's Queries page is the console)
        .route("/graphql", post(graphql).layer(DefaultBodyLimit::max(body_limit)))
        .route("/sql", post(crate::sql::run).layer(DefaultBodyLimit::max(body_limit)))
        .route("/sql/tables", get(crate::sql::tables))
        .route("/sql/columns", get(crate::sql::columns))

        // Tessellations
        .route("/tessellations", get(list_tessellations).post(create_tessellation))
        .route("/tessellations/{name}", get(get_tessellation).delete(delete_tessellation))
        .route("/tessellations/{name}/quota", axum::routing::put(set_quota))
        .route("/tessellations/{name}/indexes", get(list_indexes).post(create_index))
        .route("/tessellations/{name}/detokenize", post(detokenize))
        .route("/tessellations/{name}/indexes/{index}", axum::routing::delete(drop_index))
        .route("/tessellations/{name}/advice", get(advice))
        .route("/queries/shapes", get(query_shapes))
        .route("/tessellations/{name}/schemas", get(get_schemas).post(add_schema).delete(drop_schemas))
        .route("/tessellations/{name}/schemas/check", post(check_schema))
        .route("/tessellations/{name}/schemas/infer", get(infer_schema))
        .route("/tessellations/{name}/schemas/rollback", post(rollback_schema))
        .route("/tessellations/{name}/schemas/pending", put(save_pending_schema).delete(discard_pending_schema))
        .route("/tessellations/{name}/schemas/pending/apply", post(apply_pending_schema))
        .route("/updates", get(get_updates))
        .route("/updates/rollout", post(start_rollout))
        .route("/retire", get(crate::handlers::list_retiring))
        .route("/retire/{hex}", post(crate::handlers::retire_hex).delete(crate::handlers::unretire_hex))
        .route("/analyzers", get(list_analyzers))
        .route("/analyzers/_analyze", post(analyze))

        // Users and roles
        .route("/users", get(list_users).post(create_user))
        .route("/users/{user}", get(get_user).put(replace_user).patch(patch_user).delete(delete_user))
        .route("/roles", get(list_roles).post(create_role))
        .route("/roles/{name}", get(get_role).put(update_role).patch(update_role).delete(delete_role))

        // Documents
        .route("/{tessellation}", get(list_docs).post(insert_doc).layer(DefaultBodyLimit::max(document_limit)))
        .route("/{tessellation}/count", get(count_docs))
        .route(
            "/{tessellation}/_query",
            post(query_docs).layer(DefaultBodyLimit::max(body_limit)),
        )
        .route(
            "/{tessellation}/_aggregate",
            post(aggregate_docs).layer(DefaultBodyLimit::max(body_limit)),
        )
        .route(
            "/{tessellation}/_bulk",
            post(bulk_insert)
                .put(bulk_replace)
                .patch(bulk_patch)
                .layer(DefaultBodyLimit::max(body_limit)),
        )
        .route(
            "/{tessellation}/_upsert",
            post(upsert_docs).layer(DefaultBodyLimit::max(body_limit)),
        )
        .route(
            "/{tessellation}/_update",
            post(update_where).layer(DefaultBodyLimit::max(body_limit)),
        )
        .route("/{tessellation}/_delete", post(delete_where))
        .route("/{tessellation}/_folders", axum::routing::delete(delete_root_folder))
        .route("/{tessellation}/_folders/{*path}", axum::routing::delete(delete_folder))
        // Files tessellations (uploads stream, so they have no body limit here;
        // files.max_file_mb and storage.disk_mb apply)
        .route(
            "/{tessellation}/_files/{*path}",
            get(crate::files::download_path).put(crate::files::upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/{tessellation}/_trash", get(crate::files::trash).delete(crate::files::empty_trash))
        .route("/{tessellation}/_reextract", post(crate::files::reextract))
        .route("/{tessellation}/_ai_tag", post(crate::config::ai_tag))
        .route("/{tessellation}/_ai_thumbnails", post(crate::config::ai_thumbnails))
        .route("/{tessellation}/_uploads", post(crate::files::begin_upload))
        .route(
            "/{tessellation}/_uploads/{id}",
            get(crate::files::upload_status)
                .patch(crate::files::upload_part)
                .delete(crate::files::abort_upload)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/{tessellation}/_uploads/{id}/complete", post(crate::files::complete_upload))
        .route("/{tessellation}/_trash/{id}", axum::routing::delete(crate::files::purge))
        .route("/{tessellation}/_trash/{id}/restore", post(crate::files::restore))
        .route("/{tessellation}/{id}/content", get(crate::files::download))
        .route("/{tessellation}/{id}/versions", get(crate::files::versions))
        .route("/{tessellation}/{id}/thumbnail", get(crate::files::thumbnail))
        .route("/{tessellation}/{id}/versions/{version}/restore", post(crate::files::restore_version))
        .route(
            "/{tessellation}/{id}",
            get(get_doc).put(replace_doc).patch(patch_doc).delete(delete_doc).layer(DefaultBodyLimit::max(document_limit)),
        );

    // Admin UI routes and static assets. Unknown paths under /ui fall back to
    // index.html so client-side routes work.
    if let Some(dir) = ui_dir {
        let index = dir.join("index.html");
        router = router
            .route("/", get(|| async { Redirect::temporary(UI_ROOT) }))
            .nest_service(UI_PREFIX, ServeDir::new(dir).fallback(ServeFile::new(index)));
    }

    // Layers run outside-in from the last one added: security headers, then
    // the client address, then request logging, then the IP blocklist, then CORS (preflights end
    // there), then the request timeout, then signing answers for other hexes,
    // then authentication, then forwarding (AI questions to the Oracle, and
    // writes to the Overseer on replicas), then the route.
    // Validated at startup (see main).
    let proxies = Arc::new(crate::client::TrustedProxies::parse(&engine.config.network.trusted_proxies).unwrap_or_default());
    let timeout = std::time::Duration::from_secs(engine.config.limits.request_timeout_seconds.max(1));
    let blocklist = crate::blocklist::Blocklist::start(engine.clone());
    let rest = router
        .layer(middleware::from_fn_with_state(engine.clone(), crate::forward::forward_writes))
        .layer(middleware::from_fn_with_state(engine.clone(), crate::auth::authenticate))
        // Outside authentication, so a forwarded request's refusal (401, 403) is signed too.
        .layer(middleware::from_fn_with_state(engine.clone(), crate::lattice::sign_responses))
        .layer(middleware::from_fn_with_state(timeout, crate::server::request_timeout))
        .layer(middleware::from_fn_with_state(engine.clone(), crate::cors::cors))
        .layer(middleware::from_fn_with_state(blocklist.clone(), crate::blocklist::check))
        .layer(middleware::from_fn_with_state(engine.clone(), log_request))
        .layer(middleware::from_fn_with_state((proxies, engine.clone()), crate::client::resolve_client))
        .layer(middleware::from_fn_with_state(engine.clone(), crate::auth::security_headers))
        .layer(middleware::from_fn(key_fence))
        // Outermost: it sees whether anything inside read the request's body.
        .layer(middleware::from_fn(crate::server::drain_unread))
        .layer(Extension(shutdown_handle))
        .layer(Extension(blocklist))
        .layer(Extension(schema))
        .with_state(engine);
    // gRPC calls (content-type application/grpc) run as REST requests through all of the above.
    crate::grpc::with_grpc(rest, body_limit)
}

/// Who made a request, recorded by the authentication middleware for the request log.
#[derive(Clone)]
pub struct AuditUser(pub String);

/// Log every API request once it completes. Writes are logged at INFO so they
/// show up on the Logs page by default; reads (including the UI's own polling)
/// are logged at DEBUG.
/// Once the key service refused the storage key, every request is refused while the hex stops.
async fn key_fence(request: Request, next: Next) -> Response {
    use axum::response::IntoResponse;
    if hexdb_core::kms::key_refused() {
        return crate::handlers::ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, "key_refused", "The storage key was refused by the key service; this hex is stopping.").into_response();
    }
    next.run(request).await
}

async fn log_request(axum::extract::State(engine): axum::extract::State<Arc<HexDBEngine>>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let client = crate::auth::client_address(request.extensions());
    let started = std::time::Instant::now();
    let response = next.run(request).await;
    let user = response.extensions().get::<AuditUser>().map(|u| u.0.clone()).unwrap_or_else(|| "-".into());
    let status = response.status().as_u16();
    let millis = started.elapsed().as_millis() as u64;
    if is_ui_path(&path) {
        return response;
    }
    // Query and aggregate requests are POSTs but only read.
    let read = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS)
        || path.ends_with("/_query")
        || path.ends_with("/_aggregate");
    if status >= 500 {
        tracing::error!(target: "hexdb_api::requests", %method, %path, status, millis, %user, %client, "{} {} -> {}", method, path, status);
    } else if status == 401 || status == 403 {
        tracing::warn!(target: "hexdb_api::requests", %method, %path, status, millis, %user, %client, "{} {} -> {}", method, path, status);
        // A signed-in user refused something is worth keeping; anonymous 401s
        // are only noise. Capped per user, so denials can't fill the disk.
        if status == 403 {
            let details = match denial_budget(&user) {
                Denial::Record => Some(serde_json::json!({ "method": method.as_str() })),
                Denial::RecordLast => Some(serde_json::json!({
                    "method": method.as_str(),
                    "note": format!("More than {} denials this minute; the rest of this minute's aren't recorded.", DENIALS_PER_MINUTE),
                })),
                Denial::Skip => None,
            };
            if let Some(details) = details {
                let event = hexdb_core::AuditEvent::new(&user, "access.denied", &path).outcome("denied").client(&client).details(details);
                engine.record_audit(event).await;
            }
        }
    } else if read && status < 400 {
        tracing::debug!(target: "hexdb_api::requests", %method, %path, status, millis, %user, %client, "{} {} -> {}", method, path, status);
    } else {
        tracing::info!(target: "hexdb_api::requests", %method, %path, status, millis, %user, %client, "{} {} -> {}", method, path, status);
    }
    response
}

/// Denied requests recorded in the audit trail per user per minute.
const DENIALS_PER_MINUTE: u32 = 30;

#[derive(Debug, PartialEq)]
enum Denial {
    Record,
    /// The last one recorded this minute (it says so).
    RecordLast,
    Skip,
}

fn denial_budget(user: &str) -> Denial {
    static COUNTS: std::sync::Mutex<Option<std::collections::HashMap<String, (u64, u32)>>> = std::sync::Mutex::new(None);
    let minute = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() / 60).unwrap_or(0);
    let mut guard = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    let counts = guard.get_or_insert_with(Default::default);
    if counts.len() > 10_000 {
        counts.retain(|_, (m, _)| *m == minute);
    }
    let entry = counts.entry(user.to_string()).or_insert((minute, 0));
    if entry.0 != minute {
        *entry = (minute, 0);
    }
    entry.1 = entry.1.saturating_add(1);
    match entry.1 {
        n if n < DENIALS_PER_MINUTE => Denial::Record,
        n if n == DENIALS_PER_MINUTE => Denial::RecordLast,
        _ => Denial::Skip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denials_are_capped_per_user() {
        let user = "denial-test-user";
        let seen: Vec<Denial> = (0..DENIALS_PER_MINUTE + 5).map(|_| denial_budget(user)).collect();
        // A minute boundary mid-test restarts the count; only check when it didn't.
        if seen.iter().filter(|d| **d == Denial::RecordLast).count() == 1 {
            assert_eq!(seen.iter().filter(|d| **d == Denial::Record).count() as u32, DENIALS_PER_MINUTE - 1);
            assert_eq!(seen.iter().filter(|d| **d == Denial::Skip).count(), 5);
        }
        assert_eq!(denial_budget("someone-else"), Denial::Record);
    }

    #[test]
    fn ui_paths_are_exact() {
        assert!(is_ui_path("/ui") && is_ui_path("/ui/") && is_ui_path("/ui/assets/x.js"));
        assert!(!is_ui_path("/uikit") && !is_ui_path("/uploads/1") && !is_ui_path("/"));
    }

    /// Every route's first path segment is a name no new tessellation can
    /// take, or the route would hide the tessellation over REST.
    #[test]
    fn every_route_name_is_reserved() {
        let source = include_str!("routes.rs");
        let mut checked = 0;
        for part in source.split(".route(\"/").skip(1) {
            let segment: String = part.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
            // Path parameters, the root, and names a tessellation can't have anyway ('.', '_').
            if segment.is_empty() || segment.starts_with('_') || hexdb_core::catalog::validate_tessellation_name(&segment).is_err() && !hexdb_core::catalog::is_route_name(&segment) {
                continue;
            }
            assert!(hexdb_core::catalog::is_route_name(&segment), "/{} is a route but a tessellation can still be named '{}'", segment, segment);
            checked += 1;
        }
        assert!(checked > 30, "found only {} routes", checked);
    }
}
