//! Native Rust sync-models async job queue + live translator replay (`POST /api/translator/send`).

use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

struct SyncJob {
    data: Value,
    cancel: Arc<AtomicBool>,
    tx: broadcast::Sender<(String, Value)>,
}

fn sync_jobs_registry() -> &'static Mutex<HashMap<String, Arc<Mutex<SyncJob>>>> {
    static REG: OnceLock<Mutex<HashMap<String, Arc<Mutex<SyncJob>>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolve_storage_alias(state: &AppState, provider_id: &str, override_alias: Option<&str>) -> String {
    if let Some(ov) = override_alias.map(str::trim).filter(|s| !s.is_empty() && s.len() <= 120) {
        return ov.to_string();
    }
    if crate::registry::is_custom_node_provider(provider_id) {
        return provider_id.to_string();
    }
    state.registry.normalize_id(provider_id)
}

fn models_url_for_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    for tail in ["/chat/completions", "/messages", "/responses", "/embeddings", "/models"] {
        if let Some(root) = trimmed.strip_suffix(tail) {
            return format!("{root}/models");
        }
    }
    format!("{trimmed}/models")
}

/// POST /api/providers/{id}/sync-models — native Rust async sync job queue.
pub async fn start_sync_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(cids) = body.get("connectionIds") {
        if !cids.is_array() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "connectionIds must be an array" })),
            )
                .into_response();
        }
    }
    let storage_alias = resolve_storage_alias(
        &state,
        &id,
        body.get("storageAlias").and_then(|v| v.as_str()),
    );
    let job_id = uuid::Uuid::new_v4().to_string();
    let (tx, _) = broadcast::channel(64);
    let cancel = Arc::new(AtomicBool::new(false));
    let initial = json!({
        "id": job_id,
        "providerId": id,
        "storageAlias": storage_alias,
        "status": "running",
        "startedAt": chrono::Utc::now().to_rfc3339(),
        "discovered": 0,
        "saved": 0,
        "error": null
    });
    let job = Arc::new(Mutex::new(SyncJob {
        data: initial,
        cancel: cancel.clone(),
        tx: tx.clone(),
    }));
    if let Ok(mut reg) = sync_jobs_registry().lock() {
        reg.insert(job_id.clone(), job.clone());
        // Bound registry size
        if reg.len() > 200 {
            if let Some(k) = reg.keys().next().cloned() {
                reg.remove(&k);
            }
        }
    }

    let filter_cids: Option<Vec<String>> = body
        .get("connectionIds")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect());

    let state_bg = state.clone();
    let job_bg = job.clone();
    let id_bg = id.clone();
    let alias_bg = storage_alias.clone();
    tokio::spawn(async move {
        let mut discovered: Vec<Value> = Vec::new();
        let mut last_err: Option<String> = None;

        let conns = state_bg.db.list_connections().await.unwrap_or_default();
        let targets: Vec<Value> = conns
            .into_iter()
            .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some(id_bg.as_str()))
            .filter(|c| c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true))
            .filter(|c| {
                filter_cids
                    .as_ref()
                    .map(|list| list.contains(&c.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string()))
                    .unwrap_or(true)
            })
            .collect();

        let base_default = state_bg
            .registry
            .get(&id_bg)
            .and_then(|p| p.base_url.clone())
            .unwrap_or_default();

        for conn in targets {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let conn_id = conn.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let api_key = conn
                .get("apiKey")
                .or_else(|| conn.get("accessToken"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let base = conn
                .get("providerSpecificData")
                .and_then(|p| p.get("baseUrl"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&base_default);
            if base.is_empty() {
                continue;
            }
            let murl = models_url_for_base(base);
            if let Err(e) = validate_external_url(&murl, state_bg.config.allow_private_upstreams) {
                last_err = Some(e);
                continue;
            }
            let mut req = state_bg.http_client.get(&murl).timeout(Duration::from_secs(15));
            if let Some(ref k) = api_key {
                req = req.bearer_auth(k);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(payload) = resp.json::<Value>().await {
                        let arr = payload
                            .get("data")
                            .or_else(|| payload.get("models"))
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        for m in arr {
                            let Some(mid) = m.get("id").or_else(|| m.get("name")).and_then(|v| v.as_str()) else {
                                continue;
                            };
                            let mname = m.get("name").and_then(|v| v.as_str()).unwrap_or(mid);
                            let ctx_len = m.get("context_length").or_else(|| m.get("contextLength")).cloned().unwrap_or(Value::Null);
                            discovered.push(json!({
                                "id": mid,
                                "name": mname,
                                "type": "unknown",
                                "contextLength": ctx_len,
                                "stale": false,
                                "manual": false,
                                "syncedAt": chrono::Utc::now().to_rfc3339(),
                                "connectionIds": [conn_id],
                            }));
                        }
                    }
                }
                Ok(resp) => {
                    last_err = Some(format!("HTTP {} from {murl}", resp.status().as_u16()));
                }
                Err(e) => {
                    last_err = Some(redact_secrets(&e.to_string()));
                }
            }
        }

        // Preserve any existing manual models (both per-provider and Node 'alias|model' KV keys)
        let prefix = format!("{alias_bg}|");
        let all_synced = state_bg.db.kv_get_all("syncedModels").await.unwrap_or_default();
        let mut final_list: Vec<Value> = Vec::new();
        for (k, existing) in all_synced {
            if k == alias_bg {
                match existing {
                    Value::Array(arr) => final_list.extend(
                        arr.into_iter()
                            .filter(|v| v.get("manual").and_then(|b| b.as_bool()).unwrap_or(false)),
                    ),
                    Value::Object(map) => final_list.extend(
                        map.into_values()
                            .filter(|v| v.get("manual").and_then(|b| b.as_bool()).unwrap_or(false)),
                    ),
                    _ => {}
                }
            } else if k.starts_with(&prefix)
                && existing.get("manual").and_then(|b| b.as_bool()).unwrap_or(false)
            {
                final_list.push(existing);
            }
        }

        let mut seen = std::collections::HashSet::new();
        for m in &final_list {
            if let Some(mid) = m.get("id").and_then(|v| v.as_str()) {
                seen.insert(mid.to_string());
            }
        }
        let mut added = 0usize;
        for m in discovered {
            if let Some(mid) = m.get("id").and_then(|v| v.as_str()) {
                if seen.insert(mid.to_string()) {
                    final_list.push(m);
                    added += 1;
                }
            }
        }

        let is_cancelled = cancel.load(Ordering::Relaxed);
        if !is_cancelled && added > 0 {
            let _ = state_bg.db.kv_set("syncedModels", &alias_bg, &Value::Array(final_list)).await;
            state_bg.notify_connection_change("models_synced", None, Some(&id_bg)).await;
        }

        let status_str = if is_cancelled {
            "cancelled"
        } else if added == 0 && last_err.is_some() {
            "error"
        } else {
            "completed"
        };
        if let Ok(mut j) = job_bg.lock() {
            j.data["status"] = Value::String(status_str.into());
            j.data["discovered"] = json!(added);
            j.data["saved"] = json!(if is_cancelled { 0 } else { added });
            j.data["finishedAt"] = Value::String(chrono::Utc::now().to_rfc3339());
            j.data["error"] = last_err.map(Value::String).unwrap_or(Value::Null);
            let snapshot = j.data.clone();
            let _ = j.tx.send(("done".into(), snapshot));
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "jobId": job_id,
            "status": "running",
            "streamUrl": format!("/api/providers/{}/sync-models/jobs/{}/stream", id, job_id),
        })),
    )
        .into_response()
}

