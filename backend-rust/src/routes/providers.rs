use crate::registry::is_custom_node_provider;
use crate::safety::{sanitize_connection_json, validate_external_url};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn serialize_safe_connections(connections: Vec<Value>, nodes: &[Value]) -> Vec<Value> {
    let mut node_names: HashMap<String, String> = HashMap::new();
    for n in nodes {
        if let (Some(id), Some(name)) = (
            n.get("id").and_then(|v| v.as_str()),
            n.get("name").and_then(|v| v.as_str()),
        ) {
            node_names.insert(id.to_string(), name.to_string());
        }
    }

    connections
        .into_iter()
        .map(|c| {
            let mut safe = sanitize_connection_json(c);
            let prov = safe
                .get("provider")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if is_custom_node_provider(&prov) {
                let node_name = node_names.get(&prov).cloned().or_else(|| {
                    safe.get("providerSpecificData")
                        .and_then(|p| p.get("nodeName"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                });
                if let Some(m) = safe.as_object_mut() {
                    let display = node_name.clone().unwrap_or_else(|| prov.clone());
                    m.insert("providerName".into(), Value::String(display.clone()));
                    let missing_name = m
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.is_empty())
                        .unwrap_or(true);
                    if missing_name {
                        m.insert("name".into(), Value::String(display));
                    }
                }
            }
            safe
        })
        .collect()
}

pub async fn list_connections(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "providers:connections", "providers", ttl, || async move {
            let (conn_res, nodes_res) =
                tokio::join!(db.list_connections(), db.list_provider_nodes());
            let connections =
                conn_res.map_err(|e| format!("Failed to fetch providers: {e}"))?;
            let nodes =
                nodes_res.map_err(|e| format!("Failed to fetch provider nodes: {e}"))?;
            let safe_nodes: Vec<Value> =
                nodes.into_iter().map(sanitize_connection_json).collect();
            let safe = serialize_safe_connections(connections, &safe_nodes);
            Ok(json!({ "connections": safe }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/providers failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to fetch providers" })),
            )
                .into_response()
        }
    }
}

pub async fn get_connection(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_connection_by_id(&id).await {
        Ok(Some(conn)) => Json(sanitize_connection_json(conn)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Connection not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Failed to fetch connection" })),
        )
            .into_response(),
    }
}

pub async fn create_connection(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let raw_provider = body
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if raw_provider.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid provider" })),
        )
            .into_response();
    }
    let provider = state.registry.normalize_id(raw_provider);
    let is_custom = is_custom_node_provider(&provider);
    let meta = state.registry.get(&provider);

    if meta.is_none() && !is_custom {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid provider" })),
        )
            .into_response();
    }

    let api_key = body
        .get("apiKey")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let cookie = body
        .get("cookie")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if api_key.is_empty() && cookie.is_empty() && provider != "ollama-local" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "API Key is required" })),
        )
            .into_response();
    }
    if let Some(base_url) = body
        .get("providerSpecificData")
        .and_then(|p| p.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        if let Err(msg) = validate_external_url(base_url, state.config.allow_private_upstreams) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    }

    let now = chrono::Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();
    let default_name = meta
        .map(|m| m.name.clone())
        .unwrap_or_else(|| provider.clone());
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or(default_name);

    let auth_type = if !cookie.is_empty() {
        "cookie"
    } else {
        body.get("authType")
            .and_then(|v| v.as_str())
            .unwrap_or("apikey")
    };

    let mut conn = body.clone();
    if let Some(m) = conn.as_object_mut() {
        m.insert("id".into(), Value::String(id.clone()));
        m.insert("provider".into(), Value::String(provider.clone()));
        m.insert("authType".into(), Value::String(auth_type.to_string()));
        m.insert("name".into(), Value::String(name));
        m.entry("isActive".to_string())
            .or_insert(Value::Bool(true));
        m.entry("testStatus".to_string())
            .or_insert(Value::String("unknown".into()));
        m.insert("createdAt".into(), Value::String(now.clone()));
        m.insert("updatedAt".into(), Value::String(now));
    }

    if state.db.upsert_connection(&conn).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to create provider connection" })),
        )
            .into_response();
    }

    state
        .notify_connection_change("created", Some(&id), Some(&provider))
        .await;

    (
        StatusCode::CREATED,
        Json(sanitize_connection_json(conn)),
    )
        .into_response()
}

pub async fn update_connection(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut existing = match state.db.get_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Connection not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to update connection" })),
            )
                .into_response();
        }
    };

    if let Some(base_url) = body
        .get("providerSpecificData")
        .and_then(|p| p.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        if let Err(msg) = validate_external_url(base_url, state.config.allow_private_upstreams) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    }

    if let (Some(dest), Some(src)) = (existing.as_object_mut(), body.as_object()) {
        for (k, v) in src {
            if k == "id" || k == "createdAt" {
                continue;
            }
            if (k == "apiKey" || k == "cookie" || k == "accessToken" || k == "refreshToken")
                && v.as_str().map(|s| s.trim().is_empty()).unwrap_or(true)
            {
                continue;
            }
            dest.insert(k.clone(), v.clone());
        }
        dest.insert(
            "updatedAt".into(),
            Value::String(chrono::Utc::now().to_rfc3339()),
        );
    }

    if state.db.upsert_connection(&existing).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update connection" })),
        )
            .into_response();
    }

    let prov = existing
        .get("provider")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    state
        .notify_connection_change("updated", Some(&id), prov.as_deref())
        .await;

    Json(sanitize_connection_json(existing)).into_response()
}

