use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

struct OAuthConfig {
    id: &'static str,
    flow_type: &'static str,
    native_in_rust: bool,
    requires_node_fallback: bool,
    authorize_url: Option<&'static str>,
    token_url: Option<&'static str>,
    device_code_url: Option<&'static str>,
    scopes: &'static str,
    note: &'static str,
}

const OAUTH_CONFIGS: &[OAuthConfig] = &[
    OAuthConfig {
        id: "claude",
        flow_type: "authorization_code_pkce",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: Some("https://claude.ai/oauth/authorize"),
        token_url: Some("https://console.anthropic.com/v1/oauth/token"),
        device_code_url: None,
        scopes: "org:create_api_key user:profile user:inference",
        note: "PKCE S256 supported natively; live login requires Anthropic account.",
    },
    OAuthConfig {
        id: "codex",
        flow_type: "authorization_code_pkce",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: Some("https://auth.openai.com/oauth/authorize"),
        token_url: Some("https://auth.openai.com/oauth/token"),
        device_code_url: None,
        scopes: "openid profile email offline_access",
        note: "PKCE and native Rust loopback callback proxy (127.0.0.1:1455) supported.",
    },
    OAuthConfig {
        id: "xai",
        flow_type: "authorization_code_pkce",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: Some("https://auth.x.ai/oauth2/authorize"),
        token_url: Some("https://auth.x.ai/oauth2/token"),
        device_code_url: None,
        scopes: "openid profile email offline_access",
        note: "PKCE, loopback callback proxy (127.0.0.1:56121), and manual-code exchange supported natively.",
    },
    OAuthConfig {
        id: "antigravity",
        flow_type: "authorization_code",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: Some("https://accounts.google.com/o/oauth2/v2/auth"),
        token_url: Some("https://oauth2.googleapis.com/token"),
        device_code_url: None,
        scopes: "openid email profile",
        note: "Native Rust loopback callback proxy (127.0.0.1:51121) and project resolution supported.",
    },
    OAuthConfig {
        id: "iflow",
        flow_type: "authorization_code",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: None,
        token_url: None,
        device_code_url: None,
        scopes: "",
        note: "Cookie import (POST /api/oauth/iflow/cookie) supported natively.",
    },
    OAuthConfig {
        id: "qoder",
        flow_type: "device_code",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: None,
        token_url: None,
        device_code_url: None,
        scopes: "",
        note: "Native Rust PKCE device-token flow and COSY signing.",
    },
    OAuthConfig {
        id: "qwen",
        flow_type: "device_code",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: None,
        token_url: Some("https://chat.qwen.ai/api/v1/oauth2/token"),
        device_code_url: Some("https://chat.qwen.ai/api/v1/oauth2/device/code"),
        scopes: "openid profile email model.completion",
        note: "Device-code flow supported natively with PKCE challenge.",
    },
    OAuthConfig {
        id: "github",
        flow_type: "device_code",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: None,
        token_url: Some("https://github.com/login/oauth/access_token"),
        device_code_url: Some("https://github.com/login/device/code"),
        scopes: "read:user",
        note: "GitHub device-code flow supported natively.",
    },
    OAuthConfig {
        id: "kiro",
        flow_type: "device_code",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: None,
        token_url: None,
        device_code_url: None,
        scopes: "",
        note: "Native Rust AWS SSO device flow, social OAuth, and IDE cache auto-import.",
    },
    OAuthConfig {
        id: "cursor",
        flow_type: "import",
        native_in_rust: true,
        requires_node_fallback: false,
        authorize_url: None,
        token_url: None,
        device_code_url: None,
        scopes: "",
        note: "Native Rust read-only state.vscdb auto-import and manual token import.",
    },
];

fn find_cfg(id: &str) -> Option<&'static OAuthConfig> {
    OAUTH_CONFIGS.iter().find(|c| c.id == id)
}

