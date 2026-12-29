//! Native Rust OIDC authentication (discovery, PKCE S256, state/nonce validation, callback)
//! and token-import OAuth endpoints (Codex, Cursor, Kiro).

use crate::auth::{build_session_cookie, constant_time_eq_str, should_use_secure_cookie, SessionClaims};
use crate::safety::{redact_secrets, sanitize_connection_json, validate_external_url};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

fn random_b64url(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn public_origin(headers: &HeaderMap, port: u16) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("http").trim())
        .unwrap_or("http");
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("").trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    format!("{proto}://{host}")
}

fn get_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

async fn fetch_oidc_discovery(state: &AppState, issuer: &str) -> Result<Value, String> {
    let trimmed = issuer.trim().trim_end_matches('/');
    let url = if trimmed.ends_with("/.well-known/openid-configuration") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/.well-known/openid-configuration")
    };
    validate_external_url(&url, state.config.allow_private_upstreams)?;
    let resp = state
        .http_client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("OIDC discovery failed: {}", redact_secrets(&e.to_string())))?;
    if !resp.status().is_success() {
        return Err(format!("OIDC discovery returned HTTP {}", resp.status().as_u16()));
    }
    resp.json::<Value>()
        .await
        .map_err(|_| "Invalid OIDC discovery JSON".to_string())
}

fn url_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// GET /api/auth/oidc/start
pub async fn oidc_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = public_origin(&headers, state.config.port);
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let issuer = settings.get("oidcIssuerUrl").and_then(|v| v.as_str()).unwrap_or("").trim();
    let client_id = settings.get("oidcClientId").and_then(|v| v.as_str()).unwrap_or("").trim();
    let client_secret = settings.get("oidcClientSecret").and_then(|v| v.as_str()).unwrap_or("").trim();
    let scopes = settings
        .get("oidcScopes")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("openid profile email");

    if issuer.is_empty() || client_id.is_empty() || client_secret.is_empty() {
        return Redirect::temporary(&format!("{origin}/login?error=oidc_not_configured")).into_response();
    }

    let discovery = match fetch_oidc_discovery(&state, issuer).await {
        Ok(d) => d,
        Err(e) => {
            return Redirect::temporary(&format!("{origin}/login?error={}", url_encode(&e))).into_response();
        }
    };
    let Some(auth_ep) = discovery.get("authorization_endpoint").and_then(|v| v.as_str()) else {
        return Redirect::temporary(&format!("{origin}/login?error=oidc_missing_auth_endpoint")).into_response();
    };

    let state_tok = random_b64url(24);
    let nonce = random_b64url(24);
    let verifier = random_b64url(32);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let redirect_uri = format!("{origin}/api/auth/oidc/callback");

    let auth_url = format!(
        "{auth_ep}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
        url_encode(client_id),
        url_encode(&redirect_uri),
        url_encode(scopes),
        url_encode(&state_tok),
        url_encode(&nonce),
        url_encode(&challenge),
    );

    let secure = if origin.starts_with("https://") { "; Secure" } else { "" };
    let mut resp = Redirect::temporary(&auth_url).into_response();
    for (k, v) in [
        ("oidc_state", state_tok),
        ("oidc_nonce", nonce),
        ("oidc_code_verifier", verifier),
    ] {
        let cookie = format!("{k}={v}; HttpOnly; SameSite=Lax; Path=/; Max-Age=600{secure}");
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
    }
    resp
}

