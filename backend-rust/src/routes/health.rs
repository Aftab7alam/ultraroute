use crate::state::AppState;
use axum::extract::State;
use axum::Json;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const DIAGNOSTICS_TIMEOUT_MS: u64 = 2000;
const DIAGNOSTICS_CACHE_TTL: Duration = Duration::from_secs(15);

pub async fn health(State(state): State<AppState>) -> Json<Value> {
    let cached = {
        let guard = state.diag_cache.read().await;
        guard
            .as_ref()
            .filter(|(at, _)| at.elapsed() < DIAGNOSTICS_CACHE_TTL)
            .map(|(_, v)| v.clone())
    };

    let database: Value = if let Some(diag) = cached {
        serde_json::to_value(diag).unwrap_or_else(|_| json!({ "status": "unavailable" }))
    } else {
        let db = state.db.clone();
        match tokio::time::timeout(Duration::from_millis(DIAGNOSTICS_TIMEOUT_MS), db.diagnostics())
            .await
        {
            Ok(diag) => {
                let val = serde_json::to_value(&diag)
                    .unwrap_or_else(|_| json!({ "status": "unavailable" }));
                let mut guard = state.diag_cache.write().await;
                *guard = Some((Instant::now(), diag));
                val
            }
            Err(_) => json!({ "status": "initializing" }),
        }
    };

    Json(json!({
        "status": "ok",
        "version": state.config.version,
        "runtime": "rust",
        "ts": chrono::Utc::now().timestamp_millis(),
        "database": database,
    }))
}

pub async fn version(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "version": state.config.version,
        "currentVersion": state.config.version,
        "runtime": "rust",
    }))
}

pub async fn locale() -> Json<Value> {
    Json(json!({ "locale": "en" }))
}

pub async fn init(State(state): State<AppState>) -> Json<Value> {
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let require_login = settings
        .get("requireLogin")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Json(json!({
        "ok": true,
        "initialized": true,
        "version": state.config.version,
        "requireLogin": require_login,
    }))
}

pub async fn database_status(State(state): State<AppState>) -> Json<Value> {
    let diag = state.db.diagnostics().await;
    let val = serde_json::to_value(diag).unwrap_or_else(|_| json!({ "status": "unavailable" }));
    Json(val)
}

pub async fn benchmark_metrics(State(state): State<AppState>) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let enabled = std::env::var("ENABLE_BENCHMARK_METRICS")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    if !enabled {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response();
    }
    let cache = state.cache.stats_snapshot().await;
    let db = state.db.metrics_snapshot();
    Json(json!({
        "db": db,
        "cache": cache,
    }))
    .into_response()
}
