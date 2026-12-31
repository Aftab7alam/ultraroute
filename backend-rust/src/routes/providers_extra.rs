use crate::registry::is_custom_node_provider;
use crate::safety::{redact_secrets, sanitize_connection_json, validate_external_url};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn normalize_models_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    for tail in ["/chat/completions", "/messages", "/responses", "/embeddings", "/chatbot"] {
        if let Some(root) = trimmed.strip_suffix(tail) {
            return format!("{root}/models");
        }
    }
    if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/models")
    }
}

fn mask_name(name: &str) -> String {
    if name.len() <= 16 {
        return name.to_string();
    }
    let long_token = name
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|seg| seg.len() >= 32);
    if long_token {
        format!("{}***", &name[..8])
    } else {
        name.to_string()
    }
}

/// GET /api/providers/events — live SSE connection status & revision stream.
pub async fn events_stream(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let initial_rev = state.conn_events_rev.load(Ordering::Relaxed);
    let initial = stream::once(async move {
        Ok::<Event, Infallible>(
            Event::default()
                .event("revision")
                .data(json!({ "revision": initial_rev }).to_string()),
        )
    });

    let rx = state.conn_events_tx.subscribe();
    let live = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let rev = ev.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
                    let event = Event::default().id(rev.to_string()).data(ev.to_string());
                    return Some((Ok::<Event, Infallible>(event), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    let state_tick = state.clone();
    let tick = stream::unfold(tokio::time::interval(Duration::from_secs(10)), move |mut interval| {
        let st = state_tick.clone();
        async move {
            interval.tick().await;
            let rev = st.conn_events_rev.load(Ordering::Relaxed);
            let event = Event::default()
                .event("revision")
                .data(json!({ "revision": rev }).to_string());
            Some((Ok::<Event, Infallible>(event), interval))
        }
    });

    let merged = initial.chain(futures_util::stream::select(live, tick));
    Sse::new(merged).keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping"))
}

#[derive(Deserialize, Default)]
pub struct ClientQuery {
    provider: Option<String>,
    #[serde(rename = "accountStatus")]
    account_status: Option<String>,
    sort: Option<String>,
    page: Option<usize>,
    #[serde(rename = "pageSize")]
    page_size: Option<usize>,
}

/// GET /api/providers/client — paginated, sanitized provider connections for UI views.
pub async fn list_client(State(state): State<AppState>, Query(q): Query<ClientQuery>) -> Response {
    let all = match state.db.list_connections().await {
        Ok(c) => c,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to fetch providers" })),
            )
                .into_response();
        }
    };

    let mut provider_set: Vec<String> = all
        .iter()
        .filter_map(|c| c.get("provider").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    provider_set.sort();

    let prov_filter = q.provider.as_deref().unwrap_or("all");
    let status_filter = q.account_status.as_deref().unwrap_or("all");
    let page_size = q.page_size.unwrap_or(20).clamp(1, 500);
    let page = q.page.unwrap_or(1).max(1);

    let mut filtered: Vec<Value> = all
        .into_iter()
        .filter(|c| {
            prov_filter == "all" || c.get("provider").and_then(|v| v.as_str()) == Some(prov_filter)
        })
        .filter(|c| {
            let active = c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true);
            match status_filter {
                "active" => active,
                "inactive" => !active,
                _ => true,
            }
        })
        .map(|c| {
            let mut safe = sanitize_connection_json(c);
            if let Some(name) = safe.get("name").and_then(|v| v.as_str()).map(mask_name) {
                safe["name"] = Value::String(name);
            }
            safe
        })
        .collect();

    let sort = q.sort.as_deref().unwrap_or("priority");
    if sort == "provider" {
        filtered.sort_by(|a, b| {
            let pa = a.get("provider").and_then(|v| v.as_str()).unwrap_or("");
            let pb = b.get("provider").and_then(|v| v.as_str()).unwrap_or("");
            pa.cmp(pb)
        });
    } else {
        filtered.sort_by(|a, b| {
            let pa = a.get("priority").and_then(|v| v.as_i64()).unwrap_or(i64::MAX);
            let pb = b.get("priority").and_then(|v| v.as_i64()).unwrap_or(i64::MAX);
            pa.cmp(&pb)
        });
    }

    let total = filtered.len();
    let total_pages = (total.max(1) + page_size - 1) / page_size;
    let current_page = page.min(total_pages);
    let start = (current_page - 1) * page_size;
    let page_items: Vec<Value> = filtered.into_iter().skip(start).take(page_size).collect();

    Json(json!({
        "connections": page_items,
        "providerOptions": provider_set,
        "pagination": {
            "page": current_page,
            "pageSize": page_size,
            "total": total,
            "totalPages": total_pages,
        },
        "totals": {
            "eligibleConnections": total,
            "providerFilteredConnections": total,
        }
    }))
    .into_response()
}

