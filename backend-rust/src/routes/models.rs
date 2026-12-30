use crate::routes::models_extra::{normalize_custom_entry, normalize_synced_entry};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Deserialize)]
pub struct ProviderQuery {
    #[serde(default)]
    provider: Option<String>,
}

fn db_unavailable(msg: &str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": msg }))).into_response()
}

pub(crate) fn normalize_grouped_model_map(rows: Vec<(String, Value)>) -> Map<String, Value> {
    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (k, v) in rows {
        if let Some((alias, model_id)) = k.split_once('/') {
            let a = alias.trim();
            let m = model_id.trim();
            if !a.is_empty() && !m.is_empty() && (v.as_bool() == Some(true) || v.is_object()) {
                grouped.entry(a.to_string()).or_default().insert(m.to_string());
                continue;
            }
        }
        let alias = k.trim();
        if alias.is_empty() {
            continue;
        }
        if let Some(arr) = v.as_array() {
            let set = grouped.entry(alias.to_string()).or_default();
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    set.insert(s.to_string());
                }
            }
        } else if let Some(obj) = v.as_object() {
            let set = grouped.entry(alias.to_string()).or_default();
            for (mk, mv) in obj {
                let m = mk.trim();
                if !m.is_empty() && (mv.as_bool() == Some(true) || mv.is_object()) {
                    set.insert(m.to_string());
                }
            }
        }
    }
    grouped
        .into_iter()
        .map(|(k, set)| {
            let vals: Vec<Value> = set.into_iter().map(Value::String).collect();
            (k, Value::Array(vals))
        })
        .collect()
}

pub async fn get_models(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:summary", "models", ttl, || async move {
            const SCOPES: [&str; 4] = [
                "modelAliases",
                "customModels",
                "disabledModels",
                "modelBlocks",
            ];
            let mut scopes = db
                .kv_get_scopes(&SCOPES)
                .await
                .map_err(|e| format!("Failed to fetch models metadata: {e}"))?;
            let aliases: Map<String, Value> =
                scopes.remove("modelAliases").unwrap_or_default().into_iter().collect();
            let custom: Vec<Value> = scopes
                .remove("customModels")
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(k, v)| normalize_custom_entry(&k, v))
                .collect();
            let disabled = normalize_grouped_model_map(
                scopes.remove("disabledModels").unwrap_or_default(),
            );
            let blocked =
                normalize_grouped_model_map(scopes.remove("modelBlocks").unwrap_or_default());
            Ok(json!({
                "aliases": aliases,
                "customModels": custom,
                "disabled": disabled,
                "blocked": blocked,
            }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models failed");
            db_unavailable("Failed to fetch models")
        }
    }
}

pub async fn get_aliases(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:aliases", "models", ttl, || async move {
            let rows = db
                .kv_get_all("modelAliases")
                .await
                .map_err(|e| format!("Failed to fetch model aliases: {e}"))?;
            let aliases: Map<String, Value> = rows.into_iter().collect();
            Ok(json!({ "aliases": aliases }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/alias failed");
            db_unavailable("Failed to fetch aliases")
        }
    }
}

pub async fn put_alias(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let alias = body.get("alias").and_then(|v| v.as_str()).unwrap_or("").trim();
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("").trim();
    if alias.is_empty() || model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "alias and model are required" })),
        )
            .into_response();
    }
    if state
        .db
        .kv_set("modelAliases", alias, &Value::String(model.to_string()))
        .await
        .is_err()
    {
        return db_unavailable("Failed to save alias");
    }
    state.invalidate_domains(&["models", "v1_models"]).await;
    Json(json!({ "success": true, "alias": alias, "model": model })).into_response()
}

pub async fn delete_alias(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let alias = body.get("alias").and_then(|v| v.as_str()).unwrap_or("").trim();
    if alias.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "alias is required" })),
        )
            .into_response();
    }
    if state.db.kv_delete("modelAliases", alias).await.is_err() {
        return db_unavailable("Failed to delete alias");
    }
    state.invalidate_domains(&["models", "v1_models"]).await;
    Json(json!({ "success": true })).into_response()
}

