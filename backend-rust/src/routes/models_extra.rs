use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Deserialize, Default)]
pub struct MetadataQuery {
    ids: Option<String>,
    id: Option<String>,
}

/// GET /api/models/metadata?ids=alias/model,alias/model
pub async fn get_metadata(State(state): State<AppState>, Query(q): Query<MetadataQuery>) -> Response {
    let raw = q.ids.or(q.id).unwrap_or_default();
    let ids: Vec<String> = raw
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .take(200)
        .map(|s| s.to_string())
        .collect();
    if ids.is_empty() {
        return Json(json!({ "metadata": {}, "sources": {} })).into_response();
    }
    let all = state.db.kv_get_all("modelMetadata").await.unwrap_or_default();
    let map: HashMap<String, Value> = all.into_iter().collect();
    let mut metadata = serde_json::Map::new();
    let mut sources = serde_json::Map::new();
    for id in ids {
        let rec = map.get(&id).cloned().unwrap_or(Value::Null);
        let mut src_map = serde_json::Map::new();
        if let Some(obj) = rec.as_object() {
            for (k, v) in obj {
                if let Some(s) = v.get("source") {
                    src_map.insert(k.clone(), s.clone());
                }
            }
        }
        metadata.insert(id.clone(), rec);
        sources.insert(id, Value::Object(src_map));
    }
    Json(json!({ "metadata": metadata, "sources": sources })).into_response()
}

/// GET /api/models/compatibility
pub async fn get_compatibility(State(state): State<AppState>) -> Response {
    let results = state.db.kv_get_all("modelTestResults").await.unwrap_or_default();
    let mut compat = serde_json::Map::new();
    for (k, v) in results {
        compat.insert(k, v);
    }
    Json(json!({ "compatibility": compat })).into_response()
}

const BOOTSTRAP_CAPABILITY_NAMES: &[&str] =
    &["tools", "vision", "jsonSchema", "reasoning", "streaming"];

fn normalize_synced_entry(raw: &Value, fallback_alias: &str) -> Option<Value> {
    let obj = raw.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;
    if obj.get("stale").and_then(|v| v.as_bool()).unwrap_or(false) {
        return None;
    }
    let storage_alias = obj
        .get("storageAlias")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("providerAlias")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| Some(fallback_alias).filter(|s| !s.is_empty()))
        .or_else(|| {
            obj.get("provider")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let m_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("llm");
    let full_model = obj
        .get("fullModel")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{storage_alias}/{id}"));
    let is_free = obj.get("isFree").and_then(|v| v.as_bool()).unwrap_or(false);
    let context_length = obj.get("contextLength").cloned().unwrap_or(Value::Null);
    let manual = obj.get("manual").and_then(|v| v.as_bool()).unwrap_or(false);
    let source = obj
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("synced");

    Some(json!({
        "id": id,
        "name": name,
        "type": m_type,
        "storageAlias": storage_alias,
        "providerAlias": storage_alias,
        "fullModel": full_model,
        "isFree": is_free,
        "contextLength": context_length,
        "manual": manual,
        "source": source,
    }))
}

fn normalize_custom_entry(key: &str, raw: Value) -> Option<Value> {
    let mut obj = match raw {
        Value::Object(m) => m,
        _ => return None,
    };
    let mut key_parts = key.splitn(3, '|');
    let k_alias = key_parts.next().map(str::trim).filter(|s| !s.is_empty());
    let k_id = key_parts.next().map(str::trim).filter(|s| !s.is_empty());
    let k_type = key_parts.next().map(str::trim).filter(|s| !s.is_empty());

    let raw_id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| k_id.map(str::to_string))?;

    let existing_alias = obj
        .get("providerAlias")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (provider_alias, model_id) = if let Some(alias) = existing_alias {
        (alias, raw_id)
    } else if let Some(alias) = k_alias.filter(|_| key.contains('|')) {
        (alias.to_string(), raw_id)
    } else if let Some((alias, id_part)) = raw_id.split_once('/') {
        (alias.to_string(), id_part.to_string())
    } else {
        return None;
    };

    obj.insert("providerAlias".to_string(), Value::String(provider_alias));
    obj.insert("id".to_string(), Value::String(model_id.clone()));
    if obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        obj.insert("name".to_string(), Value::String(model_id));
    }
    if obj
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        obj.insert(
            "type".to_string(),
            Value::String(k_type.unwrap_or("llm").to_string()),
        );
    }
    Some(Value::Object(obj))
}