/// GET /api/auth/oidc/callback
pub async fn oidc_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let origin = public_origin(&headers, state.config.port);
    let clear_cookies = |resp: &mut Response| {
        for k in ["oidc_state", "oidc_nonce", "oidc_code_verifier"] {
            let c = format!("{k}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0");
            if let Ok(hv) = HeaderValue::from_str(&c) {
                resp.headers_mut().append(header::SET_COOKIE, hv);
            }
        }
    };

    if let Some(err) = q.get("error") {
        let mut r = Redirect::temporary(&format!("{origin}/login?error={}", url_encode(err))).into_response();
        clear_cookies(&mut r);
        return r;
    }
    let (Some(code), Some(req_state)) = (q.get("code"), q.get("state")) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_missing_code")).into_response();
        clear_cookies(&mut r);
        return r;
    };
    let (Some(stored_state), Some(stored_nonce), Some(verifier)) = (
        get_cookie(&headers, "oidc_state"),
        get_cookie(&headers, "oidc_nonce"),
        get_cookie(&headers, "oidc_code_verifier"),
    ) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_invalid_state")).into_response();
        clear_cookies(&mut r);
        return r;
    };
    if !constant_time_eq_str(&stored_state, req_state) {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_invalid_state")).into_response();
        clear_cookies(&mut r);
        return r;
    }

    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let issuer = settings.get("oidcIssuerUrl").and_then(|v| v.as_str()).unwrap_or("").trim();
    let client_id = settings.get("oidcClientId").and_then(|v| v.as_str()).unwrap_or("").trim();
    let client_secret = settings.get("oidcClientSecret").and_then(|v| v.as_str()).unwrap_or("").trim();
    if issuer.is_empty() || client_id.is_empty() || client_secret.is_empty() {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_not_configured")).into_response();
        clear_cookies(&mut r);
        return r;
    }

    let discovery = match fetch_oidc_discovery(&state, issuer).await {
        Ok(d) => d,
        Err(e) => {
            let mut r = Redirect::temporary(&format!("{origin}/login?error={}", url_encode(&e))).into_response();
            clear_cookies(&mut r);
            return r;
        }
    };
    let Some(token_ep) = discovery.get("token_endpoint").and_then(|v| v.as_str()) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_missing_token_endpoint")).into_response();
        clear_cookies(&mut r);
        return r;
    };
    if validate_external_url(token_ep, state.config.allow_private_upstreams).is_err() {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_blocked_token_endpoint")).into_response();
        clear_cookies(&mut r);
        return r;
    }

    let redirect_uri = format!("{origin}/api/auth/oidc/callback");
    let token_res = state
        .http_client
        .post(token_ep)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await;

    let token_json: Value = match token_res {
        Ok(r) if r.status().is_success() => r.json().await.unwrap_or_else(|_| json!({})),
        _ => {
            let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_token_exchange_failed")).into_response();
            clear_cookies(&mut r);
            return r;
        }
    };
    let Some(id_token) = token_json.get("id_token").and_then(|v| v.as_str()) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_missing_id_token")).into_response();
        clear_cookies(&mut r);
        return r;
    };

    // Decode ID token payload (came over direct HTTPS back-channel exchange with PKCE + client_secret).
    // Check iss/aud/exp/nonce strictly before issuing a dashboard session cookie.
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_invalid_id_token")).into_response();
        clear_cookies(&mut r);
        return r;
    }
    let Ok(payload_bytes) = URL_SAFE_NO_PAD.decode(parts[1]) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_invalid_id_token")).into_response();
        clear_cookies(&mut r);
        return r;
    };
    let Ok(claims) = serde_json::from_slice::<Value>(&payload_bytes) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_invalid_id_token")).into_response();
        clear_cookies(&mut r);
        return r;
    };

    let now = chrono::Utc::now().timestamp();
    let exp_ok = claims.get("exp").and_then(|v| v.as_i64()).map(|e| e > now).unwrap_or(false);
    let nonce_ok = claims
        .get("nonce")
        .and_then(|v| v.as_str())
        .map(|n| constant_time_eq_str(n, &stored_nonce))
        .unwrap_or(false);
    let aud_ok = match claims.get("aud") {
        Some(Value::String(s)) => s == client_id,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(client_id)),
        _ => false,
    };
    let expected_iss = discovery
        .get("issuer")
        .and_then(|v| v.as_str())
        .unwrap_or(issuer)
        .trim_end_matches('/');
    let iss_ok = claims
        .get("iss")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_end_matches('/') == expected_iss)
        .unwrap_or(false);
    if !exp_ok || !nonce_ok || !aud_ok || !iss_ok {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_claims_invalid")).into_response();
        clear_cookies(&mut r);
        return r;
    }

    let session_claims = SessionClaims {
        authenticated: true,
        oidc: Some(true),
        oidc_name: claims.get("name").or_else(|| claims.get("preferred_username")).and_then(|v| v.as_str()).map(String::from),
        oidc_email: claims.get("email").and_then(|v| v.as_str()).map(String::from),
        iat: now as usize,
        exp: (now + 7 * 86400) as usize,
    };
    let Ok(jwt) = encode(
        &Header::new(Algorithm::HS256),
        &session_claims,
        &EncodingKey::from_secret(state.config.jwt_secret.as_bytes()),
    ) else {
        let mut r = Redirect::temporary(&format!("{origin}/login?error=oidc_session_error")).into_response();
        clear_cookies(&mut r);
        return r;
    };

    let secure = should_use_secure_cookie(&headers, origin.starts_with("https://"));
    let mut resp = Redirect::temporary(&format!("{origin}/dashboard")).into_response();
    clear_cookies(&mut resp);
    let auth_cookie = build_session_cookie(&jwt, secure);
    if let Ok(hv) = HeaderValue::from_str(&auth_cookie) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