/// POST /api/providers/bulk — create many API-key connections in one request (never echoes keys).
pub async fn bulk_create(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let raw_provider = body
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let entries = body
        .get("connections")
        .or_else(|| body.get("entries"))
        .and_then(|v| v.as_array());
    let Some(entries) = entries.filter(|a| !a.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "connections[] is required" })),
        )
            .into_response();
    };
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

    let existing = state.db.list_connections().await.unwrap_or_default();
    let mut existing_keys: HashSet<String> = existing
        .iter()
        .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some(&provider))
        .filter_map(|c| c.get("apiKey").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();

    let default_prefix = meta.map(|m| m.name.as_str()).unwrap_or("Key");
    let mut created = Vec::new();
    let mut skipped = 0usize;
    let mut failed = Vec::new();

    for (idx, entry) in entries.iter().enumerate() {
        let key = entry
            .get("apiKey")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        if key.is_empty() {
            skipped += 1;
            continue;
        }
        if !existing_keys.insert(key.to_string()) {
            skipped += 1;
            continue;
        }
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{default_prefix} #{}", idx + 1));
        let priority = entry.get("priority").and_then(|v| v.as_i64()).unwrap_or((idx + 1) as i64);
        let now = chrono::Utc::now().to_rfc3339();
        let conn = json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "provider": provider,
            "authType": "apikey",
            "name": name,
            "apiKey": key,
            "priority": priority,
            "isActive": entry.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true),
            "testStatus": "unknown",
            "providerSpecificData": body.get("providerSpecificData").cloned().unwrap_or_else(|| json!({})),
            "createdAt": now,
            "updatedAt": now,
        });
        match state.db.upsert_connection(&conn).await {
            Ok(_) => {
                created.push(json!({
                    "id": conn["id"],
                    "name": conn["name"],
                    "priority": conn["priority"],
                }));
            }
            Err(_) => {
                failed.push(json!({ "index": idx, "name": name, "error": "Failed to save connection" }));
            }
        }
    }

    if !created.is_empty() {
        state.notify_connection_change("bulk-created", None, Some(&provider)).await;
    }
    let status = if !created.is_empty() {
        StatusCode::CREATED
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(json!({
            "provider": provider,
            "added": created.len(),
            "skipped": skipped,
            "connections": created,
            "failed": failed,
        })),
    )
        .into_response()
}

/// POST /api/provider-nodes/validate — SSRF-guarded custom node baseUrl validation.
pub async fn validate_node(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let base_url = body
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if base_url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "valid": false, "error": "baseUrl is required" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_external_url(base_url, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "valid": false, "error": msg })),
        )
            .into_response();
    }
    let api_key = body.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").trim();
    let models_url = normalize_models_url(base_url);
    let mut req = state.http_client.get(&models_url).timeout(Duration::from_secs(10));
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                return Json(json!({ "valid": false, "error": "Invalid API key" })).into_response();
            }
            if (200..300).contains(&status) {
                let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                let count = data
                    .get("data")
                    .and_then(|d| d.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                return Json(json!({ "valid": true, "error": null, "modelCount": count }))
                    .into_response();
            }
            Json(json!({ "valid": false, "error": format!("Upstream returned HTTP {status}") }))
                .into_response()
        }
        Err(e) => Json(json!({ "valid": false, "error": redact_secrets(&e.to_string()) }))
            .into_response(),
    }
}

