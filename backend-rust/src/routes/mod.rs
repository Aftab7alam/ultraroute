pub mod auth;
pub mod batch_test;
pub mod cloudflare_and_catalog;
pub mod codebuddy;
pub mod combos;
pub mod combos_test;
pub mod compat;
pub mod extra_api;
pub mod fallback;
pub mod health;
pub mod keys;
pub mod model_test;
pub mod models;
pub mod models_extra;
pub mod oauth;
pub mod oauth_proxy;
pub mod oidc_and_oauth;
pub mod providers;
pub mod providers_extra;
pub mod proxy;
pub mod proxy_pools;
pub mod remaining_native;
pub mod search_and_media;
pub mod settings;
pub mod sync_and_translator;
pub mod sync_jobs;
pub mod system_tools;
pub mod usage;
pub mod usage_quota;

#[cfg(test)]
mod tests_loading_cache;
#[cfg(test)]
mod tests_batch;

use crate::auth::auth_middleware;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use std::path::PathBuf;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};

/// Proxy `/v1/*` and `/v1beta/*` router shared by public requests and in-process
/// model probes (zero loopback TCP overhead, works identically when `port == 0`).
pub fn build_v1_router() -> Router<AppState> {
    Router::new()
        .route("/v1", get(proxy::list_models))
        .route("/api/v1", get(proxy::list_models))
        .route("/v1/models", get(proxy::list_models))
        .route("/api/v1/models", get(proxy::list_models))
        .route("/v1/models/info", get(extra_api::model_info))
        .route("/api/v1/models/info", get(extra_api::model_info))
        .route("/v1/models/{kind}", get(extra_api::models_by_kind))
        .route("/api/v1/models/{kind}", get(extra_api::models_by_kind))
        .route("/v1/chat/completions", post(proxy::chat_completions))
        .route("/api/v1/chat/completions", post(proxy::chat_completions))
        .route("/v1/messages", post(compat::anthropic_messages))
        .route("/api/v1/messages", post(compat::anthropic_messages))
        .route("/v1/messages/count_tokens", post(extra_api::count_tokens))
        .route("/api/v1/messages/count_tokens", post(extra_api::count_tokens))
        .route("/v1/responses", post(compat::openai_responses))
        .route("/api/v1/responses", post(compat::openai_responses))
        .route("/v1/responses/compact", post(extra_api::responses_compact))
        .route("/api/v1/responses/compact", post(extra_api::responses_compact))
        .route("/v1beta/models", get(extra_api::gemini_list_models))
        .route("/v1beta/models/{*path}", post(extra_api::gemini_generate_content))
        .route("/v1/embeddings", post(proxy::embeddings))
        .route("/api/v1/embeddings", post(proxy::embeddings))
        .route("/v1/images/generations", post(proxy::image_generations))
        .route("/api/v1/images/generations", post(proxy::image_generations))
        .route("/v1/audio/speech", post(proxy::audio_speech))
        .route("/api/v1/audio/speech", post(proxy::audio_speech))
        .route("/v1/audio/transcriptions", post(proxy::audio_transcriptions))
        .route("/api/v1/audio/transcriptions", post(proxy::audio_transcriptions))
        .route("/v1/audio/voices", get(extra_api::tts_voices))
        .route("/v1/video/generations", post(proxy::video_generations))
        .route("/api/v1/video/generations", post(proxy::video_generations))
        .route("/v1/web/fetch", post(extra_api::web_fetch))
        .route("/api/v1/web/fetch", post(extra_api::web_fetch))
        .route("/v1/search", post(search_and_media::web_search))
        .route("/api/v1/search", post(search_and_media::web_search))
        .route("/v1/api/chat", post(proxy::chat_completions))
        .route("/api/v1/api/chat", post(proxy::chat_completions))
}