pub async fn get_sync_job(Path((_id, job_id)): Path<(String, String)>) -> Response {
    let reg = sync_jobs_registry().lock().ok();
    if let Some(job) = reg.and_then(|m| m.get(&job_id).cloned()) {
        if let Ok(j) = job.lock() {
            return Json(j.data.clone()).into_response();
        }
    }
    (StatusCode::NOT_FOUND, Json(json!({ "error": "Sync job not found" }))).into_response()
}

pub async fn cancel_sync_job(Path((_id, job_id)): Path<(String, String)>) -> Response {
    let reg = sync_jobs_registry().lock().ok();
    if let Some(job) = reg.and_then(|m| m.get(&job_id).cloned()) {
        if let Ok(mut j) = job.lock() {
            j.cancel.store(true, Ordering::Relaxed);
            j.data["status"] = Value::String("cancelled".into());
            let snap = j.data.clone();
            let _ = j.tx.send(("done".into(), snap.clone()));
            return Json(snap).into_response();
        }
    }
    (StatusCode::NOT_FOUND, Json(json!({ "error": "Sync job not found" }))).into_response()
}

pub async fn stream_sync_job(Path((_id, job_id)): Path<(String, String)>) -> Response {
    let job = sync_jobs_registry()
        .lock()
        .ok()
        .and_then(|m| m.get(&job_id).cloned());
    let Some(job) = job else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Sync job not found" }))).into_response();
    };
    let (rx, snapshot) = {
        let j = job.lock().unwrap();
        (j.tx.subscribe(), j.data.clone())
    };
    let initial = futures_util::stream::once(async move {
        Ok::<Event, Infallible>(Event::default().event("status").data(snapshot.to_string()))
    });
    let live = futures_util::stream::unfold(rx, |mut r| async move {
        match r.recv().await {
            Ok((ev, payload)) => Some((
                Ok::<Event, Infallible>(Event::default().event(ev).data(payload.to_string())),
                r,
            )),
            Err(_) => None,
        }
    });
    Sse::new(initial.chain(live))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(20)))
        .into_response()
}