/// POST /api/providers/validate — validates an API key against provider `/models` or registry baseUrl.
pub async fn validate_provider(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let raw_provider = body
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let api_key = body
        .get("apiKey")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let provider = state.registry.normalize_id(raw_provider);
    if provider.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "valid": false, "error": "Provider and API key required" })),
        )
            .into_response();
    }

    let is_custom = is_custom_node_provider(&provider);
    let base_url = if is_custom {
        let nodes = state.db.list_provider_nodes().await.unwrap_or_default();
        nodes
            .into_iter()
            .find(|n| n.get("id").and_then(|v| v.as_str()) == Some(&provider))
            .and_then(|n| n.get("baseUrl").and_then(|v| v.as_str()).map(|s| s.to_string()))
    } else {
        state
            .registry
            .get(&provider)
            .and_then(|m| m.models_url.clone().or_else(|| m.base_url.clone()))
    };

    let Some(base) = base_url else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "valid": false, "error": "Provider validation not supported" })),
        )
            .into_response();
    };
    if let Err(msg) = validate_external_url(&base, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "valid": false, "error": msg })),
        )
            .into_response();
    }

    let models_url = normalize_models_url(&base);
    let mut req = state.http_client.get(&models_url).timeout(Duration::from_secs(10));
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                return Json(json!({ "valid": false, "error": "Invalid API key", "keyVerified": false })).into_response();
            }
            if status == 402 {
                return Json(json!({ "valid": false, "error": "Billing or credits required" })).into_response();
            }
            if status == 429 {
                return Json(json!({ "valid": false, "error": "Rate limited by provider" })).into_response();
            }
            if (200..300).contains(&status) {
                return Json(json!({ "valid": true, "error": null, "keyVerified": !api_key.is_empty() })).into_response();
            }
            Json(json!({ "valid": false, "error": format!("Provider returned HTTP {status}") }))
                .into_response()
        }
        Err(e) => Json(json!({ "valid": false, "error": redact_secrets(&e.to_string()) }))
            .into_response(),
    }
}

/// GET /api/providers/{id}/models — live discovery of models for a saved connection.
pub async fn connection_models(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let conn = match state.db.get_connection_by_id(&id).await {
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
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Database error" })),
            )
                .into_response();
        }
    };

    let provider = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    let api_key = conn.get("apiKey").and_then(|v| v.as_str()).unwrap_or("");
    let base_url = if is_custom_node_provider(provider) {
        conn.get("providerSpecificData")
            .and_then(|p| p.get("baseUrl"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or({
                None
            })
    } else {
        state
            .registry
            .get(provider)
            .and_then(|m| m.models_url.clone().or_else(|| m.base_url.clone()))
    };
    let base = match base_url {
        Some(b) => b,
        None => {
            let nodes = state.db.list_provider_nodes().await.unwrap_or_default();
            match nodes
                .into_iter()
                .find(|n| n.get("id").and_then(|v| v.as_str()) == Some(provider))
                .and_then(|n| n.get("baseUrl").and_then(|v| v.as_str()).map(|s| s.to_string()))
            {
                Some(b) => b,
                None => return Json(json!({ "models": [] })).into_response(),
            }
        }
    };

    if let Err(msg) = validate_external_url(&base, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    let url = normalize_models_url(&base);
    let mut req = state.http_client.get(&url).timeout(Duration::from_secs(12));
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            let items: Vec<Value> = body
                .get("data")
                .or_else(|| body.get("models"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            Json(json!({ "models": items, "provider": provider, "connectionId": id })).into_response()
        }
        Ok(resp) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("Upstream returned HTTP {}", resp.status().as_u16()), "models": [] })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": redact_secrets(&e.to_string()), "models": [] })),
        )
            .into_response(),
    }
}

pub(crate) fn classify_connection_diagnosis(
    status_code: Option<u16>,
    err_msg: Option<&str>,
    is_timeout: bool,
    is_connect: bool,
    is_config_err: bool,
) -> Option<Value> {
    if status_code.map(|c| (200..300).contains(&c)).unwrap_or(false) && err_msg.is_none() {
        return None;
    }
    let msg = err_msg.unwrap_or("Connection test failed");
    let (dtype, source) = if is_config_err {
        ("config_error", "local")
    } else if is_timeout {
        ("timeout", "local")
    } else if is_connect {
        ("network_error", "local")
    } else if matches!(status_code, Some(401) | Some(403)) {
        ("auth_error", "upstream")
    } else if status_code == Some(402) {
        ("billing_quota", "upstream")
    } else if status_code == Some(429) {
        ("rate_limited", "upstream")
    } else if status_code.is_some() {
        ("upstream_error", "upstream")
    } else {
        ("network_error", "local")
    };
    Some(json!({
        "type": dtype,
        "source": source,
        "code": status_code,
        "message": msg,
    }))
}

