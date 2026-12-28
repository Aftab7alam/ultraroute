use crate::auth::{
    build_session_cookie, clear_session_cookie, client_ip, constant_time_eq_str,
    create_session_token, extract_dashboard_token, should_use_secure_cookie, verify_session_token,
};
use crate::state::AppState;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

const RESET_HINT: &str =
    "Forgot password? Restore access from the host by updating the dashboard authentication settings.";

pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Json<serde_json::Value> {
    let initial_pw_configured = state.config.initial_password.is_some();
    let session = extract_dashboard_token(&headers)
        .and_then(|t| verify_session_token(&state.config.jwt_secret, &t));

    match state.db.get_settings().await {
        Ok(settings) => {
            let require_login = settings
                .get("requireLogin")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let auth_mode = settings
                .get("authMode")
                .and_then(|v| v.as_str())
                .unwrap_or("password");
            let has_password = settings
                .get("password")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            let oidc_configured = settings
                .get("oidcIssuerUrl")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
                && settings
                    .get("oidcClientId")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                && settings
                    .get("oidcClientSecret")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
            let oidc_label = settings
                .get("oidcLoginLabel")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("Sign in with OIDC");

            let oidc_login = session.as_ref().and_then(|s| s.oidc).unwrap_or(false);
            let oidc_name = session
                .as_ref()
                .and_then(|s| s.oidc_name.as_deref())
                .filter(|s| !s.trim().is_empty());
            let oidc_email = session
                .as_ref()
                .and_then(|s| s.oidc_email.as_deref())
                .filter(|s| !s.trim().is_empty());
            let display_name = oidc_name
                .or(oidc_email)
                .unwrap_or(if oidc_login { "OIDC user" } else { "Password user" });

            Json(json!({
                "requireLogin": require_login,
                "authMode": auth_mode,
                "oidcConfigured": oidc_configured,
                "oidcLoginLabel": oidc_label,
                "hasPassword": has_password,
                "initialPasswordConfigured": initial_pw_configured,
                "passwordConfigured": has_password || initial_pw_configured,
                "displayName": display_name,
                "loginMethod": if oidc_login { "OIDC" } else { "Password" },
                "oidcName": oidc_name,
                "oidcEmail": oidc_email,
                "oidcLogin": oidc_login,
                "isLoggedIn": session.is_some(),
            }))
        }
        Err(_) => Json(json!({
            "requireLogin": true,
            "authMode": "password",
            "oidcConfigured": false,
            "oidcLoginLabel": "Sign in with OIDC",
            "hasPassword": false,
            "initialPasswordConfigured": initial_pw_configured,
            "passwordConfigured": initial_pw_configured,
            "displayName": "Password user",
            "loginMethod": "Password",
            "oidcName": null,
            "oidcEmail": null,
            "oidcLogin": false,
            "isLoggedIn": false,
        })),
    }
}

#[derive(Deserialize)]
pub struct LoginPayload {
    #[serde(default)]
    password: String,
}

pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<LoginPayload>,
) -> Response {
    let ip = client_ip(&headers);
    if let Some(retry_after) = state.login_limiter.check_lock(&ip) {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!("Too many failed attempts. Try again in {retry_after}s."),
                "retryAfter": retry_after,
                "resetHint": RESET_HINT,
            })),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
        return resp;
    }

    let settings = match state.db.get_settings().await {
        Ok(s) => s,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Database unavailable" })),
            )
                .into_response();
        }
    };

    let stored_hash = settings.get("password").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let is_valid = if let Some(hash) = stored_hash {
        bcrypt::verify(&payload.password, hash).unwrap_or(false)
    } else if let Some(ref initial) = state.config.initial_password {
        constant_time_eq_str(&payload.password, initial)
    } else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "Dashboard password is not configured. Set INITIAL_PASSWORD or configure a password locally."
            })),
        )
            .into_response();
    };

    if is_valid {
        state.login_limiter.record_success(&ip);
        let token = match create_session_token(&state.config.jwt_secret) {
            Ok(t) => t,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Session creation failed" })),
                )
                    .into_response();
            }
        };
        let secure = should_use_secure_cookie(&headers, state.config.auth_cookie_secure);
        let cookie = build_session_cookie(&token, secure);
        let mut resp = Json(json!({ "success": true, "token": token })).into_response();
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().insert(header::SET_COOKIE, v);
        }
        return resp;
    }

    let (remaining, locked_for) = state.login_limiter.record_fail(&ip);
    if let Some(retry_after) = locked_for {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!("Too many failed attempts. Try again in {retry_after}s."),
                "retryAfter": retry_after,
                "resetHint": RESET_HINT,
            })),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
        return resp;
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": format!("Invalid password. {remaining} attempt(s) left before lockout."),
            "remainingBeforeLock": remaining,
        })),
    )
        .into_response()
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let secure = should_use_secure_cookie(&headers, state.config.auth_cookie_secure);
    let cookie = clear_session_cookie(secure);
    let mut resp = Json(json!({ "success": true })).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}
