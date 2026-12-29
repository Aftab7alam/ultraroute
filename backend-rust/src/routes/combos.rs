use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const VALID_STRATEGIES: &[&str] = &[
    "priority",
    "fill-first",
    "round-robin",
    "least-used",
    "lkgp",
    "fastest",
    "free-first",
    "random",
];

fn normalize_strategy(s: &str) -> Option<&'static str> {
    if s == "fallback" {
        return Some("priority");
    }
    VALID_STRATEGIES.iter().copied().find(|v| *v == s)
}

fn is_valid_combo_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

fn validate_cycle(combos: &[Value], proposed_id: Option<&str>, proposed_name: &str, models: &[String]) -> Option<String> {
    let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
    for c in combos {
        if let (Some(id), Some(name)) = (
            c.get("id").and_then(|v| v.as_str()),
            c.get("name").and_then(|v| v.as_str()),
        ) {
            if proposed_id == Some(id) {
                continue;
            }
            let list: Vec<String> = c
                .get("models")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            by_name.insert(name.to_string(), list);
        }
    }
    by_name.insert(proposed_name.to_string(), models.to_vec());

    let mut active = HashSet::new();
    let mut visited = HashSet::new();

    fn dfs(
        node: &str,
        by_name: &HashMap<String, Vec<String>>,
        active: &mut HashSet<String>,
        visited: &mut HashSet<String>,
    ) -> Option<String> {
        if active.contains(node) {
            return Some(format!("Combo reference cycle detected at \"{node}\""));
        }
        if visited.contains(node) {
            return None;
        }
        let Some(children) = by_name.get(node) else {
            return None;
        };
        active.insert(node.to_string());
        for child in children {
            if !child.contains('/') && by_name.contains_key(child) {
                if let Some(err) = dfs(child, by_name, active, visited) {
                    return Some(err);
                }
            }
        }
        active.remove(node);
        visited.insert(node.to_string());
        None
    }

    dfs(proposed_name, &by_name, &mut active, &mut visited)
}

pub async fn list_combos(State(state): State<AppState>) -> Response {
    match state.db.list_combos().await {
        Ok(combos) => Json(json!({ "combos": combos })).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch combos" })),
        )
            .into_response(),
    }
}

pub async fn get_combo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_combo_by_id(&id).await {
        Ok(Some(combo)) => Json(combo).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Combo not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch combo" })),
        )
            .into_response(),
    }
}

pub async fn create_combo(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Name is required" })),
        )
            .into_response();
    }
    if !is_valid_combo_name(name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Name can only contain letters, numbers, -, _ and ." })),
        )
            .into_response();
    }
    let models: Vec<String> = match body.get("models").and_then(|v| v.as_array()) {
        Some(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Models must be an array of non-empty strings" })),
                    )
                        .into_response();
                };
                if s.trim().is_empty() {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Models must be an array of non-empty strings" })),
                    )
                        .into_response();
                }
                out.push(s.to_string());
            }
            out
        }
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Models must be an array of non-empty strings" })),
            )
                .into_response();
        }
    };

    let strategy = match body.get("strategy").and_then(|v| v.as_str()) {
        Some(s) => match normalize_strategy(s) {
            Some(norm) => norm,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("Strategy must be one of: {}", VALID_STRATEGIES.join(", ")) })),
                )
                    .into_response();
            }
        },
        None => "priority",
    };

    let step_count = match body.get("stepCount") {
        Some(v) => match v.as_i64() {
            Some(n) if n >= 1 => n,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "stepCount must be a positive integer" })),
                )
                    .into_response();
            }
        },
        None => 1,
    };

    if matches!(state.db.get_combo_by_name(name).await, Ok(Some(_))) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Combo name already exists" })),
        )
            .into_response();
    }

    let existing_combos = state.db.list_combos().await.unwrap_or_default();
    if let Some(cycle_err) = validate_cycle(&existing_combos, None, name, &models) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": cycle_err }))).into_response();
    }

    let now = chrono::Utc::now().to_rfc3339();
    let combo = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "name": name,
        "kind": body.get("kind").and_then(|v| v.as_str()),
        "models": models,
        "strategy": strategy,
        "stepCount": step_count,
        "createdAt": now,
        "updatedAt": now,
    });

    if state.db.upsert_combo(&combo).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to create combo" })),
        )
            .into_response();
    }

    state.invalidate_domains(&["combos", "v1_models"]).await;
    (StatusCode::CREATED, Json(combo)).into_response()
}