pub async fn get_disabled(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    let item = match state
        .cache
        .get_or_load(&state.db, "models:disabled", "models", ttl, || async move {
            let rows = db
                .kv_get_all("disabledModels")
                .await
                .map_err(|e| format!("Failed to fetch disabled models: {e}"))?;
            let disabled = normalize_grouped_model_map(rows);
            Ok(json!({ "disabled": disabled }))
        })
        .await
    {
        Ok(i) => i,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/disabled failed");
            return db_unavailable("Failed to fetch disabled models");
        }
    };

    if let Some(alias) = q
        .get("providerAlias")
        .or_else(|| q.get("provider"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let ids = item
            .value
            .get("disabled")
            .and_then(|d| d.get(alias))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return Json(json!({ "ids": ids })).into_response();
    }

    item.to_json_response()
}

pub(crate) async fn mutate_grouped_scope(
    state: &AppState,
    scope: &str,
    provider: &str,
    incoming: Vec<String>,
    mode: &str,
) -> Result<Vec<String>, ()> {
    let all_rows = state.db.kv_get_all(scope).await.map_err(|_| ())?;
    let grouped = normalize_grouped_model_map(all_rows.clone());
    let existing: Vec<String> = grouped
        .get(provider)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let next: Vec<String> = match mode {
        "disable" | "add" => {
            let mut set: BTreeSet<String> = existing.into_iter().collect();
            for m in incoming {
                let m = m.trim();
                if !m.is_empty() {
                    set.insert(m.to_string());
                }
            }
            set.into_iter().collect()
        }
        "enable" | "remove" => {
            let rm: HashSet<String> = incoming.into_iter().collect();
            existing.into_iter().filter(|m| !rm.contains(m)).collect()
        }
        "clear" => Vec::new(),
        _ => incoming,
    };

    // Clean up legacy per-model keys (`provider/modelId`) when enabling/removing/clearing/setting
    let slash_prefix = format!("{provider}/");
    let next_set: HashSet<&str> = next.iter().map(|s| s.as_str()).collect();
    for (k, _) in all_rows {
        if let Some(mid) = k.strip_prefix(&slash_prefix) {
            if !next_set.contains(mid) {
                let _ = state.db.kv_delete(scope, &k).await;
            }
        }
    }

    if next.is_empty() {
        state.db.kv_delete(scope, provider).await.map_err(|_| ())?;
    } else {
        state
            .db
            .kv_set(scope, provider, &json!(next))
            .await
            .map_err(|_| ())?;
    }
    Ok(next)
}

