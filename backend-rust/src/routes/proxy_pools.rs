use crate::safety::validate_external_url;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

const VALID_PROXY_TYPES: &[&str] = &["http", "vercel", "cloudflare", "deno"];

#[derive(Deserialize, Default)]
pub struct ListPoolsQuery {
    #[serde(rename = "isActive")]
    is_active: Option<String>,
    #[serde(rename = "includeUsage")]
    include_usage: Option<String>,
}

pub async fn list_pools(State(state): State<AppState>, Query(q): Query<ListPoolsQuery>) -> Response {
    let filter_active = match q.is_active.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let include_usage = q.include_usage.as_deref() == Some("true");

    let pools = match state.db.list_proxy_pools(filter_active).await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to fetch proxy pools" })),
            )
                .into_response();
        }
    };

    if !include_usage {
        return Json(json!({ "proxyPools": pools })).into_response();
    }

    let connections = state.db.list_connections().await.unwrap_or_default();
    let mut usage_map: HashMap<String, usize> = HashMap::new();
    for c in connections {
        if let Some(pid) = c
            .get("providerSpecificData")
            .and_then(|p| p.get("proxyPoolId"))
            .and_then(|v| v.as_str())
        {
            *usage_map.entry(pid.to_string()).or_insert(0) += 1;
        }
    }

    let enriched: Vec<Value> = pools
        .into_iter()
        .map(|mut p| {
            let count = p
                .get("id")
                .and_then(|v| v.as_str())
                .and_then(|id| usage_map.get(id).copied())
                .unwrap_or(0);
            if let Some(m) = p.as_object_mut() {
                m.insert("boundConnectionCount".into(), json!(count));
            }
            p
        })
        .collect();

    Json(json!({ "proxyPools": enriched })).into_response()
}

pub async fn get_pool(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_proxy_pool_by_id(&id).await {
        Ok(Some(pool)) => Json(json!({ "proxyPool": pool })).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Proxy pool not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch proxy pool" })),
        )
            .into_response(),
    }
}

pub async fn create_pool(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let proxy_url = body
        .get("proxyUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Name is required" })),
        )
            .into_response();
    }
    if proxy_url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Proxy URL is required" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_external_url(proxy_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    let pool_type = body
        .get("type")
        .and_then(|v| v.as_str())
        .filter(|t| VALID_PROXY_TYPES.contains(t))
        .unwrap_or("http");
    let now = chrono::Utc::now().to_rfc3339();
    let pool = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "name": name,
        "proxyUrl": proxy_url,
        "noProxy": body.get("noProxy").and_then(|v| v.as_str()).unwrap_or("").trim(),
        "isActive": body.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true),
        "strictProxy": body.get("strictProxy").and_then(|v| v.as_bool()).unwrap_or(false),
        "type": pool_type,
        "testStatus": "unknown",
        "createdAt": now,
        "updatedAt": now,
    });

    if state.db.upsert_proxy_pool(&pool).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to create proxy pool" })),
        )
            .into_response();
    }
    (StatusCode::CREATED, Json(json!({ "proxyPool": pool }))).into_response()
}

pub async fn update_pool(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut existing = match state.db.get_proxy_pool_by_id(&id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Proxy pool not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to read proxy pool" })),
            )
                .into_response();
        }
    };

    if let Some(proxy_url) = body.get("proxyUrl").and_then(|v| v.as_str()) {
        let trimmed = proxy_url.trim();
        if let Err(msg) = validate_external_url(trimmed, state.config.allow_private_upstreams) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
        existing["proxyUrl"] = Value::String(trimmed.to_string());
    }
    for k in ["name", "noProxy", "testStatus"] {
        if let Some(v) = body.get(k) {
            existing[k] = v.clone();
        }
    }
    for k in ["isActive", "strictProxy"] {
        if let Some(b) = body.get(k).and_then(|v| v.as_bool()) {
            existing[k] = Value::Bool(b);
        }
    }
    if let Some(t) = body
        .get("type")
        .and_then(|v| v.as_str())
        .filter(|t| VALID_PROXY_TYPES.contains(t))
    {
        existing["type"] = Value::String(t.to_string());
    }
    existing["updatedAt"] = Value::String(chrono::Utc::now().to_rfc3339());

    if state.db.upsert_proxy_pool(&existing).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update proxy pool" })),
        )
            .into_response();
    }
    Json(json!({ "proxyPool": existing })).into_response()
}

pub async fn delete_pool(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_proxy_pool(&id).await {
        Ok(true) => Json(json!({ "success": true })).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Proxy pool not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to delete proxy pool" })),
        )
            .into_response(),
    }
}