fn lean_test_result_rank(kind: &str) -> i32 {
    match kind.trim().to_ascii_lowercase().as_str() {
        "llm" => 2,
        "chat" => 1,
        _ => 0,
    }
}

fn build_lean_test_results(rows: Vec<(String, Value)>) -> serde_json::Map<String, Value> {
    let mut bare: HashMap<String, (i32, Value)> = HashMap::new();
    for (key, value) in rows {
        if !value.is_object() {
            continue;
        }
        if let Some((full_model, raw_kind)) = key.split_once("::") {
            if full_model.is_empty() {
                continue;
            }
            let raw_kind_lower = raw_kind.trim().to_ascii_lowercase();
            let norm_kind = match raw_kind_lower.as_str() {
                "chat" => "llm",
                "websearch" => "search",
                other => other,
            };
            let rank = lean_test_result_rank(norm_kind);
            let should_replace = bare
                .get(full_model)
                .map(|(prev_rank, _)| rank > *prev_rank)
                .unwrap_or(true);
            if should_replace {
                bare.insert(full_model.to_string(), (rank, value));
            }
        } else {
            bare.entry(key).or_insert((-1, value));
        }
    }

    let mut out = serde_json::Map::new();
    for (full_model, (_, val)) in bare {
        let status_norm = match val.get("status").and_then(|v| v.as_str()) {
            Some("ok") => Value::String("passed".to_string()),
            Some(s) => Value::String(s.to_string()),
            None => Value::Null,
        };
        out.insert(
            full_model,
            json!({
                "kind": val.get("kind").cloned().unwrap_or(Value::Null),
                "status": status_norm,
                "latencyMs": val.get("latencyMs").cloned().unwrap_or(Value::Null),
                "statusCode": val.get("statusCode").cloned().unwrap_or(Value::Null),
                "errorCode": val.get("errorCode").cloned().unwrap_or(Value::Null),
                "errorMessage": val.get("errorMessage").cloned().unwrap_or(Value::Null),
                "verdictNote": val.get("verdictNote").cloned().unwrap_or(Value::Null),
                "skipReason": val.get("skipReason").cloned().unwrap_or(Value::Null),
                "connectionId": val.get("connectionId").cloned().unwrap_or(Value::Null),
                "connectionName": val.get("connectionName").cloned().unwrap_or(Value::Null),
                "upstreamModel": val.get("upstreamModel").cloned().unwrap_or(Value::Null),
                "attemptCount": val.get("attemptCount").cloned().unwrap_or_else(|| json!(1)),
                "testedAt": val.get("testedAt").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    out
}

fn build_capabilities_summary(rows: Vec<(String, Value)>) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (id, record) in rows {
        let Some(src) = record.get("capabilities").and_then(|v| v.as_object()) else {
            continue;
        };
        let mut view = serde_json::Map::new();
        for name in BOOTSTRAP_CAPABILITY_NAMES {
            let Some(entry) = src.get(*name) else {
                continue;
            };
            if let Some(supported) = entry
                .get("supported")
                .and_then(|v| v.as_bool())
                .or_else(|| entry.as_bool())
            {
                view.insert(
                    (*name).to_string(),
                    json!({
                        "supported": supported,
                        "source": entry.get("source").cloned().unwrap_or(Value::Null),
                        "fetchedAt": entry.get("fetchedAt").cloned().unwrap_or(Value::Null),
                        "note": entry.get("note").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
        }
        if !view.is_empty() {
            out.insert(id, Value::Object(view));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn build_bootstrap_payload(
    connections: Vec<Value>,
    nodes: Vec<Value>,
    custom_rows: Vec<(String, Value)>,
    synced_rows: Vec<(String, Value)>,
    alias_rows: Vec<(String, Value)>,
    disabled_rows: Vec<(String, Value)>,
    blocked_rows: Vec<(String, Value)>,
    test_result_rows: Vec<(String, Value)>,
    metadata_rows: Vec<(String, Value)>,
) -> Value {
    let safe_nodes: Vec<Value> = nodes
        .into_iter()
        .map(crate::safety::sanitize_connection_json)
        .collect();
    let safe_connections = crate::routes::providers::serialize_safe_connections(connections, &safe_nodes);

    let custom_models: Vec<Value> = custom_rows
        .into_iter()
        .filter_map(|(k, v)| normalize_custom_entry(&k, v))
        .collect();

    let mut synced_models: Vec<Value> = Vec::new();
    let mut synced_index_by_full: HashMap<String, usize> = HashMap::new();
    for (kv_key, kv_val) in synced_rows {
        let mut push_entry = |item: &Value, alias: &str| {
            let Some(mut entry) = normalize_synced_entry(item, alias) else {
                return;
            };
            let full = entry
                .get("fullModel")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if full.is_empty() {
                return;
            }
            if let Some(&idx) = synced_index_by_full.get(&full) {
                let manual = entry.get("manual").and_then(|v| v.as_bool()).unwrap_or(false)
                    || synced_models[idx]
                        .get("manual")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                if let Some(m) = entry.as_object_mut() {
                    m.insert("manual".into(), Value::Bool(manual));
                }
                synced_models[idx] = entry;
            } else {
                synced_index_by_full.insert(full, synced_models.len());
                synced_models.push(entry);
            }
        };

        match &kv_val {
            Value::Array(arr) => {
                for item in arr {
                    push_entry(item, &kv_key);
                }
            }
            Value::Object(map) => {
                if map.get("id").and_then(|v| v.as_str()).is_some() {
                    let alias = kv_key.split_once('|').map(|(a, _)| a).unwrap_or(&kv_key);
                    push_entry(&kv_val, alias);
                } else if let Some(Value::Array(arr)) = map.get("models") {
                    for item in arr {
                        push_entry(item, &kv_key);
                    }
                } else {
                    for item in map.values() {
                        push_entry(item, &kv_key);
                    }
                }
            }
            _ => {}
        }
    }

    let aliases: serde_json::Map<String, Value> = alias_rows.into_iter().collect();
    let disabled: serde_json::Map<String, Value> = disabled_rows.into_iter().collect();
    let blocked: serde_json::Map<String, Value> = blocked_rows.into_iter().collect();
    let test_results = build_lean_test_results(test_result_rows);
    let capabilities = build_capabilities_summary(metadata_rows);

    json!({
        "connections": safe_connections,
        "nodes": safe_nodes,
        "customModels": custom_models,
        "syncedModels": synced_models,
        "aliases": aliases,
        "disabled": disabled,
        "blocked": blocked,
        "testResults": test_results,
        "capabilities": capabilities,
    })
}

/// GET /api/models/bootstrap — Single catalog payload matching Node's contract.
pub async fn get_bootstrap(State(state): State<AppState>) -> Response {
    const SCOPES: [&str; 7] = [
        "customModels",
        "syncedModels",
        "modelAliases",
        "disabledModels",
        "modelBlocks",
        "modelTestResults",
        "modelMetadata",
    ];
    let (connections_res, nodes_res, scopes_res) = tokio::join!(
        state.db.list_connections(),
        state.db.list_provider_nodes(),
        state.db.kv_get_scopes(&SCOPES),
    );

    let connections = match connections_res {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/bootstrap failed to load connections");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to load models catalog" })),
            )
                .into_response();
        }
    };

    let mut scopes_map = match scopes_res {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/bootstrap failed to load kv scopes");
            std::collections::HashMap::new()
        }
    };
    let nodes = nodes_res.unwrap_or_else(|err| {
        tracing::warn!(error = %err, "GET /api/models/bootstrap failed to load nodes");
        Vec::new()
    });

    let payload = build_bootstrap_payload(
        connections,
        nodes,
        scopes_map.remove("customModels").unwrap_or_default(),
        scopes_map.remove("syncedModels").unwrap_or_default(),
        scopes_map.remove("modelAliases").unwrap_or_default(),
        scopes_map.remove("disabledModels").unwrap_or_default(),
        scopes_map.remove("modelBlocks").unwrap_or_default(),
        scopes_map.remove("modelTestResults").unwrap_or_default(),
        scopes_map.remove("modelMetadata").unwrap_or_default(),
    );
    Json(payload).into_response()
}

/// POST /api/models/bootstrap
pub async fn bootstrap(State(state): State<AppState>) -> Response {
    let synced = state.db.kv_get_all("syncedModels").await.unwrap_or_default();
    let catalog = state.db.kv_get_all("modelCatalog").await.unwrap_or_default();
    Json(json!({
        "ok": true,
        "syncedProviders": synced.len(),
        "catalogEntries": catalog.len(),
    }))
    .into_response()
}

fn no_store_json(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn load_auto_test_settings(state: &AppState) -> Value {
    state
        .db
        .kv_get("autoTest", "settings")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            json!({
                "enabled": false,
                "intervalMinutes": 60,
                "concurrency": 2,
                "lastRunAt": null,
                "nextRunAt": null,
            })
        })
}

/// GET /api/models/auto-test
pub async fn get_auto_test(State(state): State<AppState>) -> Response {
    let settings = load_auto_test_settings(&state).await;
    let progress = state.active_batch.read().await.clone();
    let last_report = state
        .db
        .kv_get("modelTestBatch", "lastReport")
        .await
        .ok()
        .flatten();
    no_store_json(
        StatusCode::OK,
        json!({
            "settings": settings,
            "enabled": settings.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            "lastModelTestReport": last_report,
            "progress": progress,
        }),
    )
}

/// PATCH /api/models/auto-test
pub async fn patch_auto_test(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let mut current = load_auto_test_settings(&state).await;
    if let (Some(dst), Some(src)) = (current.as_object_mut(), body.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let _ = state.db.kv_set("autoTest", "settings", &current).await;
    no_store_json(StatusCode::OK, json!({ "settings": current }))
}

/// POST /api/models/auto-test — { action: "run" | "cancel" }
pub async fn post_auto_test(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("run");
    if action == "cancel" {
        let cancelled = cancel_active_batch(&state).await;
        let settings = load_auto_test_settings(&state).await;
        return no_store_json(StatusCode::OK, json!({ "cancelled": cancelled, "settings": settings }));
    }
    if action != "run" {
        return no_store_json(StatusCode::BAD_REQUEST, json!({ "error": "Unknown action" }));
    }
    let models = collect_enabled_models(&state).await;
    match start_batch_job(state.clone(), models, "auto").await {
        Ok(job) => no_store_json(StatusCode::ACCEPTED, json!({ "started": true, "job": job })),
        Err(msg) => no_store_json(StatusCode::CONFLICT, json!({ "started": false, "error": msg })),
    }
}

async fn collect_enabled_models(state: &AppState) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let synced = state.db.kv_get_all("syncedModels").await.unwrap_or_default();
    for (prov, val) in synced {
        if let Some(arr) = val.get("models").or(Some(&val)).and_then(|v| v.as_array()) {
            for m in arr {
                let id = m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| m.as_str());
                if let Some(mid) = id {
                    let full = if mid.contains('/') {
                        mid.to_string()
                    } else {
                        format!("{prov}/{mid}")
                    };
                    let kind = m.get("kind").and_then(|v| v.as_str()).unwrap_or("llm").to_string();
                    out.push((full, kind));
                }
            }
        }
    }
    out.truncate(100);
    out
}

async fn cancel_active_batch(state: &AppState) -> bool {
    if let Some(flag) = state.batch_cancel.read().await.clone() {
        flag.store(true, Ordering::Relaxed);
        return true;
    }
    false
}

async fn store_job_snapshot(state: &AppState, job_id: &str, snapshot: Value) {
    let mut jobs = state.batch_jobs.write().await;
    if jobs.len() >= 32 && !jobs.contains_key(job_id) {
        if let Some(oldest) = jobs.keys().next().cloned() {
            jobs.remove(&oldest);
        }
    }
    jobs.insert(job_id.to_string(), snapshot);
}

/// Spawn periodic auto-test scheduler only when running standalone (no NODE_FALLBACK_URL)
/// to avoid duplicate background jobs when hybrid mode is active.
pub fn spawn_auto_test_scheduler(state: AppState) {
    if state.config.node_fallback_url.is_some() {
        tracing::info!("autoTest scheduler deferred to Node backend (hybrid NODE_FALLBACK_URL active)");
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            let mut settings = load_auto_test_settings(&state).await;
            let enabled = settings.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            if !enabled {
                continue;
            }
            if state.active_batch.read().await.is_some() {
                continue;
            }
            let interval_mins = settings
                .get("intervalMinutes")
                .and_then(|v| v.as_i64())
                .unwrap_or(60)
                .clamp(5, 10_080);
            let now = chrono::Utc::now();
            let due = settings
                .get("lastRunAt")
                .and_then(|v| v.as_str())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|last| (now - last.with_timezone(&chrono::Utc)).num_minutes() >= interval_mins)
                .unwrap_or(true);
            if !due {
                continue;
            }
            let models = collect_enabled_models(&state).await;
            if models.is_empty() {
                continue;
            }
            if start_batch_job(state.clone(), models, "auto").await.is_ok() {
                let next_run = (now + chrono::Duration::minutes(interval_mins)).to_rfc3339();
                settings["lastRunAt"] = Value::String(now.to_rfc3339());
                settings["nextRunAt"] = Value::String(next_run);
                let _ = state.db.kv_set("autoTest", "settings", &settings).await;
            }
        }
    });
}