pub fn generate_pkce_pair() -> (String, String) {
    let mut verifier_bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut verifier_bytes);
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn generate_state() -> String {
    let mut buf = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[derive(Deserialize, Default)]
pub struct ProviderQuery {
    id: Option<String>,
}

/// GET /api/oauth/providers[?id=xxx]
pub async fn list_oauth_providers(
    State(state): State<AppState>,
    Query(q): Query<ProviderQuery>,
) -> Response {
    if let Some(id) = q.id.as_deref() {
        let Some(cfg) = find_cfg(id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("Unknown OAuth provider: {id}") })),
            )
                .into_response();
        };
        let meta = state.registry.get(id);
        return Json(json!({
            "provider": {
                "id": cfg.id,
                "name": meta.map(|m| m.name.clone()).unwrap_or_else(|| cfg.id.to_string()),
                "flowType": cfg.flow_type,
                "nativeInRust": cfg.native_in_rust,
                "requiresNodeFallback": cfg.requires_node_fallback,
                "note": cfg.note,
            }
        }))
        .into_response();
    }

    let list: Vec<Value> = OAUTH_CONFIGS
        .iter()
        .map(|cfg| {
            let meta = state.registry.get(cfg.id);
            json!({
                "id": cfg.id,
                "name": meta.map(|m| m.name.clone()).unwrap_or_else(|| cfg.id.to_string()),
                "alias": meta.map(|m| m.alias.clone()),
                "flowType": cfg.flow_type,
                "nativeInRust": cfg.native_in_rust,
                "requiresNodeFallback": cfg.requires_node_fallback,
                "note": cfg.note,
            })
        })
        .collect();
    Json(json!({ "providers": list })).into_response()
}