/// POST /api/auth/oidc/test
pub async fn oidc_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let issuer = body.get("issuerUrl").or_else(|| settings.get("oidcIssuerUrl")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let client_id = body.get("clientId").or_else(|| settings.get("oidcClientId")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let scopes = body.get("scopes").or_else(|| settings.get("oidcScopes")).and_then(|v| v.as_str()).unwrap_or("openid profile email").trim().to_string();
    if issuer.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Issuer URL is required" }))).into_response();
    }
    if client_id.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Client ID is required" }))).into_response();
    }
    let discovery = match fetch_oidc_discovery(&state, &issuer).await {
        Ok(d) => d,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response(),
    };
    let redirect_uri = format!("{}/api/auth/oidc/callback", public_origin(&headers, state.config.port));
    Json(json!({
        "ok": true,
        "discoveryOk": true,
        "clientSecretTested": false,
        "clientSecretValid": null,
        "issuerUrl": issuer,
        "clientId": client_id,
        "scopes": scopes,
        "redirectUri": redirect_uri,
        "authorizationEndpoint": discovery.get("authorization_endpoint").and_then(|v| v.as_str()).unwrap_or(""),
        "tokenEndpoint": discovery.get("token_endpoint").and_then(|v| v.as_str()).unwrap_or(""),
        "jwksUri": discovery.get("jwks_uri").and_then(|v| v.as_str()).unwrap_or(""),
        "message": "OIDC discovery succeeded."
    }))
    .into_response()
}

/// Shared helper to persist an imported OAuth/token connection safely (never echoes secrets).
async fn save_imported_connection(state: &AppState, provider: &str, name: &str, access_token: Option<&str>, refresh_token: Option<&str>, psd: Value) -> Response {
    let conn_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let obj = json!({
        "id": conn_id,
        "provider": provider,
        "name": name,
        "authType": "oauth",
        "accessToken": access_token,
        "refreshToken": refresh_token,
        "isActive": true,
        "testStatus": "unknown",
        "providerSpecificData": psd,
        "createdAt": now,
        "updatedAt": now,
    });
    match state.db.upsert_connection(&obj).await {
        Ok(()) => {
            state.notify_connection_change("connection_created", Some(&conn_id), Some(provider)).await;
            (StatusCode::CREATED, Json(sanitize_connection_json(obj))).into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save imported connection" }))).into_response(),
    }
}

/// POST /api/oauth/codex/import-token
pub async fn codex_import_token(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let tok = body
        .get("accessToken")
        .or_else(|| body.get("access_token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(access) = tok else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "accessToken is required" }))).into_response();
    };
    let refresh = body.get("refreshToken").or_else(|| body.get("refresh_token")).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    let acct = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    let name = body.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("Codex Imported");
    save_imported_connection(&state, "codex", name, Some(access), refresh, json!({ "accountId": acct })).await
}

/// POST /api/oauth/cursor/import
pub async fn cursor_import(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let tok = body
        .get("accessToken")
        .or_else(|| body.get("token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(access) = tok else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "accessToken is required" }))).into_response();
    };
    let machine_id = body.get("machineId").and_then(|v| v.as_str()).unwrap_or("");
    let name = body.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("Cursor Imported");
    save_imported_connection(&state, "cursor", name, Some(access), None, json!({ "machineId": machine_id })).await
}

/// POST /api/oauth/kiro/import
pub async fn kiro_import(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let refresh = body
        .get("refreshToken")
        .or_else(|| body.get("refresh_token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let access = body
        .get("accessToken")
        .or_else(|| body.get("access_token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if refresh.is_none() && access.is_none() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "refreshToken or accessToken is required" }))).into_response();
    }
    let profile_arn = body.get("profileArn").and_then(|v| v.as_str()).unwrap_or("");
    let name = body.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("Kiro Imported");
    save_imported_connection(&state, "kiro", name, access, refresh, json!({ "profileArn": profile_arn })).await
}