pub async fn update_combo(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut existing = match state.db.get_combo_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Combo not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to update combo" })),
            )
                .into_response();
        }
    };

    if let Some(s) = body.get("strategy").and_then(|v| v.as_str()) {
        let Some(norm) = normalize_strategy(s) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Strategy must be one of: {}", VALID_STRATEGIES.join(", ")) })),
            )
                .into_response();
        };
        existing["strategy"] = Value::String(norm.to_string());
    }
    if let Some(name) = body.get("name").and_then(|v| v.as_str()) {
        if !is_valid_combo_name(name) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Name can only contain letters, numbers, -, _ and ." })),
            )
                .into_response();
        }
        existing["name"] = Value::String(name.to_string());
    }
    if let Some(models) = body.get("models") {
        if !models.is_array() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Models must be an array of non-empty strings" })),
            )
                .into_response();
        }
        existing["models"] = models.clone();
    }
    if let Some(kind) = body.get("kind") {
        existing["kind"] = kind.clone();
    }
    if let Some(step) = body.get("stepCount").and_then(|v| v.as_i64()) {
        if step < 1 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "stepCount must be a positive integer" })),
            )
                .into_response();
        }
        existing["stepCount"] = json!(step);
    }

    let next_name = existing["name"].as_str().unwrap_or("").to_string();
    let next_models: Vec<String> = existing["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let all = state.db.list_combos().await.unwrap_or_default();
    if let Some(cycle_err) = validate_cycle(&all, Some(&id), &next_name, &next_models) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": cycle_err }))).into_response();
    }

    existing["updatedAt"] = Value::String(chrono::Utc::now().to_rfc3339());
    if state.db.upsert_combo(&existing).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update combo" })),
        )
            .into_response();
    }
    state.invalidate_domains(&["combos", "v1_models"]).await;
    Json(existing).into_response()
}

pub async fn delete_combo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_combo(&id).await {
        Ok(true) => {
            state.invalidate_domains(&["combos", "v1_models"]).await;
            Json(json!({ "success": true })).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Combo not found" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to delete combo" })),
        )
            .into_response(),
    }
}