/// GET /api/oauth/{provider}/{action} — supports `authorize`, `device-code`, `start-proxy`, `poll-status`, `stop-proxy`.
pub async fn oauth_get_action(
    State(state): State<AppState>,
    Path((provider, action)): Path<(String, String)>,
    Query(raw_q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(cfg) = find_cfg(&provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("Unknown OAuth provider: {provider}") })),
        )
            .into_response();
    };

    match action.as_str() {
        "start-proxy" => {
            return crate::routes::oauth_proxy::start_proxy_handler(state, &provider, &raw_q).await;
        }
        "poll-status" => {
            return crate::routes::oauth_proxy::poll_status_handler(&provider, &raw_q).await;
        }
        "stop-proxy" => {
            return crate::routes::oauth_proxy::stop_proxy_handler(&provider).await;
        }
        "authorize" => {
            let Some(auth_base) = cfg.authorize_url else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("Provider '{provider}' does not use authorization_code flow") })),
                )
                    .into_response();
            };
            let redirect_uri = raw_q
                .get("redirect_uri")
                .cloned()
                .unwrap_or_else(|| "http://localhost:8080/callback".to_string());
            let oauth_state = generate_state();
            let (verifier, challenge) = generate_pkce_pair();
            let client_id = std::env::var(format!("{}_OAUTH_CLIENT_ID", provider.to_ascii_uppercase()))
                .unwrap_or_default();

            if let Ok(mut sessions) = state.oauth_sessions.lock() {
                sessions.insert(
                    oauth_state.clone(),
                    json!({
                        "provider": provider,
                        "redirectUri": redirect_uri,
                        "codeVerifier": verifier,
                        "createdAt": chrono::Utc::now().timestamp(),
                    }),
                );
            }

            let mut url = url::Url::parse(auth_base).expect("static oauth url");
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("response_type", "code");
                if !client_id.is_empty() {
                    pairs.append_pair("client_id", &client_id);
                }
                pairs.append_pair("redirect_uri", &redirect_uri);
                pairs.append_pair("state", &oauth_state);
                if !cfg.scopes.is_empty() {
                    pairs.append_pair("scope", cfg.scopes);
                }
                if cfg.flow_type == "authorization_code_pkce" {
                    pairs.append_pair("code_challenge", &challenge);
                    pairs.append_pair("code_challenge_method", "S256");
                }
            }

            Json(json!({
                "provider": provider,
                "authUrl": url.to_string(),
                "state": oauth_state,
                "codeChallengeMethod": if cfg.flow_type == "authorization_code_pkce" { "S256" } else { "none" },
                "redirectUri": redirect_uri,
                "requiresClientId": client_id.is_empty(),
            }))
            .into_response()
        }
        "device-code" => {
            if provider == "qoder" {
                let (login_url, nonce, verifier, challenge) =
                    crate::qoder_and_cursor::qoder_initiate_device_flow();
                if let Ok(mut map) = state.oauth_sessions.lock() {
                    map.insert(
                        nonce.clone(),
                        json!({
                            "provider": "qoder",
                            "verifier": verifier,
                            "challenge": challenge,
                            "createdAt": chrono::Utc::now().timestamp(),
                        }),
                    );
                }
                return Json(json!({
                    "provider": "qoder",
                    "loginUrl": login_url,
                    "verification_uri": login_url,
                    "nonce": nonce,
                    "challengeMethod": "S256",
                }))
                .into_response();
            }
            if provider == "kiro" {
                let region = std::env::var("KIRO_SSO_REGION")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "us-east-1".into());
                let oidc_base = std::env::var("KIRO_OIDC_BASE_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("https://oidc.{region}.amazonaws.com"));
                let oidc_base = oidc_base.trim_end_matches('/').to_string();
                let start_url = std::env::var("KIRO_SSO_START_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "https://view.awsapps.com/start".into());
                let reg_url = format!("{oidc_base}/client/register");
                if let Err(msg) = validate_external_url(&reg_url, state.config.allow_private_upstreams) {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
                }
                let reg_resp = match state
                    .http_client
                    .post(&reg_url)
                    .json(&json!({
                        "clientName": "Kiro IDE",
                        "clientType": "public",
                        "scopes": ["codewhisperer:completions", "codewhisperer:analysis", "codewhisperer:conversations"]
                    }))
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
                };
                if !reg_resp.status().is_success() {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": format!("AWS SSO client register failed (HTTP {})", reg_resp.status().as_u16()) })),
                    )
                        .into_response();
                }
                let reg: Value = reg_resp.json().await.unwrap_or_else(|_| json!({}));
                let client_id = reg.get("clientId").and_then(|v| v.as_str()).unwrap_or("");
                let client_secret = reg.get("clientSecret").and_then(|v| v.as_str()).unwrap_or("");
                if client_id.is_empty() || client_secret.is_empty() {
                    return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "AWS SSO missing clientId/clientSecret" }))).into_response();
                }
                let auth_url = format!("{oidc_base}/device_authorization");
                let auth_resp = match state
                    .http_client
                    .post(&auth_url)
                    .json(&json!({
                        "clientId": client_id,
                        "clientSecret": client_secret,
                        "startUrl": start_url
                    }))
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
                };
                let status = StatusCode::from_u16(auth_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
                let data: Value = auth_resp.json().await.unwrap_or_else(|_| json!({}));
                if status.is_success() {
                    if let Some(dc) = data.get("deviceCode").and_then(|v| v.as_str()) {
                        if let Ok(mut map) = state.oauth_sessions.lock() {
                            map.insert(
                                dc.to_string(),
                                json!({
                                    "provider": "kiro",
                                    "clientId": client_id,
                                    "clientSecret": client_secret,
                                    "oidcBase": oidc_base,
                                    "region": region,
                                    "createdAt": chrono::Utc::now().timestamp(),
                                }),
                            );
                        }
                    }
                }
                return (status, Json(data)).into_response();
            }
            if cfg.device_code_url.is_none() {
                return (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(json!({
                        "error": format!("Device-code flow for '{provider}' requires the Node fallback backend"),
                        "requiresNodeFallback": true,
                    })),
                )
                    .into_response();
            }
            let client_id = std::env::var(format!("{}_OAUTH_CLIENT_ID", provider.to_ascii_uppercase()))
                .unwrap_or_default();
            if client_id.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": format!("{}_OAUTH_CLIENT_ID is not configured on this server", provider.to_ascii_uppercase()),
                    })),
                )
                    .into_response();
            }
            let device_url = cfg.device_code_url.unwrap();
            let resp = match state
                .http_client
                .post(device_url)
                .header("accept", "application/json")
                .form(&[("client_id", client_id.as_str()), ("scope", cfg.scopes)])
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": redact_secrets(&e.to_string()) })),
                    )
                        .into_response();
                }
            };
            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            (status, Json(data)).into_response()
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Unsupported OAuth GET action: {action}") })),
        )
            .into_response(),
    }
}

