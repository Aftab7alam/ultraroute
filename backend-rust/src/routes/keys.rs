use crate::auth::{derive_machine_id, generate_api_key_with_machine};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

pub async fn list_keys(State(state): State<AppState>) -> Response {
    match state.db.list_api_keys().await {
        Ok(keys) => Json(json!({ "keys": keys })).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch keys" })),
        )
            .into_response(),
    }
}

pub async fn create_key(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let name = body
        .get("name")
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

    let id = uuid::Uuid::new_v4().to_string();
    let machine_id = derive_machine_id("9router-machine");
    let key = generate_api_key_with_machine(&state.config.api_key_secret, &machine_id);
    let created_at = chrono::Utc::now().to_rfc3339();

    if state
        .db
        .insert_api_key(&id, &key, name, &machine_id, &created_at)
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to create key" })),
        )
            .into_response();
    }

    (
        StatusCode::CREATED,
        Json(json!({
            "key": key,
            "name": name,
            "id": id,
            "machineId": machine_id,
        })),
    )
        .into_response()
}

pub async fn get_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_api_key_by_id(&id).await {
        Ok(Some(k)) => Json(k).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Key not found" }))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch key" })),
        )
            .into_response(),
    }
}

pub async fn update_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let existing = match state.db.get_api_key_by_id(&id).await {
        Ok(Some(k)) => k,
        Ok(None) => {
            return (StatusCode::NOT_FOUND, Json(json!({ "error": "Key not found" }))).into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to update key" })),
            )
                .into_response();
        }
    };

    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| {
            existing
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        });
    let is_active = body
        .get("isActive")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| existing.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true));

    if state.db.update_api_key(&id, &name, is_active).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to update key" })),
        )
            .into_response();
    }

    let mut updated = existing;
    if let Some(m) = updated.as_object_mut() {
        m.insert("name".into(), Value::String(name));
        m.insert("isActive".into(), Value::Bool(is_active));
    }
    Json(updated).into_response()
}

pub async fn delete_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_api_key(&id).await {
        Ok(true) => Json(json!({ "success": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Key not found" }))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to delete key" })),
        )
            .into_response(),
    }
}
