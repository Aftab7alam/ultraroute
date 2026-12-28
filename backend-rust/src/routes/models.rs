use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Deserialize)]
pub struct ProviderQuery {
    #[serde(default)]
    provider: Option<String>,
}

async fn kv_as_map(state: &AppState, scope: &str) -> Map<String, Value> {
    state
        .db
        .kv_get_all(scope)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

pub async fn get_models(State(state): State<AppState>) -> Response {
    let aliases = kv_as_map(&state, "modelAliases").await;
    let custom: Vec<Value> = state
        .db
        .kv_get_all("customModels")
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(_, v)| v)
        .collect();
    let disabled = kv_as_map(&state, "disabledModels").await;
    let blocked = kv_as_map(&state, "modelBlocks").await;
    Json(json!({
        "aliases": aliases,
        "customModels": custom,
        "disabled": disabled,
        "blocked": blocked,
    }))
    .into_response()
}

pub async fn get_aliases(State(state): State<AppState>) -> Response {
    Json(json!({ "aliases": kv_as_map(&state, "modelAliases").await })).into_response()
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
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save alias" })),
        )
            .into_response();
    }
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
    let _ = state.db.kv_delete("modelAliases", alias).await;
    Json(json!({ "success": true })).into_response()
}

pub async fn get_disabled(State(state): State<AppState>) -> Response {
    Json(json!({ "disabled": kv_as_map(&state, "disabledModels").await })).into_response()
}

pub async fn update_disabled(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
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

    let existing: Vec<String> = state
        .db
        .kv_get("disabledModels", &provider)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let next: Vec<String> = match mode {
        "disable" | "add" => {
            let mut set: std::collections::BTreeSet<String> = existing.into_iter().collect();
            for m in incoming {
                set.insert(m);
            }
            set.into_iter().collect()
        }
        "enable" | "remove" => {
            let rm: std::collections::HashSet<String> = incoming.into_iter().collect();
            existing.into_iter().filter(|m| !rm.contains(m)).collect()
        }
        "clear" => Vec::new(),
        _ => incoming,
    };

    if next.is_empty() {
        let _ = state.db.kv_delete("disabledModels", &provider).await;
    } else if state
        .db
        .kv_set("disabledModels", &provider, &json!(next))
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update disabled models" })),
        )
            .into_response();
    }
    Json(json!({ "success": true, "provider": provider, "models": next })).into_response()
}

pub async fn get_blocks(State(state): State<AppState>) -> Response {
    Json(json!({ "blocked": kv_as_map(&state, "modelBlocks").await })).into_response()
}

pub async fn update_blocks(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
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

    let existing: Vec<String> = state
        .db
        .kv_get("modelBlocks", &provider)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let next: Vec<String> = match mode {
        "add" => {
            let mut set: std::collections::BTreeSet<String> = existing.into_iter().collect();
            for m in incoming {
                set.insert(m);
            }
            set.into_iter().collect()
        }
        "remove" => {
            let rm: std::collections::HashSet<String> = incoming.into_iter().collect();
            existing.into_iter().filter(|m| !rm.contains(m)).collect()
        }
        "clear" => Vec::new(),
        _ => incoming,
    };

    if next.is_empty() {
        let _ = state.db.kv_delete("modelBlocks", &provider).await;
    } else if state.db.kv_set("modelBlocks", &provider, &json!(next)).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update blocked models" })),
        )
            .into_response();
    }
    Json(json!({ "success": true, "provider": provider, "models": next })).into_response()
}

pub async fn get_custom(State(state): State<AppState>) -> Response {
    let models: Vec<Value> = state
        .db
        .kv_get_all("customModels")
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(_, v)| v)
        .collect();
    Json(json!({ "models": models })).into_response()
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
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save custom model" })),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(json!({ "success": true, "added": true, "model": stored })),
    )
        .into_response()
}

pub async fn delete_custom(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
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
    let _ = state.db.kv_delete("customModels", id).await;
    Json(json!({ "success": true })).into_response()
}

pub async fn get_synced(State(state): State<AppState>) -> Response {
    Json(json!({ "synced": kv_as_map(&state, "syncedModels").await })).into_response()
}

pub async fn get_test_results(
    State(state): State<AppState>,
    Query(q): Query<ProviderQuery>,
) -> Response {
    let all = state
        .db
        .kv_get_all("modelTestResults")
        .await
        .unwrap_or_default();
    let mut results = Map::new();
    let mut bare: std::collections::HashMap<String, (i32, Value)> =
        std::collections::HashMap::new();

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

    if let Some(prefix) = q.provider.filter(|s| !s.is_empty()) {
        let p = format!("{prefix}/");
        results.retain(|k, _| k.starts_with(&p));
    }

    Json(json!({ "results": results })).into_response()
}

pub async fn get_working(State(state): State<AppState>) -> Response {
    let all = kv_as_map(&state, "modelTestResults").await;
    let working: Vec<String> = all
        .into_iter()
        .filter(|(_, v)| matches!(v.get("status").and_then(|s| s.as_str()), Some("passed") | Some("ok")))
        .map(|(k, _)| k.split("::").next().unwrap_or(&k).to_string())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    Json(json!({ "models": working })).into_response()
}

pub async fn get_availability(State(state): State<AppState>) -> Response {
    let connections = state.db.list_connections().await.unwrap_or_default();
    let active_providers: Vec<String> = connections
        .into_iter()
        .filter(|c| c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true))
        .filter_map(|c| c.get("provider").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    Json(json!({ "availableProviders": active_providers })).into_response()
}