/// POST /api/translator/send — native Rust live replay against a saved provider connection.
pub async fn translator_send(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim();
    let req_body = body.get("body").cloned().unwrap_or_else(|| json!({}));
    if provider.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "provider is required" })),
        )
            .into_response();
    }
    let provider_id = state.registry.normalize_id(provider);
    let conns = state.db.list_connections().await.unwrap_or_default();
    let Some(conn) = conns
        .into_iter()
        .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some(provider_id.as_str()))
        .find(|c| c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true))
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("No active connection for provider: {provider_id}") })),
        )
            .into_response();
    };
    let Some(reg) = state.registry.get(&provider_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Unknown provider: {provider_id}") })),
        )
            .into_response();
    };
    let model = req_body.get("model").and_then(|v| v.as_str()).unwrap_or("default");
    let stream = req_body.get("stream").and_then(|v| v.as_bool()).unwrap_or(true);
    let api_key = conn.get("apiKey").or_else(|| conn.get("accessToken")).and_then(|v| v.as_str());
    let psd = conn.get("providerSpecificData");
    let project_id = psd.and_then(|p| p.get("projectId")).and_then(|v| v.as_str());
    let base_url = psd
        .and_then(|p| p.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| reg.base_url.as_deref())
        .unwrap_or("");
    let auth_header = reg.auth_header.as_deref().unwrap_or("authorization");

    let prepared = match crate::executors::prepare_request(
        &provider_id,
        model,
        base_url,
        auth_header,
        api_key,
        psd,
        project_id,
        &req_body,
        stream,
        "/chat/completions",
    ) {
        Ok(p) => p,
        Err(msg) => {
            return (
                StatusCode::NOT_IMPLEMENTED,
                Json(json!({ "error": msg })),
            )
                .into_response();
        }
    };

    if let Err(msg) = validate_external_url(&prepared.url, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": msg })),
        )
            .into_response();
    }

    let mut req = state.stream_client.post(&prepared.url).json(&prepared.body);
    for (k, v) in &prepared.headers {
        if !k.eq_ignore_ascii_case("content-type") {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    match req.send().await {
        Ok(up) => {
            let st = StatusCode::from_u16(up.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = up
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let body = Body::from_stream(
                up.bytes_stream()
                    .map(|c| c.map_err(|e| std::io::Error::other(e.to_string()))),
            );
            let mut resp = Response::new(body);
            *resp.status_mut() = st;
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": redact_secrets(&e.to_string()) })),
        )
            .into_response(),
    }
}