async fn start_batch_job(state: AppState, targets: Vec<(String, String)>, trigger: &str) -> Result<Value, String> {
    if state.active_batch.read().await.is_some() {
        return Err("A batch model test is already running".to_string());
    }
    let job_id = uuid::Uuid::new_v4().to_string();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let total = targets.len();
    let started_at = chrono::Utc::now().to_rfc3339();
    let initial = json!({
        "jobId": job_id,
        "status": "running",
        "paused": false,
        "trigger": trigger,
        "total": total,
        "completed": 0,
        "passed": 0,
        "failed": 0,
        "results": [],
        "startedAt": started_at,
    });
    *state.active_batch.write().await = Some(initial.clone());
    *state.batch_cancel.write().await = Some(cancel_flag.clone());
    *state.batch_paused.write().await = Some(paused_flag.clone());
    store_job_snapshot(&state, &job_id, initial.clone()).await;

    let st = state.clone();
    let jid = job_id.clone();
    let trigger_owned = trigger.to_string();
    tokio::spawn(async move {
        let mut completed = 0usize;
        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut results = Vec::new();
        let probe_url = format!("http://127.0.0.1:{}/api/models/test", st.config.port);

        for (model, kind) in targets {
            while paused_flag.load(Ordering::Relaxed) && !cancel_flag.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if cancel_flag.load(Ordering::Relaxed) {
                break;
            }
            let res = st
                .http_client
                .post(&probe_url)
                .header("x-9r-cli-token", &st.cli_token)
                .timeout(Duration::from_secs(35))
                .json(&json!({ "model": model, "kind": kind }))
                .send()
                .await;
            let entry = match res {
                Ok(r) => {
                    let body: Value = r.json().await.unwrap_or_else(|_| json!({ "ok": false }));
                    if body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                        passed += 1;
                    } else {
                        failed += 1;
                    }
                    json!({ "model": model, "kind": kind, "result": body })
                }
                Err(_) => {
                    failed += 1;
                    json!({ "model": model, "kind": kind, "result": { "ok": false, "errorCode": "network" } })
                }
            };
            completed += 1;
            results.push(entry);
            let is_paused = paused_flag.load(Ordering::Relaxed);
            let snapshot = json!({
                "jobId": jid,
                "status": if is_paused { "paused" } else { "running" },
                "paused": is_paused,
                "trigger": trigger_owned,
                "total": total,
                "completed": completed,
                "passed": passed,
                "failed": failed,
                "results": results,
                "startedAt": started_at,
            });
            *st.active_batch.write().await = Some(snapshot.clone());
            store_job_snapshot(&st, &jid, snapshot.clone()).await;
            let _ = st.batch_events_tx.send((jid.clone(), "update".to_string(), snapshot));
        }

        let final_status = if cancel_flag.load(Ordering::Relaxed) {
            "cancelled"
        } else {
            "done"
        };
        let report = json!({
            "jobId": jid,
            "status": final_status,
            "paused": false,
            "trigger": trigger_owned,
            "total": total,
            "completed": completed,
            "passed": passed,
            "failed": failed,
            "results": results,
            "startedAt": started_at,
            "finishedAt": chrono::Utc::now().to_rfc3339(),
        });
        let _ = st.db.kv_set("modelTestBatch", "lastReport", &report).await;
        store_job_snapshot(&st, &jid, report.clone()).await;
        let _ = st.batch_events_tx.send((jid.clone(), "done".to_string(), report));
        *st.active_batch.write().await = None;
        *st.batch_cancel.write().await = None;
        *st.batch_paused.write().await = None;
    });

    Ok(initial)
}