/// Safely remove selected target indices from a combo using optimistic concurrency (`expectedUpdatedAt`).
pub async fn remove_targets(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut combo = match state.db.get_combo_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Combo not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to read combo" })),
            )
                .into_response();
        }
    };

    if let Some(expected) = body.get("expectedUpdatedAt").and_then(|v| v.as_str()) {
        let actual = combo.get("updatedAt").and_then(|v| v.as_str()).unwrap_or("");
        if expected != actual {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Combo was modified concurrently; refresh and retry." })),
            )
                .into_response();
        }
    }

    if body.get("force").and_then(|v| v.as_bool()) == Some(true) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "force removal is disabled; only confirmed model failures (deprecated or not_found) from a fresh combo test may be removed."
            })),
        )
            .into_response();
    }

    let indices: HashSet<usize> = body
        .get("targetIndices")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect()
        })
        .unwrap_or_default();

    if indices.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "targetIndices must be a non-empty array of integers" })),
        )
            .into_response();
    }

    let current_models: Vec<Value> = combo
        .get("models")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for idx in &indices {
        if *idx >= current_models.len() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Invalid target index: {idx}") })),
            )
                .into_response();
        }
    }

    // Never allow bypassing inconclusive-target protection: every removed target must
    // come from a fresh combo test result matching the current combo updatedAt and must
    // be a top-level confirmed model failure (deprecated or not_found).
    let mut last_test = match state.db.kv_get("comboTestResults", &id).await {
        Ok(Some(res)) => res,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "No combo test result found. Run a combo test before removing failed targets."
                })),
            )
                .into_response();
        }
    };

    let actual_updated_at = combo.get("updatedAt").and_then(|v| v.as_str()).unwrap_or("");
    let tested_updated_at = last_test.get("comboUpdatedAt").and_then(|v| v.as_str()).unwrap_or("");
    let flagged_stale = last_test.get("isStale").and_then(|v| v.as_bool()).unwrap_or(false);
    if flagged_stale
        || (!actual_updated_at.is_empty()
            && (tested_updated_at.is_empty() || tested_updated_at != actual_updated_at))
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "Saved combo test result is stale because the combo changed. Re-run the combo test before removing targets."
            })),
        )
            .into_response();
    }

    let targets = last_test
        .get("targets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for idx in &indices {
        let matched: Vec<&Value> = targets
            .iter()
            .filter(|t| t.get("index").and_then(|v| v.as_u64()).map(|n| n as usize) == Some(*idx))
            .collect();
        if matched.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("Target index {idx} has no test result in the latest combo test and cannot be removed as a confirmed failure.")
                })),
            )
                .into_response();
        }
        let all_confirmed = matched.iter().all(|t| {
            let code = t.get("errorCode").and_then(|v| v.as_str()).unwrap_or("");
            let ok = t.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let is_nested = t.get("isNested").and_then(|v| v.as_bool()).unwrap_or(false);
            !ok && !is_nested && crate::routes::combos_test::is_confirmed_model_failure(code)
        });
        if !all_confirmed {
            let sample_status = matched
                .first()
                .map(|t| {
                    if t.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                        "ok"
                    } else if t.get("isNested").and_then(|v| v.as_bool()).unwrap_or(false) {
                        "nested"
                    } else {
                        t.get("errorCode").and_then(|v| v.as_str()).unwrap_or("unknown")
                    }
                })
                .unwrap_or("unknown");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Target index {idx} is inconclusive, passing, or nested (status: {sample_status}) and cannot be removed as a confirmed failure."
                    )
                })),
            )
                .into_response();
        }
    }

    let undo_snapshot = json!({
        "comboId": id,
        "models": current_models,
        "previousUpdatedAt": combo.get("updatedAt").cloned().unwrap_or(Value::Null),
    });
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for (idx, item) in current_models.into_iter().enumerate() {
        if indices.contains(&idx) {
            removed.push(item);
        } else {
            kept.push(item);
        }
    }

    combo["models"] = Value::Array(kept);
    combo["updatedAt"] = Value::String(chrono::Utc::now().to_rfc3339());
    if state.db.upsert_combo(&combo).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to remove targets from combo" })),
        )
            .into_response();
    }

    // Mark saved combo test result stale so reviewers must re-test before another removal.
    last_test["isStale"] = Value::Bool(true);
    let _ = state.db.kv_set("comboTestResults", &id, &last_test).await;
    state.invalidate_domains(&["combos", "v1_models"]).await;

    Json(json!({
        "combo": combo,
        "removed": removed,
        "removedCount": removed.len(),
        "undoSnapshot": undo_snapshot,
    }))
    .into_response()
}

pub async fn combos_health(State(state): State<AppState>) -> Response {
    let combos = state.db.list_combos().await.unwrap_or_default();
    let test_rows = state.db.kv_get_all("comboTestResults").await.unwrap_or_default();
    let results: serde_json::Map<String, Value> = test_rows.into_iter().collect();
    let health: Vec<Value> = combos
        .into_iter()
        .map(|c| {
            let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let last = results.get(&id).cloned().unwrap_or(Value::Null);
            json!({
                "comboId": id,
                "name": c.get("name").cloned().unwrap_or(Value::Null),
                "strategy": c.get("strategy").cloned().unwrap_or(Value::String("priority".into())),
                "targetCount": c.get("models").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                "lastTest": last,
            })
        })
        .collect();
    Json(json!({ "combos": health })).into_response()
}