pub fn build_router(state: AppState) -> Router {
    let api_router = Router::new()
        // Health / meta
        .route("/api/health", get(health::health))
        .route("/api/version", get(health::version))
        .route("/api/locale", get(health::locale))
        .route("/api/init", get(health::init))
        .route("/api/settings/database", get(health::database_status))
        .route("/api/diagnostics/metrics", get(health::benchmark_metrics))
        // Auth
        .route("/api/auth/status", get(auth::status))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/oidc/start", get(oidc_and_oauth::oidc_start))
        .route("/api/auth/oidc/callback", get(oidc_and_oauth::oidc_callback))
        .route("/api/auth/oidc/test", post(oidc_and_oauth::oidc_test))
        .route("/api/version/update", get(system_tools::version_update))
        .route("/api/version/shutdown", post(system_tools::graceful_shutdown))
        .route("/api/shutdown", post(system_tools::graceful_shutdown))
        // Settings
        .route("/api/settings", get(settings::get_settings).patch(settings::patch_settings).put(settings::patch_settings))
        .route("/api/settings/require-login", get(settings::require_login))
        .route("/api/settings/proxy-test", post(compat::proxy_test))
        // API Keys
        .route("/api/keys", get(keys::list_keys).post(keys::create_key))
        .route("/api/keys/{id}", get(keys::get_key).patch(keys::update_key).put(keys::update_key).delete(keys::delete_key))
        // Providers & custom nodes
        .route("/api/providers", get(providers::list_connections).post(providers::create_connection))
        .route("/api/providers/health", get(providers::providers_health))
        .route("/api/providers/events", get(providers_extra::events_stream))
        .route("/api/providers/client", get(providers_extra::list_client))
        .route("/api/providers/bulk", post(providers_extra::bulk_create))
        .route("/api/providers/validate", post(providers_extra::validate_provider))
        .route("/api/providers/test-batch", post(models_extra::providers_test_batch))
        .route("/api/providers/suggested-models", get(providers_extra::suggested_models))
        .route("/api/providers/kilo/free-models", get(providers_extra::kilo_free_models))
        .route("/api/providers/weavy/pool", get(providers_extra::weavy_pool))
        .route("/api/providers/{id}", get(providers::get_connection).patch(providers::update_connection).put(providers::update_connection).delete(providers::delete_connection))
        .route("/api/providers/{id}/models", get(providers_extra::connection_models))
        .route("/api/providers/{id}/sync-models", get(sync_and_translator::get_sync_models).post(sync_jobs::start_sync_job).put(sync_and_translator::put_sync_models).delete(sync_and_translator::delete_sync_models))
        .route("/api/providers/{id}/sync-models/jobs/{jobId}", get(sync_jobs::get_sync_job))
        .route("/api/providers/{id}/sync-models/jobs/{jobId}/cancel", post(sync_jobs::cancel_sync_job))
        .route("/api/providers/{id}/sync-models/jobs/{jobId}/stream", get(sync_jobs::stream_sync_job))
        .route("/api/providers/{id}/test", post(providers_extra::test_connection))
        .route("/api/providers/{id}/test-models", post(search_and_media::test_provider_models))
        .route("/api/provider-nodes", get(providers::list_nodes).post(providers::create_node))
        .route("/api/provider-nodes/validate", post(providers_extra::validate_node))
        .route("/api/provider-nodes/{id}", get(providers::get_node).patch(providers::update_node).put(providers::update_node).delete(providers::delete_node))
        // Proxy pools
        .route("/api/proxy-pools", get(proxy_pools::list_pools).post(proxy_pools::create_pool))
        .route("/api/proxy-pools/cloudflare-deploy", post(remaining_native::cloudflare_deploy))
        .route("/api/proxy-pools/deno-deploy", post(remaining_native::deno_deploy))
        .route("/api/proxy-pools/vercel-deploy", post(remaining_native::vercel_deploy))
        .route("/api/proxy-pools/{id}", get(proxy_pools::get_pool).patch(proxy_pools::update_pool).put(proxy_pools::update_pool).delete(proxy_pools::delete_pool))
        .route("/api/proxy-pools/{id}/test", post(extra_api::test_proxy_pool))
        // Combos
        .route("/api/combos", get(combos::list_combos).post(combos::create_combo))
        .route("/api/combos/health", get(combos::combos_health))
        .route("/api/combos/{id}", get(combos::get_combo).patch(combos::update_combo).put(combos::update_combo).delete(combos::delete_combo))
        .route("/api/combos/{id}/remove-targets", post(combos::remove_targets))
        .route("/api/combos/{id}/test", get(combos_test::get_combo_test).post(combos_test::run_combo_test))
        .route("/api/combos/{id}/test/cancel", post(combos_test::cancel_combo_test))
        // Models & testing
        .route("/api/models", get(models::get_models))
        .route("/api/models/alias", get(models::get_aliases).put(models::put_alias).delete(models::delete_alias))
        .route("/api/models/disabled", get(models::get_disabled).put(models::update_disabled).post(models::update_disabled).delete(models::update_disabled))
        .route("/api/models/blocks", get(models::get_blocks).put(models::update_blocks).post(models::update_blocks).delete(models::update_blocks))
        .route("/api/models/custom", get(models::get_custom).post(models::add_custom).delete(models::delete_custom))
        .route("/api/models/synced", get(models::get_synced))
        .route("/api/models/metadata", get(models_extra::get_metadata))
        .route("/api/models/metadata/refresh", post(cloudflare_and_catalog::metadata_refresh))
        .route("/api/models/capabilities", get(extra_api::get_capabilities))
        .route("/api/models/capabilities/probe", post(extra_api::probe_capabilities))
        .route("/api/models/compatibility", get(models_extra::get_compatibility))
        .route("/api/models/bootstrap", get(models_extra::get_bootstrap).post(models_extra::bootstrap))
        .route("/api/models/auto-test", get(batch_test::get_auto_test).patch(batch_test::patch_auto_test).post(batch_test::post_auto_test))
        .route("/api/models/test-results", get(models::get_test_results))
        .route("/api/models/test-batch", get(batch_test::get_test_batch).post(batch_test::post_test_batch).delete(batch_test::delete_test_batch))
        .route("/api/models/test-batch/active", get(batch_test::active_test_batch))
        .route("/api/models/test-batch/{jobId}", get(batch_test::get_test_batch_job))
        .route("/api/models/test-batch/{jobId}/pause", post(batch_test::pause_test_batch_job))
        .route("/api/models/test-batch/{jobId}/resume", post(batch_test::resume_test_batch_job))
        .route("/api/models/test-batch/{jobId}/cancel", post(batch_test::cancel_test_batch_job))
        .route("/api/models/test-batch/{jobId}/stream", get(batch_test::stream_test_batch_job))
        .route("/api/models/working", get(models::get_working))
        .route("/api/models/availability", get(models::get_availability).post(models::availability_action))
        .route("/api/models/test", post(model_test::test_model))
        // Usage, pricing, tags, console logs, CLI tools, TTS voices, OAuth
        .route("/api/usage/stats", get(usage::usage_stats))
        .route("/api/usage/chart", get(compat::usage_chart))
        .route("/api/usage/stream", get(compat::usage_stream))
        .route("/api/usage/history", get(usage::usage_history))
        .route("/api/usage/logs", get(usage::usage_logs))
        .route("/api/usage/request-logs", get(usage::usage_logs))
        .route("/api/usage/providers", get(usage::usage_providers))
        .route("/api/usage/request-details", get(usage::request_details))
        .route("/api/usage/{connectionId}", get(usage_quota::usage_by_connection))
        .route("/api/pricing", get(usage::get_pricing).put(usage::put_pricing))
        .route("/api/tags", get(usage::get_tags).put(usage::put_tags).post(usage::put_tags))
        .route("/api/translator/console-logs", get(compat::console_logs))
        .route("/api/translator/console-logs/stream", get(extra_api::console_logs_stream))
        .route("/api/translator/translate", post(extra_api::translator_translate))
        .route("/api/translator/load", get(sync_and_translator::translator_load))
        .route("/api/translator/save", post(sync_and_translator::translator_save))
        .route("/api/translator/send", get(sync_and_translator::translator_send_status).post(sync_jobs::translator_send))
        .route("/api/cli-tools/all-statuses", get(extra_api::cli_tools_statuses))
        .route("/api/cli-tools/cowork-mcp-registry", get(remaining_native::cowork_mcp_registry))
        .route("/api/cli-tools/cowork-mcp-tools", post(remaining_native::cowork_mcp_tools))
        .route("/api/cli-tools/cowork-settings", get(remaining_native::cowork_settings_get).post(remaining_native::cowork_settings_post).delete(remaining_native::cowork_settings_delete))
        .route("/api/cli-tools/antigravity-mitm", get(remaining_native::antigravity_mitm_get).post(remaining_native::antigravity_mitm_privileged).patch(remaining_native::antigravity_mitm_privileged).delete(remaining_native::antigravity_mitm_privileged))
        .route("/api/cli-tools/antigravity-mitm/alias", get(remaining_native::antigravity_mitm_alias_get).put(remaining_native::antigravity_mitm_alias_put))
        .route("/api/cli-tools/{tool}", get(system_tools::get_cli_settings).post(system_tools::save_cli_settings).put(system_tools::save_cli_settings).delete(system_tools::delete_cli_settings))
        .route("/api/tunnel/status", get(system_tools::tunnel_status_live))
        .route("/api/tunnel/tailscale-check", get(system_tools::tailscale_check))
        .route("/api/tunnel/{action}", post(remaining_native::tunnel_action))
        .route("/api/mcp/{plugin}/sse", get(system_tools::mcp_sse))
        .route("/api/mcp/{plugin}/message", post(system_tools::mcp_message))
        .route("/api/automation/ammail", get(system_tools::ammail_get).post(system_tools::ammail_post))
        .route("/api/automation/ammail/webhook", post(system_tools::ammail_webhook))
        .route("/api/automation/ammail/otps/{id}", get(system_tools::ammail_otp_get).post(system_tools::ammail_otp_post))
        .route("/api/automation/cloudflare-ai", post(cloudflare_and_catalog::cloudflare_ai_setup))
        .route("/api/automation/codebuddy", get(codebuddy::codebuddy_get).post(codebuddy::codebuddy_post))
        .route("/api/automation/codebuddy/debug-vnc", get(codebuddy::debug_vnc_get))
        .route("/api/automation/codebuddy/test-proxy", post(codebuddy::test_proxy_post))
        .route("/api/automation/codebuddy/{id}", get(codebuddy::codebuddy_by_id_get).post(codebuddy::codebuddy_by_id_post).delete(codebuddy::codebuddy_by_id_delete))
        .route("/api/automation/leonardo", get(remaining_native::leonardo_get).put(remaining_native::leonardo_put).post(remaining_native::leonardo_post))
        .route("/api/media-proxy", get(search_and_media::media_proxy).head(search_and_media::media_proxy))
        .route("/api/media-providers/tts/voices", get(search_and_media::tts_voices))
        .route("/api/media-providers/tts/deepgram/voices", get(search_and_media::tts_deepgram_voices))
        .route("/api/media-providers/tts/elevenlabs/voices", get(search_and_media::tts_elevenlabs_voices))
        .route("/api/media-providers/tts/inworld/voices", get(search_and_media::tts_inworld_voices))
        .route("/api/media-providers/tts/minimax/voices", get(search_and_media::tts_minimax_voices))
        .route("/api/oauth/providers", get(oauth::list_oauth_providers))
        .route("/api/oauth/gitlab/pat", post(oauth::gitlab_pat))
        .route("/api/oauth/iflow/cookie", post(oauth::iflow_cookie))
        .route("/api/oauth/codex/import-token", post(oidc_and_oauth::codex_import_token))
        .route("/api/oauth/cursor/import", post(oidc_and_oauth::cursor_import))
        .route("/api/oauth/kiro/import", post(oidc_and_oauth::kiro_import))
        .route("/api/oauth/cursor/auto-import", get(remaining_native::cursor_auto_import))
        .route("/api/oauth/kiro/auto-import", get(remaining_native::kiro_auto_import))
        .route("/api/oauth/kiro/social-authorize", get(remaining_native::kiro_social_authorize))
        .route("/api/oauth/kiro/social-exchange", post(remaining_native::kiro_social_exchange))
        .route("/api/oauth/{provider}/{action}", get(oauth::oauth_get_action).post(oauth::oauth_post_action))
        .route("/api/dashboard/chat/completions", post(compat::dashboard_chat))
        .merge(build_v1_router());

    // CORS matching Node server.ts headers
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::mirror_request())
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::HeaderName::from_static("x-api-key"),
            header::HeaderName::from_static("x-9r-cli-token"),
            header::HeaderName::from_static("x-9r-session"),
            header::HeaderName::from_static("x-connection-id"),
            header::HeaderName::from_static("x-9r-preferred-connection"),
        ]);

    let frontend_dist = state.config.frontend_dist.clone();
    let spa_handler = {
        let state_for_fallback = state.clone();
        let dist = frontend_dist.clone();
        move |req: Request| {
            let st = state_for_fallback.clone();
            let d = dist.clone();
            async move { spa_or_fallback(st, d, req).await }
        }
    };

    api_router
        .fallback(spa_handler)
        .layer(middleware::from_fn_with_state(state.clone(), auth_middleware))
        .layer(CompressionLayer::new())
        .layer(cors)
        .layer(DefaultBodyLimit::max(128 * 1024 * 1024))
        .with_state(state)
}