/// GET /api/models/test-batch/active
pub async fn active_test_batch(State(state): State<AppState>) -> Response {
    let job = state.active_batch.read().await.clone();
    no_store_json(StatusCode::OK, json!({ "job": job, "active": job.is_some() }))
}

/// GET /api/models/test-batch
pub async fn get_test_batch(State(state): State<AppState>) -> Response {
    let active = state.active_batch.read().await.clone();
    let last = state
        .db
        .kv_get("modelTestBatch", "lastReport")
        .await
        .ok()
        .flatten();
    no_store_json(StatusCode::OK, json!({ "activeJob": active, "lastReport": last }))
}

/// GET /api/models/test-batch/{jobId}
pub async fn get_test_batch_job(
    State(state): State<AppState>,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if let Some(job) = state.batch_jobs.read().await.get(&job_id).cloned() {
        return no_store_json(StatusCode::OK, job);
    }
    no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or expired" }))
}

/// POST /api/models/test-batch/{jobId}/pause
pub async fn pause_test_batch_job(
    State(state): State<AppState>,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    let Some(mut active) = state.active_batch.read().await.clone() else {
        return no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or finished" }));
    };
    if active.get("jobId").and_then(|v| v.as_str()) != Some(&job_id) {
        return no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or finished" }));
    }
    if let Some(flag) = state.batch_paused.read().await.clone() {
        flag.store(true, Ordering::Relaxed);
    }
    active["status"] = Value::String("paused".into());
    active["paused"] = Value::Bool(true);
    *state.active_batch.write().await = Some(active.clone());
    store_job_snapshot(&state, &job_id, active.clone()).await;
    let _ = state.batch_events_tx.send((job_id, "update".to_string(), active.clone()));
    no_store_json(StatusCode::OK, active)
}