/// POST /api/oauth/{provider}/{action} — supports `exchange` (PKCE validated) and `poll`.
pub async fn oauth_post_action(
    State(state): State<AppState>,
    Path((provider, action)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let Some(cfg) = find_cfg(&provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("Unknown OAuth provider: {provider}") })),
        )
            .into_response();
    };

    if action == "exchange" {
        let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("").trim();
        let req_state = body.get("state").and_then(|v| v.as_str()).unwrap_or("").trim();
        if code.is_empty() || req_state.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "code and state are required" })),
            )
                .into_response();
        }
        let session = state
            .oauth_sessions
            .lock()
            .ok()
            .and_then(|mut m| m.remove(req_state));
        let Some(session) = session else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid or expired OAuth state" })),
            )
                .into_response();
        };
        if session.get("provider").and_then(|v| v.as_str()) != Some(provider.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "OAuth state does not match provider" })),
            )
                .into_response();
        }

        let Some(token_url) = cfg.token_url else {
            return (
                StatusCode::NOT_IMPLEMENTED,
                Json(json!({ "error": format!("Token exchange for '{provider}' requires Node fallback") })),
            )
                .into_response();
        };
        let client_id = std::env::var(format!("{}_OAUTH_CLIENT_ID", provider.to_ascii_uppercase()))
            .unwrap_or_default();
        let client_secret =
            std::env::var(format!("{}_OAUTH_CLIENT_SECRET", provider.to_ascii_uppercase()))
                .unwrap_or_default();
        let verifier = session.get("codeVerifier").and_then(|v| v.as_str()).unwrap_or("");
        let redirect_uri = session.get("redirectUri").and_then(|v| v.as_str()).unwrap_or("");

        let mut form_params = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
        ];
        if !client_id.is_empty() {
            form_params.push(("client_id", &client_id));
        }
        if !client_secret.is_empty() {
            form_params.push(("client_secret", &client_secret));
        }
        if cfg.flow_type == "authorization_code_pkce" {
            form_params.push(("code_verifier", verifier));
        }

        let resp = match state
            .http_client
            .post(token_url)
            .header("accept", "application/json")
            .form(&form_params)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": redact_secrets(&e.to_string()) })),
                )
                    .into_response();
            }
        };
        if !resp.status().is_success() {
            let status_code = resp.status().as_u16();
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": format!("OAuth token exchange failed (HTTP {status_code})") })),
            )
                .into_response();
        }
        let tokens: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        let Some(access_token) = tokens.get("access_token").and_then(|v| v.as_str()) else {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "Provider did not return an access_token" })),
            )
                .into_response();
        };
        let expires_in = tokens.get("expires_in").and_then(|v| v.as_i64());
        let expires_at = expires_in
            .map(|secs| (chrono::Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339());
        let now = chrono::Utc::now().to_rfc3339();
        let conn = json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "provider": provider,
            "authType": "oauth",
            "name": format!("{} (OAuth)", provider),
            "accessToken": access_token,
            "refreshToken": tokens.get("refresh_token").cloned().unwrap_or(Value::Null),
            "expiresAt": expires_at,
            "isActive": true,
            "testStatus": "active",
            "createdAt": now,
            "updatedAt": now,
        });
        if state.db.upsert_connection(&conn).await.is_err() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save OAuth connection" })),
            )
                .into_response();
        }
        state.notify_connection_change("created", conn["id"].as_str(), Some(&provider)).await;
        // Never echo tokens back in API response
        return Json(json!({
            "success": true,
            "connection": {
                "id": conn["id"],
                "provider": provider,
                "authType": "oauth",
                "name": conn["name"],
                "testStatus": "active",
            }
        }))
        .into_response();
    }

    if action == "poll" && provider == "qoder" {
        let nonce = body.get("nonce").and_then(|v| v.as_str()).unwrap_or("").trim();
        if nonce.is_empty() {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "nonce is required" }))).into_response();
        }
        let session = state.oauth_sessions.lock().ok().and_then(|m| m.get(nonce).cloned());
        let Some(session) = session else {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid or expired Qoder device nonce" }))).into_response();
        };
        let verifier = session.get("verifier").and_then(|v| v.as_str()).unwrap_or("");
        let challenge = session.get("challenge").and_then(|v| v.as_str()).unwrap_or("");
        let poll_override = std::env::var("QODER_DEVICE_TOKEN_URL").ok().filter(|s| !s.trim().is_empty());
        let userinfo_override = std::env::var("QODER_USERINFO_URL").ok().filter(|s| !s.trim().is_empty());
        let (st, data) = match crate::qoder_and_cursor::qoder_poll_device_token(
            &state.http_client,
            nonce,
            verifier,
            challenge,
            poll_override.as_deref(),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response(),
        };
        if !(200..300).contains(&st) {
            return (StatusCode::OK, Json(json!({ "pending": true, "status": st }))).into_response();
        }
        let tok = data
            .get("token")
            .or_else(|| data.get("access_token"))
            .or_else(|| data.get("data").and_then(|d| d.get("token")))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if tok.is_empty() {
            return (StatusCode::OK, Json(json!({ "pending": true }))).into_response();
        }
        let user = crate::qoder_and_cursor::qoder_fetch_user_info(
            &state.http_client,
            tok,
            userinfo_override.as_deref(),
        )
        .await;
        let user_id = user
            .as_ref()
            .and_then(|u| u.get("id").or_else(|| u.get("uid")).or_else(|| u.get("data").and_then(|d| d.get("id"))))
            .and_then(|v| v.as_str())
            .or_else(|| data.get("user_id").and_then(|v| v.as_str()))
            .unwrap_or("");
        let email = user
            .as_ref()
            .and_then(|u| u.get("email").or_else(|| u.get("data").and_then(|d| d.get("email"))))
            .cloned()
            .unwrap_or(Value::Null);
        let now = chrono::Utc::now().to_rfc3339();
        let conn = json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "provider": "qoder",
            "authType": "oauth",
            "name": email.as_str().map(|e| format!("Qoder ({e})")).unwrap_or_else(|| "Qoder (OAuth)".into()),
            "email": email,
            "accessToken": tok,
            "providerSpecificData": {
                "userId": user_id,
                "machineId": uuid::Uuid::new_v4().to_string(),
            },
            "isActive": true,
            "testStatus": "active",
            "createdAt": now,
            "updatedAt": now,
        });
        if state.db.upsert_connection(&conn).await.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save Qoder connection" }))).into_response();
        }
        if let Ok(mut map) = state.oauth_sessions.lock() {
            map.remove(nonce);
        }
        state.notify_connection_change("created", conn["id"].as_str(), Some("qoder")).await;
        return Json(json!({
            "success": true,
            "connection": {
                "id": conn["id"],
                "provider": "qoder",
                "authType": "oauth",
                "name": conn["name"],
                "email": conn["email"],
                "testStatus": "active",
            }
        }))
        .into_response();
    }

    if action == "poll" && provider == "kiro" {
        let device_code = body
            .get("deviceCode")
            .or_else(|| body.get("device_code"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if device_code.is_empty() {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "deviceCode is required" }))).into_response();
        }
        let session = state.oauth_sessions.lock().ok().and_then(|m| m.get(device_code).cloned());
        let Some(session) = session else {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid or expired Kiro deviceCode" }))).into_response();
        };
        let oidc_base = session.get("oidcBase").and_then(|v| v.as_str()).unwrap_or("https://oidc.us-east-1.amazonaws.com");
        let client_id = session.get("clientId").and_then(|v| v.as_str()).unwrap_or("");
        let client_secret = session.get("clientSecret").and_then(|v| v.as_str()).unwrap_or("");
        let region = session.get("region").and_then(|v| v.as_str()).unwrap_or("us-east-1");
        let token_url = format!("{}/token", oidc_base.trim_end_matches('/'));
        let resp = match state
            .http_client
            .post(&token_url)
            .json(&json!({
                "clientId": client_id,
                "clientSecret": client_secret,
                "grantType": "urn:ietf:params:oauth:grant-type:device_code",
                "deviceCode": device_code,
            }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
        };
        let status_u16 = resp.status().as_u16();
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if !(200..300).contains(&status_u16) {
            return Json(json!({
                "pending": data.get("error").and_then(|v| v.as_str()) == Some("authorization_pending"),
                "error": data.get("error").cloned().unwrap_or(Value::Null),
            }))
            .into_response();
        }
        let access_token = data.get("accessToken").or_else(|| data.get("access_token")).and_then(|v| v.as_str()).unwrap_or("");
        if access_token.is_empty() {
            return Json(json!({ "pending": true })).into_response();
        }
        let now = chrono::Utc::now().to_rfc3339();
        let conn = json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "provider": "kiro",
            "authType": "oauth",
            "name": "Kiro (AWS SSO)",
            "accessToken": access_token,
            "refreshToken": data.get("refreshToken").or_else(|| data.get("refresh_token")).cloned().unwrap_or(Value::Null),
            "providerSpecificData": {
                "authMethod": "idc",
                "region": region,
                "clientId": client_id,
                "clientSecret": client_secret,
            },
            "isActive": true,
            "testStatus": "active",
            "createdAt": now,
            "updatedAt": now,
        });
        if state.db.upsert_connection(&conn).await.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save Kiro connection" }))).into_response();
        }
        if let Ok(mut map) = state.oauth_sessions.lock() {
            map.remove(device_code);
        }
        state.notify_connection_change("created", conn["id"].as_str(), Some("kiro")).await;
        return Json(json!({
            "success": true,
            "connection": {
                "id": conn["id"],
                "provider": "kiro",
                "authType": "oauth",
                "name": conn["name"],
                "testStatus": "active",
            }
        }))
        .into_response();
    }

    if action == "manual-code" {
        if provider != "xai" {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Manual code only supported for xai" })),
            )
                .into_response();
        }
        return crate::routes::oauth_proxy::xai_manual_code(state, body).await;
    }

    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": format!("OAuth action '{action}' for '{provider}' is not supported"),
            "requiresNodeFallback": false,
        })),
    )
        .into_response()
}

