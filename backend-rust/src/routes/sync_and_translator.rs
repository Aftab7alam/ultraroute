use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

const ALLOWED_TRANSLATOR_FILES: &[&str] = &[
    "1_req_client.json",
    "2_req_source.json",
    "3_req_openai.json",
    "4_req_target.json",
    "5_res_provider.txt",
    "6_res_openai.txt",
    "7_res_client.txt",
    "7_res_client.json",
];

fn resolve_storage_alias(state: &AppState, provider_id: &str, override_alias: Option<&str>) -> String {
    if let Some(ov) = override_alias.map(str::trim).filter(|s| !s.is_empty() && s.len() <= 120) {
        return ov.to_string();
    }
    if crate::registry::is_custom_node_provider(provider_id) {
        return provider_id.to_string();
    }
    state.registry.normalize_id(provider_id)
}

/// GET /api/providers/{id}/sync-models — Sync settings + synced catalog summary.
pub async fn get_sync_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let storage_alias = resolve_storage_alias(&state, &id, q.get("storageAlias").map(|s| s.as_str()));
    let settings = state
        .db
        .kv_get("modelSyncSettings", &id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "autoFetch": false, "autoSync": false, "includeUntested": false }));

    let prefix = format!("{storage_alias}|");
    let all_synced = state.db.kv_get_all("syncedModels").await.unwrap_or_default();
    let mut entries: Vec<Value> = Vec::new();
    for (k, v) in all_synced {
        if k == storage_alias {
            match v {
                Value::Array(arr) => entries.extend(arr),
                Value::Object(map) => entries.extend(map.into_values()),
                _ => {}
            }
        } else if k.starts_with(&prefix) {
            entries.push(v);
        }
    }
    let stale_count = entries
        .iter()
        .filter(|v| v.get("stale").and_then(|b| b.as_bool()).unwrap_or(false))
        .count();

    let mut payload = json!({
        "providerId": id,
        "storageAlias": storage_alias,
        "settings": settings,
        "syncedCount": entries.len(),
        "staleCount": stale_count,
    });
    if q.get("include").map(|s| s.as_str()) == Some("catalog") {
        payload["catalog"] = Value::Array(entries.into_iter().take(2000).collect());
    }
    Json(payload).into_response()
}

/// PUT /api/providers/{id}/sync-models — Update sync settings (strict boolean checks).
pub async fn put_sync_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut settings = state
        .db
        .kv_get("modelSyncSettings", &id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "autoFetch": false, "autoSync": false, "includeUntested": false }));

    for key in ["autoFetch", "autoSync", "includeUntested"] {
        if let Some(v) = body.get(key) {
            let Some(b) = v.as_bool() else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("{key} must be a boolean") })),
                )
                    .into_response();
            };
            settings[key] = Value::Bool(b);
        }
    }

    if state.db.kv_set("modelSyncSettings", &id, &settings).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update sync settings" })),
        )
            .into_response();
    }
    Json(json!({ "providerId": id, "settings": settings })).into_response()
}

/// DELETE /api/providers/{id}/sync-models — Clear synced catalog while preserving manual models.
pub async fn delete_sync_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let storage_alias = resolve_storage_alias(&state, &id, q.get("storageAlias").map(|s| s.as_str()));
    let prefix = format!("{storage_alias}|");
    let all_synced = state.db.kv_get_all("syncedModels").await.unwrap_or_default();
    let mut removed = 0usize;

    for (k, v) in all_synced {
        if k == storage_alias {
            let (rm, remaining) = match v {
                Value::Array(arr) => {
                    let total = arr.len();
                    let kept: Vec<Value> = arr
                        .into_iter()
                        .filter(|item| item.get("manual").and_then(|b| b.as_bool()).unwrap_or(false))
                        .collect();
                    (total - kept.len(), Value::Array(kept))
                }
                Value::Object(map) => {
                    let total = map.len();
                    let kept: serde_json::Map<String, Value> = map
                        .into_iter()
                        .filter(|(_, item)| item.get("manual").and_then(|b| b.as_bool()).unwrap_or(false))
                        .collect();
                    (total - kept.len(), Value::Object(kept))
                }
                _ => (0, Value::Array(Vec::new())),
            };
            removed += rm;
            let _ = state.db.kv_set("syncedModels", &storage_alias, &remaining).await;
        } else if k.starts_with(&prefix) {
            let is_manual = v.get("manual").and_then(|b| b.as_bool()).unwrap_or(false);
            if !is_manual {
                let _ = state.db.kv_delete("syncedModels", &k).await;
                removed += 1;
            }
        }
    }
    if removed > 0 {
        state.invalidate_domains(&["models", "v1_models"]).await;
    }
    Json(json!({ "providerId": id, "storageAlias": storage_alias, "removed": removed })).into_response()
}


fn translator_logs_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("logs")
        .join("translator")
}

/// GET /api/translator/load?file=... — Read allowlisted translator artifact safely.
pub async fn translator_load(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(file) = q.get("file").map(|s| s.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "File parameter required" })),
        )
            .into_response();
    };
    if !ALLOWED_TRANSLATOR_FILES.contains(&file) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "Invalid file name" })),
        )
            .into_response();
    }
    let path = translator_logs_dir().join(file);
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => Json(json!({ "success": true, "content": content })).into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "File not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": "Failed to read file" })),
        )
            .into_response(),
    }
}

/// POST /api/translator/save — Write allowlisted translator artifact safely (no path traversal).
pub async fn translator_save(Json(body): Json<Value>) -> Response {
    let Some(file) = body.get("file").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "File and content required" })),
        )
            .into_response();
    };
    let Some(content) = body.get("content").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "File and content required" })),
        )
            .into_response();
    };
    if !ALLOWED_TRANSLATOR_FILES.contains(&file) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "Invalid file name" })),
        )
            .into_response();
    }
    let dir = translator_logs_dir();
    if tokio::fs::create_dir_all(&dir).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": "Failed to create directory" })),
        )
            .into_response();
    }
    match tokio::fs::write(dir.join(file), content).await {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": "Failed to save file" })),
        )
            .into_response(),
    }
}

/// GET /api/translator/send — Native Rust replay endpoint is live.
pub async fn translator_send_status() -> Response {
    Json(json!({
        "nativeInRust": true,
        "requiresNodeFallback": false,
        "note": "Native Rust translator replay is enabled via POST /api/translator/send."
    }))
    .into_response()
}