pub async fn delete_connection(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_connection(&id).await {
        Ok(true) => {
            state
                .notify_connection_change("deleted", Some(&id), None)
                .await;
            Json(json!({ "success": true })).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Connection not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Failed to delete connection" })),
        )
            .into_response(),
    }
}

pub async fn providers_health(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.health_ttl;
    match state
        .cache
        .get_or_load(&state.db, "providers:health", "providers", ttl, || async move {
            let connections = db
                .list_connections()
                .await
                .map_err(|e| format!("Failed to fetch providers health: {e}"))?;
            let mut by_provider: HashMap<String, (usize, usize, usize)> = HashMap::new();
            for c in connections {
                let p = c
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let entry = by_provider.entry(p).or_insert((0, 0, 0));
                entry.0 += 1;
                let active = c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true);
                let status = c.get("testStatus").and_then(|v| v.as_str()).unwrap_or("unknown");
                if active && (status == "active" || status == "success") {
                    entry.1 += 1;
                } else if status == "error" || status == "expired" || status == "unavailable" {
                    entry.2 += 1;
                }
            }

            let providers: Vec<Value> = by_provider
                .into_iter()
                .map(|(provider, (total, ok, err))| {
                    let health = if ok > 0 && err == 0 {
                        "ok"
                    } else if ok > 0 && err > 0 {
                        "warning"
                    } else if err > 0 {
                        "error"
                    } else {
                        "unknown"
                    };
                    json!({
                        "provider": provider,
                        "health": health,
                        "totalConnections": total,
                        "activeConnections": ok,
                        "errorConnections": err,
                    })
                })
                .collect();

            Ok(json!({ "providers": providers }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/providers/health failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to fetch provider health" })),
            )
                .into_response()
        }
    }
}

// ─── Custom Provider Nodes ─────────────────────────────────────────────────

pub async fn list_nodes(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "providers:nodes", "providers", ttl, || async move {
            let nodes = db
                .list_provider_nodes()
                .await
                .map_err(|e| format!("Failed to fetch provider nodes: {e}"))?;
            let safe_nodes: Vec<Value> = nodes.into_iter().map(sanitize_connection_json).collect();
            Ok(json!({ "nodes": safe_nodes }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/provider-nodes failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to fetch provider nodes" })),
            )
                .into_response()
        }
    }
}

pub async fn create_node(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let base_url = body
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let node_type = body
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("openai-compatible");
    let api_type = body
        .get("apiType")
        .and_then(|v| v.as_str())
        .unwrap_or("chat");

    if name.is_empty() || base_url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name and baseUrl are required" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_external_url(base_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    let id = format!(
        "{}-{}-{}",
        node_type,
        api_type,
        uuid::Uuid::new_v4()
    );
    let now = chrono::Utc::now().to_rfc3339();
    let mut node = body.clone();
    if let Some(m) = node.as_object_mut() {
        m.insert("id".into(), Value::String(id.clone()));
        m.insert("type".into(), Value::String(node_type.to_string()));
        m.insert("name".into(), Value::String(name.to_string()));
        m.insert("baseUrl".into(), Value::String(base_url.to_string()));
        m.insert("createdAt".into(), Value::String(now.clone()));
        m.insert("updatedAt".into(), Value::String(now));
    }

    if state.db.upsert_provider_node(&node).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to create provider node" })),
        )
            .into_response();
    }

    state
        .notify_connection_change("node-created", Some(&id), Some(&id))
        .await;

    (
        StatusCode::CREATED,
        Json(json!({ "node": sanitize_connection_json(node) })),
    )
        .into_response()
}

pub async fn get_node(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_provider_node_by_id(&id).await {
        Ok(Some(n)) => Json(json!({ "node": sanitize_connection_json(n) })).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Provider node not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Failed to fetch provider node" })),
        )
            .into_response(),
    }
}

pub async fn update_node(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut existing = match state.db.get_provider_node_by_id(&id).await {
        Ok(Some(n)) => n,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Provider node not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to update provider node" })),
            )
                .into_response();
        }
    };

    if let Some(url) = body.get("baseUrl").and_then(|v| v.as_str()) {
        if let Err(msg) = validate_external_url(url, state.config.allow_private_upstreams) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    }

    if let (Some(dest), Some(src)) = (existing.as_object_mut(), body.as_object()) {
        for (k, v) in src {
            if k == "id" || k == "createdAt" {
                continue;
            }
            dest.insert(k.clone(), v.clone());
        }
        dest.insert(
            "updatedAt".into(),
            Value::String(chrono::Utc::now().to_rfc3339()),
        );
    }

    if state.db.upsert_provider_node(&existing).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update provider node" })),
        )
            .into_response();
    }

    state
        .notify_connection_change("node-updated", Some(&id), Some(&id))
        .await;

    Json(json!({ "node": sanitize_connection_json(existing) })).into_response()
}

pub async fn delete_node(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_provider_node(&id).await {
        Ok(true) => {
            state
                .notify_connection_change("node-deleted", Some(&id), Some(&id))
                .await;
            Json(json!({ "success": true })).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Provider node not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Failed to delete provider node" })),
        )
            .into_response(),
    }
}