/// POST /api/oauth/gitlab/pat — SSRF-guarded GitLab PAT verification & connection save.
pub async fn gitlab_pat(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let token = body.get("token").and_then(|v| v.as_str()).unwrap_or("").trim();
    if token.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Personal Access Token is required" })),
        )
            .into_response();
    }
    let base = body
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("https://gitlab.com")
        .trim_end_matches('/');
    if let Err(msg) = validate_external_url(base, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let user_url = format!("{base}/api/v4/user");
    let resp = match state
        .http_client
        .get(&user_url)
        .header("private-token", token)
        .header("accept", "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": redact_secrets(&e.to_string()) })),
            )
                .into_response();
        }
    };
    if !resp.status().is_success() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": format!("GitLab token verification failed (HTTP {})", resp.status().as_u16()) })),
        )
            .into_response();
    }
    let user: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let username = user
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("gitlab-user");
    let email = user.get("email").cloned().unwrap_or(Value::Null);
    let now = chrono::Utc::now().to_rfc3339();
    let conn = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "provider": "gitlab",
        "authType": "apikey",
        "name": format!("GitLab ({username})"),
        "email": email,
        "apiKey": token,
        "providerSpecificData": { "baseUrl": base },
        "isActive": true,
        "testStatus": "active",
        "createdAt": now,
        "updatedAt": now,
    });
    if state.db.upsert_connection(&conn).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save GitLab connection" })),
        )
            .into_response();
    }
    state.notify_connection_change("created", conn["id"].as_str(), Some("gitlab")).await;
    Json(json!({
        "success": true,
        "connection": {
            "id": conn["id"],
            "provider": "gitlab",
            "name": conn["name"],
            "email": conn["email"],
            "testStatus": "active",
        }
    }))
    .into_response()
}

