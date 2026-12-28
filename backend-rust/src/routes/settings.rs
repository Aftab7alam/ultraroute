use crate::safety::sanitize_settings_json;
use crate::state::AppState;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

fn no_store_json(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn get_settings(State(state): State<AppState>) -> Response {
    let settings = match state.db.get_settings().await {
        Ok(s) => s,
        Err(_) => {
            return no_store_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Failed to fetch settings" }),
            );
        }
    };
    let (mut safe, has_password, _) = sanitize_settings_json(&settings);
    let init_pw = state.config.initial_password.is_some();
    if let Some(map) = safe.as_object_mut() {
        map.insert(
            "enableRequestLogs".to_string(),
            Value::Bool(state.config.enable_request_logs),
        );
        map.insert(
            "enableTranslator".to_string(),
            Value::Bool(state.config.enable_translator),
        );
        map.insert("hasPassword".to_string(), Value::Bool(has_password));
        map.insert("initialPasswordConfigured".to_string(), Value::Bool(init_pw));
        map.insert(
            "passwordConfigured".to_string(),
            Value::Bool(has_password || init_pw),
        );
    }
    no_store_json(StatusCode::OK, safe)
}

pub async fn patch_settings(State(state): State<AppState>, Json(mut body): Json<Value>) -> Response {
    let mut current = match state.db.get_settings().await {
        Ok(s) => s,
        Err(_) => {
            return no_store_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Failed to read settings" }),
            );
        }
    };

    let Some(incoming) = body.as_object_mut() else {
        return no_store_json(StatusCode::BAD_REQUEST, json!({ "error": "Invalid JSON body" }));
    };

    if let Some(new_pw) = incoming
        .remove("newPassword")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
    {
        let current_pw_input = incoming
            .remove("currentPassword")
            .and_then(|v| v.as_str().map(|s| s.to_string()));
        if let Some(existing_hash) = current
            .get("password")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let Some(ref provided) = current_pw_input else {
                return no_store_json(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Current password required" }),
                );
            };
            if !bcrypt::verify(provided, existing_hash).unwrap_or(false) {
                return no_store_json(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "Invalid current password" }),
                );
            }
        }
        match bcrypt::hash(&new_pw, 10) {
            Ok(hashed) => {
                incoming.insert("password".to_string(), Value::String(hashed));
            }
            Err(_) => {
                return no_store_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "Failed to hash password" }),
                );
            }
        }
    } else {
        incoming.remove("currentPassword");
    }

    if let Some(secret_val) = incoming.get("oidcClientSecret") {
        let empty = secret_val
            .as_str()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        if empty {
            incoming.remove("oidcClientSecret");
        }
    }

    if let Some(curr_map) = current.as_object_mut() {
        for (k, v) in incoming.iter() {
            curr_map.insert(k.clone(), v.clone());
        }
    }

    if state.db.save_settings(&current).await.is_err() {
        return no_store_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "Failed to update settings" }),
        );
    }

    let (safe, _, _) = sanitize_settings_json(&current);
    no_store_json(StatusCode::OK, safe)
}

pub async fn require_login(State(state): State<AppState>) -> Json<Value> {
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let required = settings
        .get("requireLogin")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Json(json!({ "requireLogin": required }))
}