pub async fn update_disabled(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    method: axum::http::Method,
    body_bytes: axum::body::Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let provider_owned = body
        .get("provider")
        .or_else(|| body.get("providerAlias"))
        .and_then(|v| v.as_str())
        .or_else(|| q.get("providerAlias").or_else(|| q.get("provider")).map(|s| s.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let Some(provider) = provider_owned else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "provider is required" })),
        )
            .into_response();
    };

    let mut incoming: Vec<String> = body
        .get("models")
        .or_else(|| body.get("ids"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if incoming.is_empty() {
        if let Some(q_id) = q.get("id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            incoming.push(q_id.to_string());
        }
    }

    let mode = if let Some(act) = body.get("action").and_then(|v| v.as_str()) {
        act
    } else if method == axum::http::Method::DELETE {
        if incoming.is_empty() { "clear" } else { "enable" }
    } else if body.get("ids").is_some() {
        "disable"
    } else {
        "set"
    };

    let next = match mutate_grouped_scope(&state, "disabledModels", &provider, incoming, mode).await {
        Ok(n) => n,
        Err(_) => return db_unavailable("Failed to update disabled models"),
    };
    state
        .invalidate_domains(&["models", "v1_models", "availability"])
        .await;
    Json(json!({ "success": true, "provider": provider, "models": next })).into_response()
}

pub async fn get_blocks(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:blocks", "models", ttl, || async move {
            let rows = db
                .kv_get_all("modelBlocks")
                .await
                .map_err(|e| format!("Failed to fetch blocked models: {e}"))?;
            let blocked = normalize_grouped_model_map(rows);
            Ok(json!({ "blocked": blocked }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/blocks failed");
            db_unavailable("Failed to fetch blocked models")
        }
    }
}

pub async fn update_blocks(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    method: axum::http::Method,
    body_bytes: axum::body::Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let provider_owned = body
        .get("provider")
        .or_else(|| body.get("providerAlias"))
        .and_then(|v| v.as_str())
        .or_else(|| q.get("providerAlias").or_else(|| q.get("provider")).map(|s| s.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let Some(provider) = provider_owned else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "provider is required" })),
        )
            .into_response();
    };

    let mut incoming: Vec<String> = body
        .get("models")
        .or_else(|| body.get("ids"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if incoming.is_empty() {
        if let Some(q_id) = q.get("id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            incoming.push(q_id.to_string());
        }
    }

    let mode = if method == axum::http::Method::DELETE {
        if incoming.is_empty() { "clear" } else { "remove" }
    } else if body.get("ids").is_some() {
        "add"
    } else {
        "set"
    };

    let next = match mutate_grouped_scope(&state, "modelBlocks", &provider, incoming, mode).await {
        Ok(n) => n,
        Err(_) => return db_unavailable("Failed to update blocked models"),
    };
    state
        .invalidate_domains(&["models", "v1_models", "availability"])
        .await;
    Json(json!({ "success": true, "provider": provider, "models": next })).into_response()
}

pub async fn get_custom(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:custom", "models", ttl, || async move {
            let rows = db
                .kv_get_all("customModels")
                .await
                .map_err(|e| format!("Failed to fetch custom models: {e}"))?;
            let models: Vec<Value> = rows
                .into_iter()
                .filter_map(|(k, v)| normalize_custom_entry(&k, v))
                .collect();
            Ok(json!({ "models": models }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/custom failed");
            db_unavailable("Failed to fetch custom models")
        }
    }
}

pub async fn add_custom(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "id is required" })),
        )
            .into_response();
    }
    let provider_alias = body
        .get("providerAlias")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let (kv_key, stored) = if let Some(alias) = provider_alias {
        let kind = body
            .get("type")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("llm");
        let name = body
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let mut obj = body.clone();
        if let Some(m) = obj.as_object_mut() {
            m.insert("providerAlias".into(), Value::String(alias.to_string()));
            m.insert("id".into(), Value::String(id.to_string()));
            m.insert("type".into(), Value::String(kind.to_string()));
            m.insert("name".into(), Value::String(name.to_string()));
        }
        (format!("{alias}|{id}|{kind}"), obj)
    } else {
        (id.to_string(), body.clone())
    };
    if state.db.kv_set("customModels", &kv_key, &stored).await.is_err() {
        return db_unavailable("Failed to save custom model");
    }
    state.invalidate_domains(&["models", "v1_models"]).await;
    (
        StatusCode::CREATED,
        Json(json!({ "success": true, "added": true, "model": stored })),
    )
        .into_response()
}

pub async fn delete_custom(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| q.get("id").map(|s| s.as_str()))
        .unwrap_or("")
        .trim();
    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "id is required" })),
        )
            .into_response();
    }
    let provider_alias = body
        .get("providerAlias")
        .and_then(|v| v.as_str())
        .or_else(|| q.get("providerAlias").map(|s| s.as_str()))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let kind = body
        .get("type")
        .and_then(|v| v.as_str())
        .or_else(|| q.get("type").map(|s| s.as_str()))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("llm");
    if let Some(alias) = provider_alias {
        let _ = state
            .db
            .kv_delete("customModels", &format!("{alias}|{id}|{kind}"))
            .await;
    }
    if state.db.kv_delete("customModels", id).await.is_err() {
        return db_unavailable("Failed to delete custom model");
    }
    state.invalidate_domains(&["models", "v1_models"]).await;
    Json(json!({ "success": true })).into_response()
}