/// POST /api/models/test-batch/{jobId}/resume
pub async fn resume_test_batch_job(
    State(state): State<AppState>,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    let Some(mut active) = state.active_batch.read().await.clone() else {
        return no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or finished" }));
    };
    if active.get("jobId").and_then(|v| v.as_str()) != Some(&job_id) {
        return no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or finished" }));
    }
    if let Some(flag) = state.batch_paused.read().await.clone() {
        flag.store(false, Ordering::Relaxed);
    }
    active["status"] = Value::String("running".into());
    active["paused"] = Value::Bool(false);
    *state.active_batch.write().await = Some(active.clone());
    store_job_snapshot(&state, &job_id, active.clone()).await;
    let _ = state.batch_events_tx.send((job_id, "update".to_string(), active.clone()));
    no_store_json(StatusCode::OK, active)
}

/// POST /api/models/test-batch/{jobId}/cancel
pub async fn cancel_test_batch_job(
    State(state): State<AppState>,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if let Some(mut active) = state.active_batch.read().await.clone() {
        if active.get("jobId").and_then(|v| v.as_str()) == Some(&job_id) {
            if let Some(flag) = state.batch_cancel.read().await.clone() {
                flag.store(true, Ordering::Relaxed);
            }
            if let Some(pflag) = state.batch_paused.read().await.clone() {
                pflag.store(false, Ordering::Relaxed);
            }
            active["status"] = Value::String("cancelled".into());
            active["paused"] = Value::Bool(false);
            store_job_snapshot(&state, &job_id, active.clone()).await;
            return no_store_json(StatusCode::OK, active);
        }
    }
    if let Some(job) = state.batch_jobs.read().await.get(&job_id).cloned() {
        return no_store_json(StatusCode::OK, job);
    }
    no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or expired" }))
}