pub(crate) async fn test_connection_inner(state: &AppState, id: &str) -> (StatusCode, Value) {
    let mut conn = match state.db.get_connection_by_id(id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (StatusCode::NOT_FOUND, json!({ "error": "Connection not found" }));
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Database error" }),
            );
        }
    };

    let provider = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let conn_name = conn
        .get("name")
        .or_else(|| conn.get("email"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&provider)
        .to_string();
    let auth_type = conn
        .get("authType")
        .and_then(|v| v.as_str())
        .unwrap_or("apikey")
        .to_string();
    let api_key = conn.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let nodes = state.db.list_provider_nodes().await.unwrap_or_default();
    let base_opt = if is_custom_node_provider(&provider) {
        conn.get("providerSpecificData")
            .and_then(|p| p.get("baseUrl"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                nodes
                    .into_iter()
                    .find(|n| n.get("id").and_then(|v| v.as_str()) == Some(&provider))
                    .and_then(|n| n.get("baseUrl").and_then(|v| v.as_str()).map(|s| s.to_string()))
            })
    } else {
        state
            .registry
            .get(&provider)
            .and_then(|m| m.models_url.clone().or_else(|| m.base_url.clone()))
    };

    let tested_at = chrono::Utc::now().to_rfc3339();
    let Some(base) = base_opt else {
        let diag = classify_connection_diagnosis(None, Some("No endpoint configured for provider"), false, false, true);
        return (
            StatusCode::OK,
            json!({
                "ok": false,
                "valid": false,
                "provider": provider,
                "connectionId": id,
                "connectionName": conn_name,
                "authType": auth_type,
                "latencyMs": 0,
                "statusCode": Value::Null,
                "error": "No endpoint configured for provider",
                "diagnosis": diag,
                "testedAt": tested_at,
            }),
        );
    };
    if let Err(msg) = validate_external_url(&base, state.config.allow_private_upstreams) {
        let diag = classify_connection_diagnosis(None, Some(&msg), false, false, true);
        return (
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "valid": false,
                "provider": provider,
                "connectionId": id,
                "connectionName": conn_name,
                "authType": auth_type,
                "latencyMs": 0,
                "statusCode": Value::Null,
                "error": msg,
                "diagnosis": diag,
                "testedAt": tested_at,
            }),
        );
    }

    let url = normalize_models_url(&base);
    let mut req = state.http_client.get(&url).timeout(Duration::from_secs(10));
    if !api_key.is_empty() {
        req = req.bearer_auth(&api_key);
    }
    let started = std::time::Instant::now();
    let (ok, status_code, err_msg, is_timeout, is_connect) = match req.send().await {
        Ok(r) if r.status().is_success() => {
            (true, Some(r.status().as_u16()), None, false, false)
        }
        Ok(r) => {
            let code = r.status().as_u16();
            let msg = match code {
                401 | 403 => "Invalid API key or unauthorized session".to_string(),
                402 => "Billing or credit limit reached".to_string(),
                429 => "Rate limit or quota exceeded".to_string(),
                _ => format!("HTTP {code}"),
            };
            (false, Some(code), Some(msg), false, false)
        }
        Err(e) => (
            false,
            None,
            Some(redact_secrets(&e.to_string())),
            e.is_timeout(),
            e.is_connect(),
        ),
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    let diagnosis = classify_connection_diagnosis(
        status_code,
        err_msg.as_deref(),
        is_timeout,
        is_connect,
        false,
    );

    conn["testStatus"] = Value::String(if ok { "active" } else { "error" }.into());
    conn["lastError"] = err_msg.clone().map(Value::String).unwrap_or(Value::Null);
    conn["lastErrorAt"] = if ok {
        Value::Null
    } else {
        Value::String(tested_at.clone())
    };
    conn["updatedAt"] = Value::String(tested_at.clone());
    let _ = state.db.upsert_connection(&conn).await;
    state
        .notify_connection_change("tested", Some(id), Some(&provider))
        .await;

    (
        StatusCode::OK,
        json!({
            "ok": ok,
            "valid": ok,
            "provider": provider,
            "connectionId": id,
            "connectionName": conn_name,
            "authType": auth_type,
            "latencyMs": latency_ms,
            "statusCode": status_code,
            "error": err_msg,
            "diagnosis": diagnosis,
            "testedAt": tested_at,
        }),
    )
}