pub async fn get_synced(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let storage_alias = q
        .get("storageAlias")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cache_key = match &storage_alias {
        Some(a) => format!("models:synced:{a}"),
        None => "models:synced:all".to_string(),
    };
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    let alias_filter = storage_alias.clone();

    match state
        .cache
        .get_or_load(&state.db, &cache_key, "models", ttl, || async move {
            let rows = db
                .kv_get_all("syncedModels")
                .await
                .map_err(|e| format!("Failed to fetch synced models: {e}"))?;
            let mut models: Vec<Value> = Vec::new();
            let mut index_by_full: HashMap<String, usize> = HashMap::new();

            for (kv_key, kv_val) in rows {
                let mut push_entry = |item: &Value, alias: &str| {
                    let Some(mut entry) = normalize_synced_entry(item, alias) else {
                        return;
                    };
                    if let Some(ref target_alias) = alias_filter {
                        if entry.get("storageAlias").and_then(|v| v.as_str())
                            != Some(target_alias.as_str())
                        {
                            return;
                        }
                    }
                    let full = entry
                        .get("fullModel")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if full.is_empty() {
                        return;
                    }
                    if let Some(&idx) = index_by_full.get(&full) {
                        let manual = entry.get("manual").and_then(|v| v.as_bool()).unwrap_or(false)
                            || models[idx]
                                .get("manual")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                        if let Some(m) = entry.as_object_mut() {
                            m.insert("manual".into(), Value::Bool(manual));
                        }
                        models[idx] = entry;
                    } else {
                        index_by_full.insert(full, models.len());
                        models.push(entry);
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

            Ok(json!({ "models": models }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/synced failed");
            db_unavailable("Failed to fetch synced models")
        }
    }
}

pub async fn get_test_results(
    State(state): State<AppState>,
    Query(q): Query<ProviderQuery>,
) -> Response {
    let provider_filter = q.provider.filter(|s| !s.trim().is_empty());
    let cache_key = match &provider_filter {
        Some(p) => format!("models:test_results:{p}"),
        None => "models:test_results:all".to_string(),
    };
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;

    match state
        .cache
        .get_or_load(&state.db, &cache_key, "models", ttl, || async move {
            let all = db
                .kv_get_all("modelTestResults")
                .await
                .map_err(|e| format!("Failed to fetch test results: {e}"))?;
            let mut results = Map::new();
            let mut bare: HashMap<String, (i32, Value)> = HashMap::new();

            for (key, value) in all {
                if let Some((full_model, kind)) = key.split_once("::") {
                    let kind_lower = kind.trim().to_lowercase();
                    let norm_kind = match kind_lower.as_str() {
                        "chat" => "llm",
                        "websearch" => "search",
                        other => other,
                    };
                    let rank = if norm_kind == "llm" { 2 } else { 0 };
                    results.insert(key.clone(), value.clone());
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

            for (full_model, (_, val)) in bare {
                results.insert(full_model, val);
            }

            if let Some(prefix) = provider_filter {
                let p = format!("{prefix}/");
                results.retain(|k, _| k.starts_with(&p));
            }

            Ok(json!({ "results": results }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/test-results failed");
            db_unavailable("Failed to fetch model test results")
        }
    }
}

pub async fn get_working(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:working", "models", ttl, || async move {
            let all = db
                .kv_get_all("modelTestResults")
                .await
                .map_err(|e| format!("Failed to fetch working models: {e}"))?;
            let working: Vec<String> = all
                .into_iter()
                .filter(|(_, v)| {
                    matches!(
                        v.get("status").and_then(|s| s.as_str()),
                        Some("passed") | Some("ok")
                    )
                })
                .map(|(k, _)| k.split("::").next().unwrap_or(&k).to_string())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            Ok(json!({ "models": working }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/working failed");
            db_unavailable("Failed to fetch working models")
        }
    }
}

pub async fn get_availability(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.health_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:availability", "availability", ttl, || async move {
            let connections = db
                .list_connections()
                .await
                .map_err(|e| format!("Failed to fetch connections for availability: {e}"))?;
            let now_ms = chrono::Utc::now().timestamp_millis();
            let mut models: Vec<Value> = Vec::new();
            let mut available_providers: BTreeSet<String> = BTreeSet::new();

            for conn in connections {
                let provider = conn
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let is_active = conn
                    .get("isActive")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if is_active && !provider.is_empty() {
                    available_providers.insert(provider.clone());
                }
                let conn_id = conn
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let conn_name = conn
                    .get("name")
                    .or_else(|| conn.get("email"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&conn_id)
                    .to_string();
                let last_error = conn.get("lastError").cloned().unwrap_or(Value::Null);

                let mut locks_count = 0usize;
                if let Some(obj) = conn.as_object() {
                    for (k, v) in obj {
                        let Some(locked_raw) = k.strip_prefix("modelLock_") else {
                            continue;
                        };
                        let Some(until_str) = v.as_str() else {
                            continue;
                        };
                        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(until_str) {
                            if dt.timestamp_millis() > now_ms {
                                let model_label = if locked_raw.is_empty() {
                                    "__all"
                                } else {
                                    locked_raw
                                };
                                models.push(json!({
                                    "provider": provider,
                                    "model": model_label,
                                    "status": "cooldown",
                                    "until": until_str,
                                    "connectionId": conn_id,
                                    "connectionName": conn_name,
                                    "lastError": last_error,
                                }));
                                locks_count += 1;
                            }
                        }
                    }
                }

                if locks_count == 0
                    && conn.get("testStatus").and_then(|v| v.as_str()) == Some("unavailable")
                {
                    models.push(json!({
                        "provider": provider,
                        "model": "__all",
                        "status": "unavailable",
                        "connectionId": conn_id,
                        "connectionName": conn_name,
                        "lastError": last_error,
                    }));
                }
            }

            let unavailable_count = models.len();
            let active_list: Vec<String> = available_providers.into_iter().collect();
            Ok(json!({
                "models": models,
                "unavailableCount": unavailable_count,
                "availableProviders": active_list,
            }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/availability failed");
            db_unavailable("Failed to fetch model availability")
        }
    }
}

/// POST /api/models/availability — { action: "clearCooldown", provider, model }
pub async fn availability_action(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let provider = body
        .get("provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");

    if action != "clearCooldown" || provider.is_empty() || model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid request" })),
        )
            .into_response();
    }

    let connections = match state.db.list_connections().await {
        Ok(c) => c,
        Err(_) => return db_unavailable("Failed to load connections"),
    };

    let norm_provider = state.registry.normalize_id(provider);
    let lock_key = format!("modelLock_{model}");
    let mut cleared = 0usize;

    for mut conn in connections {
        let p = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("");
        if p != provider && state.registry.normalize_id(p) != norm_provider {
            continue;
        }
        let has_lock = conn
            .get(&lock_key)
            .map(|v| !v.is_null())
            .unwrap_or(false);
        let is_unavail = conn.get("testStatus").and_then(|v| v.as_str()) == Some("unavailable");
        if !has_lock && !is_unavail {
            continue;
        }
        if let Some(obj) = conn.as_object_mut() {
            if obj.contains_key(&lock_key) {
                obj.insert(lock_key.clone(), Value::Null);
            }
            if is_unavail {
                obj.insert("testStatus".into(), Value::String("active".into()));
                obj.insert("lastError".into(), Value::Null);
                obj.insert("lastErrorAt".into(), Value::Null);
                obj.insert("backoffLevel".into(), json!(0));
            }
            obj.insert("updatedAt".into(), Value::String(chrono::Utc::now().to_rfc3339()));
        }
        if state.db.upsert_connection(&conn).await.is_err() {
            return db_unavailable("Failed to clear cooldown");
        }
        cleared += 1;
    }

    if cleared > 0 {
        state
            .notify_connection_change("cooldown-cleared", None, Some(provider))
            .await;
    }
    Json(json!({ "ok": true, "cleared": cleared })).into_response()
}