/// GET /api/models/test-batch/{jobId}/stream — SSE stream matching Node ("start", "update", "done").
pub async fn stream_test_batch_job(
    State(state): State<AppState>,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    let Some(snapshot) = state.batch_jobs.read().await.get(&job_id).cloned() else {
        return no_store_json(StatusCode::NOT_FOUND, json!({ "error": "Test job not found or expired" }));
    };

    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures_util::stream;
    use std::convert::Infallible;

    let status = snapshot.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let already_done = status == "done" || status == "cancelled" || status == "completed";
    let rx = state.batch_events_tx.subscribe();
    let target_id = job_id.clone();

    let events = stream::unfold(
        (Some(snapshot), already_done, false, rx, target_id),
        |(init, is_done, sent_done, mut rx, jid)| async move {
            if sent_done {
                return None;
            }
            if let Some(snap) = init {
                let ev = Event::default().event("start").data(snap.to_string());
                if is_done {
                    return Some((Ok::<Event, Infallible>(ev), (None, true, true, rx, jid)));
                }
                return Some((Ok::<Event, Infallible>(ev), (None, false, false, rx, jid)));
            }
            loop {
                match rx.recv().await {
                    Ok((ev_job_id, ev_name, payload)) if ev_job_id == jid => {
                        let done_now = ev_name == "done";
                        let ev = Event::default().event(ev_name).data(payload.to_string());
                        return Some((Ok::<Event, Infallible>(ev), (None, done_now, done_now, rx, jid)));
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    Sse::new(events)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping"))
        .into_response()
}

/// POST /api/models/test-batch
pub async fn post_test_batch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let targets: Vec<(String, String)> = body
        .get("models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        Some((s.to_string(), "llm".to_string()))
                    } else {
                        let m = item.get("model").or_else(|| item.get("id")).and_then(|v| v.as_str())?;
                        let k = item.get("kind").and_then(|v| v.as_str()).unwrap_or("llm");
                        Some((m.to_string(), k.to_string()))
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if targets.is_empty() {
        return no_store_json(StatusCode::BAD_REQUEST, json!({ "error": "models[] is required" }));
    }
    match start_batch_job(state, targets, "manual").await {
        Ok(job) => no_store_json(StatusCode::ACCEPTED, json!({ "job": job, "jobId": job["jobId"] })),
        Err(msg) => no_store_json(StatusCode::CONFLICT, json!({ "error": msg })),
    }
}

/// DELETE /api/models/test-batch
pub async fn delete_test_batch(State(state): State<AppState>) -> Response {
    let cancelled = cancel_active_batch(&state).await;
    no_store_json(StatusCode::OK, json!({ "cancelled": cancelled }))
}

/// POST /api/providers/test-batch — tests multiple saved connections concurrently.
pub async fn providers_test_batch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let ids: Vec<String> = body
        .get("connectionIds")
        .or_else(|| body.get("ids"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "connectionIds[] is required" })),
        )
            .into_response();
    }
    let mut results = Vec::new();
    for id in ids.into_iter().take(50) {
        let url = format!("http://127.0.0.1:{}/api/providers/{}/test", state.config.port, id);
        let res = state
            .http_client
            .post(&url)
            .header("x-9r-cli-token", &state.cli_token)
            .timeout(Duration::from_secs(15))
            .send()
            .await;
        match res {
            Ok(r) => {
                let data: Value = r.json().await.unwrap_or_else(|_| json!({ "ok": false }));
                results.push(data);
            }
            Err(_) => {
                results.push(json!({ "connectionId": id, "ok": false, "error": "network error" }));
            }
        }
    }
    Json(json!({ "results": results })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_payload_sanitizes_secrets_and_unifies_node_and_rust_layouts() {
        let connections = vec![json!({
            "id": "conn-1",
            "provider": "openai-compatible-abc",
            "name": "CustomConn",
            "isActive": true,
            "apiKey": "sk-top-secret-1",
            "accessToken": "at-top-secret-2",
            "refreshToken": "rt-top-secret-3",
            "providerSpecificData": {
                "baseUrl": "https://api.example.com/v1",
                "nodeName": "MyNode",
                "chatgptAccountId": "acct-9",
                "idToken": "jwt-secret-id",
                "clientSecret": "cs-nested-secret",
                "oauth": {
                    "refresh_token": "nested-rt-secret",
                    "scope": "read"
                }
            }
        })];
        let nodes = vec![json!({
            "id": "openai-compatible-abc",
            "name": "MyCustomNode",
            "prefix": "mc",
            "type": "openai-compatible",
            "apiKey": "node-secret-must-strip"
        })];
        let custom_rows = vec![
            (
                "openai|my-custom|llm".to_string(),
                json!({ "id": "my-custom", "name": "My Custom", "type": "llm" }),
            ),
            (
                "anthropic/claude-custom".to_string(),
                json!({ "id": "anthropic/claude-custom", "name": "Claude Custom" }),
            ),
        ];
        let synced_rows = vec![
            (
                "openai|gpt-4o".to_string(),
                json!({
                    "id": "gpt-4o",
                    "name": "GPT-4o",
                    "storageAlias": "openai",
                    "type": "llm",
                    "manual": false,
                    "stale": false
                }),
            ),
            (
                "openai|stale-model".to_string(),
                json!({
                    "id": "stale-model",
                    "storageAlias": "openai",
                    "stale": true
                }),
            ),
            (
                "mc".to_string(),
                json!([
                    { "id": "manual-1", "name": "Manual 1", "manual": true },
                    { "id": "synced-2", "name": "Synced 2", "manual": false }
                ]),
            ),
        ];
        let alias_rows = vec![("fast".to_string(), json!("openai/gpt-4o"))];
        let disabled_rows = vec![("openai".to_string(), json!(["gpt-3.5-turbo"]))];
        let blocked_rows = vec![("mc".to_string(), json!(["bad-model"]))];
        let test_result_rows = vec![
            (
                "openai/gpt-4o::image".to_string(),
                json!({ "kind": "image", "status": "failed", "statusCode": 400 }),
            ),
            (
                "openai/gpt-4o::llm".to_string(),
                json!({ "kind": "llm", "status": "ok", "latencyMs": 120, "extraHugeDebugBlob": "omit" }),
            ),
        ];
        let metadata_rows = vec![
            (
                "openai/gpt-4o".to_string(),
                json!({
                    "capabilities": {
                        "tools": { "supported": true, "source": "probe", "fetchedAt": "2026-01-01T00:00:00Z" },
                        "vision": { "supported": null, "source": "unknown" },
                        "reasoning": { "supported": false, "source": "probe" }
                    }
                }),
            ),
            (
                "openai/no-caps".to_string(),
                json!({ "capabilities": {} }),
            ),
        ];

        let payload = build_bootstrap_payload(
            connections,
            nodes,
            custom_rows,
            synced_rows,
            alias_rows,
            disabled_rows,
            blocked_rows,
            test_result_rows,
            metadata_rows,
        );

        let dumped = serde_json::to_string(&payload).unwrap();
        for secret in [
            "sk-top-secret-1",
            "at-top-secret-2",
            "rt-top-secret-3",
            "jwt-secret-id",
            "cs-nested-secret",
            "nested-rt-secret",
            "node-secret-must-strip",
        ] {
            assert!(!dumped.contains(secret), "secret leaked: {secret}");
        }

        let conn0 = &payload["connections"][0];
        assert_eq!(conn0["providerName"], "MyCustomNode");
        assert_eq!(conn0["providerSpecificData"]["baseUrl"], "https://api.example.com/v1");
        assert_eq!(conn0["providerSpecificData"]["chatgptAccountId"], "acct-9");
        assert_eq!(conn0["providerSpecificData"]["oauth"]["scope"], "read");

        let synced = payload["syncedModels"].as_array().unwrap();
        assert_eq!(synced.len(), 3);
        assert!(synced.iter().any(|m| m["fullModel"] == "openai/gpt-4o"));
        assert!(synced.iter().any(|m| m["fullModel"] == "mc/manual-1" && m["manual"] == true));
        assert!(!synced.iter().any(|m| m["id"] == "stale-model"));

        let custom = payload["customModels"].as_array().unwrap();
        assert_eq!(custom[0]["providerAlias"], "openai");
        assert_eq!(custom[0]["id"], "my-custom");
        assert_eq!(custom[1]["providerAlias"], "anthropic");
        assert_eq!(custom[1]["id"], "claude-custom");

        assert_eq!(payload["aliases"]["fast"], "openai/gpt-4o");
        assert_eq!(payload["disabled"]["openai"][0], "gpt-3.5-turbo");
        assert_eq!(payload["blocked"]["mc"][0], "bad-model");

        let tr = &payload["testResults"]["openai/gpt-4o"];
        assert_eq!(tr["kind"], "llm");
        assert_eq!(tr["status"], "passed");
        assert!(tr.get("extraHugeDebugBlob").is_none());

        assert_eq!(payload["capabilities"]["openai/gpt-4o"]["tools"]["supported"], true);
        assert_eq!(payload["capabilities"]["openai/gpt-4o"]["reasoning"]["supported"], false);
        assert!(payload["capabilities"]["openai/gpt-4o"].get("vision").is_none());
        assert!(payload["capabilities"].get("openai/no-caps").is_none());
    }
}