async fn spa_or_fallback(state: AppState, dist: PathBuf, req: Request) -> Response {
    let path = req.uri().path().to_string();
    if path == "/api"
        || path.starts_with("/api/")
        || path == "/v1"
        || path.starts_with("/v1/")
        || path == "/v1beta"
        || path.starts_with("/v1beta/")
    {
        return fallback::proxy_to_node(State(state), req).await;
    }

    // Serve static SPA assets safely (prevent path traversal)
    let rel = path.trim_start_matches('/');
    if !rel.is_empty() && !rel.contains("..") {
        let candidate = dist.join(rel);
        if let (Ok(canon_dist), Ok(canon_file)) = (dist.canonicalize(), candidate.canonicalize()) {
            if canon_file.starts_with(&canon_dist) && canon_file.is_file() {
                if let Ok(bytes) = tokio::fs::read(&canon_file).await {
                    let mime = guess_mime(&canon_file);
                    let cache = if rel.starts_with("assets/") {
                        "public, max-age=31536000, immutable"
                    } else if rel.ends_with(".woff2") || rel.ends_with(".woff") {
                        "public, max-age=604800"
                    } else {
                        "public, max-age=0, must-revalidate"
                    };
                    let mut resp = Response::new(Body::from(bytes));
                    if let Ok(v) = HeaderValue::from_str(mime) {
                        resp.headers_mut().insert(header::CONTENT_TYPE, v);
                    }
                    resp.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
                    return resp;
                }
            }
        }
    }

    if req.method() == Method::GET || req.method() == Method::HEAD {
        let index_path = dist.join("index.html");
        if let Ok(bytes) = tokio::fs::read(&index_path).await {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=0, must-revalidate"),
            );
            return resp;
        }
    }

    (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response()
}

fn guess_mime(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "md" => "text/markdown; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