/// POST /api/providers/{id}/test — tests a saved connection and persists its status.
pub async fn test_connection(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let (status, payload) = test_connection_inner(&state, &id).await;
    (status, Json(payload)).into_response()
}

/// GET /api/providers/suggested-models
pub async fn suggested_models() -> Response {
    Json(json!({ "models": [] })).into_response()
}

/// GET /api/providers/kilo/free-models
pub async fn kilo_free_models(State(state): State<AppState>) -> Response {
    match state
        .http_client
        .get("https://api.kilo.ai/api/gateway/models")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            Json(body).into_response()
        }
        _ => Json(json!({ "data": [] })).into_response(),
    }
}

/// GET /api/providers/weavy/pool — returns Weavy pool stats & account metadata matching Node's pool route.
pub async fn weavy_pool(State(state): State<AppState>) -> Response {
    let connections = match state.db.list_connections().await {
        Ok(cs) => cs,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "Failed to fetch Weavy connections" })),
            )
                .into_response();
        }
    };

    let now = chrono::Utc::now().timestamp();
    let mut pool: Vec<Value> = connections
        .into_iter()
        .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some("weavy"))
        .map(|conn| {
            let psd = conn.get("providerSpecificData").cloned().unwrap_or_else(|| json!({}));
            let jwt_exp = conn
                .get("jwt_expires_at")
                .or_else(|| conn.get("jwtExpiresAt"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let jwt = conn
                .get("accessToken")
                .or_else(|| conn.get("cached_jwt"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let jwt_valid = !jwt.is_empty() && jwt_exp > now + 60;
            let secs_left = if jwt_exp > now { jwt_exp - now } else { 0 };
            let email = conn
                .get("email")
                .or_else(|| conn.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let fb_refresh = psd
                .get("firebase_refresh_token")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let fb_key = psd
                .get("firebase_api_key")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let balance = conn
                .get("last_balance")
                .or_else(|| psd.get("last_balance"))
                .cloned()
                .unwrap_or_else(|| json!(150));

            json!({
                "id": conn.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                "email": email,
                "isActive": conn.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true),
                "jwt": jwt,
                "jwtExpiresAt": jwt_exp,
                "jwtValid": jwt_valid,
                "jwtSecondsLeft": secs_left,
                "firebaseRefreshToken": fb_refresh,
                "firebaseApiKey": fb_key,
                "balance": balance,
                "lastError": conn.get("lastError").and_then(|v| v.as_str()).unwrap_or(""),
                "updatedAt": conn.get("updatedAt").and_then(|v| v.as_str()).unwrap_or(""),
            })
        })
        .collect();

    pool.sort_by(|a, b| {
        let va = a.get("jwtValid").and_then(|v| v.as_bool()).unwrap_or(false);
        let vb = b.get("jwtValid").and_then(|v| v.as_bool()).unwrap_or(false);
        vb.cmp(&va).then_with(|| {
            let ea = a.get("email").and_then(|v| v.as_str()).unwrap_or("");
            let eb = b.get("email").and_then(|v| v.as_str()).unwrap_or("");
            ea.cmp(eb)
        })
    });

    let active = pool
        .iter()
        .filter(|a| a.get("isActive").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let jwt_valid_count = pool
        .iter()
        .filter(|a| a.get("jwtValid").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let has_refresh = pool
        .iter()
        .filter(|a| !a.get("firebaseRefreshToken").and_then(|v| v.as_str()).unwrap_or("").is_empty())
        .count();

    Json(json!({
        "ok": true,
        "stats": {
            "total": pool.len(),
            "active": active,
            "jwtValid": jwt_valid_count,
            "hasRefreshToken": has_refresh,
        },
        "pool": pool,
    }))
    .into_response()
}