/// POST /api/oauth/iflow/cookie — validates BXAuth cookie presence and saves connection without echoing secrets.
pub async fn iflow_cookie(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let cookie = body.get("cookie").and_then(|v| v.as_str()).unwrap_or("").trim();
    if cookie.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Cookie is required" })),
        )
            .into_response();
    }
    if !cookie.contains("BXAuth=") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Cookie must contain BXAuth field" })),
        )
            .into_response();
    }
    let normalized = if cookie.ends_with(';') {
        cookie.to_string()
    } else {
        format!("{cookie};")
    };
    let resp = match state
        .http_client
        .get("https://platform.iflow.cn/api/openapi/apikey")
        .header("cookie", &normalized)
        .header("accept", "application/json, text/plain, */*")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": redact_secrets(&e.to_string()) })),
            )
                .into_response();
        }
    };
    if !resp.status().is_success() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": format!("iFlow cookie verification failed (HTTP {})", resp.status().as_u16()) })),
        )
            .into_response();
    }
    let info: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let api_key = info
        .get("data")
        .and_then(|d| d.get("apiKey").or_else(|| d.get("key")))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let conn = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "provider": "iflow",
        "authType": "cookie",
        "name": "iFlow (Cookie)",
        "apiKey": if api_key.is_empty() { Value::Null } else { Value::String(api_key) },
        "providerSpecificData": { "cookiePresent": true },
        "isActive": true,
        "testStatus": "active",
        "createdAt": now,
        "updatedAt": now,
    });
    if state.db.upsert_connection(&conn).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save iFlow connection" })),
        )
            .into_response();
    }
    state.notify_connection_change("created", conn["id"].as_str(), Some("iflow")).await;
    Json(json!({
        "success": true,
        "connection": {
            "id": conn["id"],
            "provider": "iflow",
            "authType": "cookie",
            "name": conn["name"],
            "testStatus": "active",
        }
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pkce_s256_pair() {
        let (verifier, challenge) = generate_pkce_pair();
        assert!(verifier.len() >= 43);
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, expected);
        assert!(!challenge.contains('='));
        assert!(!challenge.contains('+'));
        assert!(!challenge.contains('/'));
    }
}
