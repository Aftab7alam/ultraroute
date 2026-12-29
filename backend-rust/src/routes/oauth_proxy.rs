//! Native Rust loopback OAuth callback proxy servers for:
//! - Codex       (127.0.0.1:1455,  /callback & /auth/callback)
//! - xAI         (127.0.0.1:56121, /callback & /auth/callback) + POST /api/oauth/xai/manual-code
//! - Antigravity (127.0.0.1:51121, /oauth-callback & /callback & /auth/callback)
//!
//! Strictly binds to 127.0.0.1 with a 5-minute auto-shutdown timer.
//! Supports Mode A (server-side code exchange + DB save + HTML result page)
//! and Mode B (legacy 302 redirect to http://localhost:{app_port}/callback?... when no session).

use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::extract::Query;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::oneshot;

const PROXY_TIMEOUT: Duration = Duration::from_secs(300);

const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_TOKEN_URL_DEFAULT: &str = "https://auth.openai.com/oauth/token";

const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
const XAI_AUTHORIZE_URL_DEFAULT: &str = "https://auth.x.ai/oauth2/authorize";
const XAI_TOKEN_URL_DEFAULT: &str = "https://auth.x.ai/oauth2/token";

const ANTIGRAVITY_CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const ANTIGRAVITY_CLIENT_SECRET: &str = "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";
const ANTIGRAVITY_TOKEN_URL_DEFAULT: &str = "https://oauth2.googleapis.com/token";
const ANTIGRAVITY_USERINFO_URL_DEFAULT: &str = "https://www.googleapis.com/oauth2/v1/userinfo";
const ANTIGRAVITY_LOAD_CODE_ASSIST_DEFAULT: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const ANTIGRAVITY_ONBOARD_USER_DEFAULT: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:onboardUser";

fn provider_port(provider: &str) -> Option<u16> {
    match provider {
        "codex" => Some(1455),
        "xai" => Some(56121),
        "antigravity" => Some(51121),
        _ => None,
    }
}

fn env_override(name: &str, default: &str, allow_private: bool) -> String {
    if allow_private {
        if let Ok(v) = std::env::var(name) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    default.to_string()
}

fn proxy_port_override(provider: &str, default_port: u16, allow_private: bool) -> u16 {
    if allow_private {
        let key = format!("{}_OAUTH_PROXY_PORT", provider.to_ascii_uppercase());
        if let Ok(v) = std::env::var(&key) {
            if let Ok(p) = v.trim().parse::<u16>() {
                if p > 0 {
                    return p;
                }
            }
        }
    }
    default_port
}

#[derive(Clone, Debug)]
struct ProxySession {
    code_verifier: Option<String>,
    redirect_uri: String,
    status: String, // "pending" | "done" | "error"
    connection_id: Option<String>,
    email: Option<String>,
    error: Option<String>,
}

#[derive(Default)]
struct ProxyRegistry {
    shutdowns: HashMap<String, oneshot::Sender<()>>,
    sessions: HashMap<String, ProxySession>,
    xai_discovery: Option<(String, String)>,
}

fn registry() -> &'static Mutex<ProxyRegistry> {
    static REG: OnceLock<Mutex<ProxyRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(ProxyRegistry::default()))
}

pub fn is_supported_proxy_provider(provider: &str) -> bool {
    matches!(provider, "codex" | "xai" | "antigravity")
}

fn stop_proxy(provider: &str) {
    let tx = registry()
        .lock()
        .ok()
        .and_then(|mut r| r.shutdowns.remove(provider));
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
}

fn register_session(
    provider: &str,
    state_key: &str,
    redirect_uri: &str,
    code_verifier: Option<String>,
) -> bool {
    if state_key.trim().is_empty() || redirect_uri.trim().is_empty() {
        return false;
    }
    if (provider == "codex" || provider == "xai")
        && code_verifier.as_deref().unwrap_or("").trim().is_empty()
    {
        return false;
    }
    if let Ok(mut reg) = registry().lock() {
        reg.sessions.insert(
            format!("{provider}:{state_key}"),
            ProxySession {
                code_verifier,
                redirect_uri: redirect_uri.to_string(),
                status: "pending".to_string(),
                connection_id: None,
                email: None,
                error: None,
            },
        );
        return true;
    }
    false
}

fn get_session(provider: &str, state_key: &str) -> Option<ProxySession> {
    registry()
        .lock()
        .ok()
        .and_then(|r| r.sessions.get(&format!("{provider}:{state_key}")).cloned())
}

fn clear_session(provider: &str, state_key: &str) {
    if let Ok(mut reg) = registry().lock() {
        reg.sessions.remove(&format!("{provider}:{state_key}"));
    }
}

fn update_session_done(provider: &str, state_key: &str, connection_id: String, email: Option<String>) {
    if let Ok(mut reg) = registry().lock() {
        if let Some(s) = reg.sessions.get_mut(&format!("{provider}:{state_key}")) {
            s.status = "done".to_string();
            s.connection_id = Some(connection_id);
            s.email = email;
            s.error = None;
        }
    }
}

fn update_session_error(provider: &str, state_key: &str, error: String) {
    if let Ok(mut reg) = registry().lock() {
        if let Some(s) = reg.sessions.get_mut(&format!("{provider}:{state_key}")) {
            s.status = "error".to_string();
            s.error = Some(error);
        }
    }
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn result_html(ok: bool, title: &str, message: &str) -> Response {
    let color = if ok { "#16a34a" } else { "#dc2626" };
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:80px auto;padding:24px;text-align:center\">\
         <h1 style=\"color:{color};font-size:22px\">{}</h1>\
         <p style=\"color:#4b5563\">{}</p>\
         <script>try{{window.close();}}catch(e){{}}</script></body></html>",
        html_escape(title),
        html_escape(title),
        html_escape(message),
    );
    let mut resp = Response::new(axum::body::Body::from(body));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let part = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_valid_xai_endpoint(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    h == "x.ai" || h.ends_with(".x.ai")
}

async fn discover_xai_endpoints(state: &AppState) -> (String, String) {
    if let Ok(reg) = registry().lock() {
        if let Some(cached) = reg.xai_discovery.clone() {
            return cached;
        }
    }
    let mut auth_url = XAI_AUTHORIZE_URL_DEFAULT.to_string();
    let mut token_url = XAI_TOKEN_URL_DEFAULT.to_string();

    if let Ok(resp) = state
        .http_client
        .get(XAI_DISCOVERY_URL)
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(doc) = resp.json::<Value>().await {
                if let Some(a) = doc.get("authorization_endpoint").and_then(|v| v.as_str()) {
                    if is_valid_xai_endpoint(a) {
                        auth_url = a.to_string();
                    }
                }
                if let Some(t) = doc.get("token_endpoint").and_then(|v| v.as_str()) {
                    if is_valid_xai_endpoint(t) {
                        token_url = t.to_string();
                    }
                }
            }
        }
    }

    if let Ok(mut reg) = registry().lock() {
        reg.xai_discovery = Some((auth_url.clone(), token_url.clone()));
    }
    (auth_url, token_url)
}

async fn exchange_codex(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<(String, Option<String>), String> {
    let allow_private = state.config.allow_private_upstreams;
    let token_url = env_override("CODEX_TOKEN_URL", CODEX_TOKEN_URL_DEFAULT, allow_private);
    validate_external_url(&token_url, allow_private)?;

    let resp = state
        .http_client
        .post(&token_url)
        .header(header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_CLIENT_ID),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
        ])
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| redact_secrets(&e.to_string()))?;

    let status = resp.status();
    let tokens: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        let msg = tokens
            .get("error_description")
            .or_else(|| tokens.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("Codex token exchange failed");
        return Err(format!("{} (HTTP {})", redact_secrets(msg), status.as_u16()));
    }
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Codex token response missing access_token".to_string())?;
    let id_token = tokens.get("id_token").and_then(|v| v.as_str());
    let jwt = id_token.and_then(decode_jwt_payload).or_else(|| decode_jwt_payload(access_token));

    let email = jwt
        .as_ref()
        .and_then(|p| p.get("email").and_then(|v| v.as_str()))
        .map(String::from);
    let auth_claims = jwt
        .as_ref()
        .and_then(|p| p.get("https://api.openai.com/auth"));
    let account_id = auth_claims
        .and_then(|a| a.get("chatgpt_account_id"))
        .or_else(|| jwt.as_ref().and_then(|p| p.get("account_id")))
        .and_then(|v| v.as_str())
        .map(String::from);
    let plan_type = auth_claims
        .and_then(|a| a.get("chatgpt_plan_type"))
        .or_else(|| jwt.as_ref().and_then(|p| p.get("plan_type")))
        .and_then(|v| v.as_str())
        .map(String::from);

    let mut psd = Map::new();
    if let Some(aid) = account_id {
        psd.insert("chatgptAccountId".to_string(), Value::String(aid));
    }
    if let Some(pt) = plan_type {
        psd.insert("chatgptPlanType".to_string(), Value::String(pt));
    }

    let expires_at = tokens
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|s| (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339());
    let now = chrono::Utc::now().to_rfc3339();
    let conn_id = uuid::Uuid::new_v4().to_string();
    let conn = json!({
        "id": conn_id,
        "provider": "codex",
        "authType": "oauth",
        "name": email.as_deref().map(|e| format!("Codex ({e})")).unwrap_or_else(|| "Codex (OAuth)".to_string()),
        "email": email,
        "accessToken": access_token,
        "refreshToken": tokens.get("refresh_token").cloned().unwrap_or(Value::Null),
        "idToken": id_token.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
        "expiresAt": expires_at,
        "providerSpecificData": Value::Object(psd),
        "isActive": true,
        "testStatus": "active",
        "createdAt": now,
        "updatedAt": now,
    });
    state.db.upsert_connection(&conn).await?;
    state.notify_connection_change("created", Some(&conn_id), Some("codex")).await;
    Ok((conn_id, email))
}

async fn exchange_xai(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<(String, Option<String>), String> {
    let allow_private = state.config.allow_private_upstreams;
    let token_url = if allow_private && std::env::var("XAI_TOKEN_URL").map(|v| !v.trim().is_empty()).unwrap_or(false) {
        env_override("XAI_TOKEN_URL", XAI_TOKEN_URL_DEFAULT, true)
    } else {
        discover_xai_endpoints(state).await.1
    };
    validate_external_url(&token_url, allow_private)?;

    let resp = state
        .http_client
        .post(&token_url)
        .header(header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", XAI_CLIENT_ID),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
        ])
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| redact_secrets(&e.to_string()))?;

    let status = resp.status();
    let tokens: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        let msg = tokens
            .get("error_description")
            .or_else(|| tokens.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("xAI token exchange failed");
        return Err(format!("{} (HTTP {})", redact_secrets(msg), status.as_u16()));
    }
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "xAI token response missing access_token".to_string())?;
    let id_token = tokens.get("id_token").and_then(|v| v.as_str());
    let jwt = id_token.and_then(decode_jwt_payload).or_else(|| decode_jwt_payload(access_token));
    let email = jwt
        .as_ref()
        .and_then(|p| p.get("email").and_then(|v| v.as_str()))
        .map(String::from);

    let mut psd = Map::new();
    if let Some(sub) = jwt.as_ref().and_then(|p| p.get("sub").and_then(|v| v.as_str())) {
        psd.insert("sub".to_string(), Value::String(sub.to_string()));
    }

    let expires_at = tokens
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|s| (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339());
    let now = chrono::Utc::now().to_rfc3339();
    let conn_id = uuid::Uuid::new_v4().to_string();
    let conn = json!({
        "id": conn_id,
        "provider": "xai",
        "authType": "oauth",
        "name": email.as_deref().map(|e| format!("xAI ({e})")).unwrap_or_else(|| "xAI (OAuth)".to_string()),
        "email": email,
        "accessToken": access_token,
        "refreshToken": tokens.get("refresh_token").cloned().unwrap_or(Value::Null),
        "idToken": id_token.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
        "expiresAt": expires_at,
        "providerSpecificData": Value::Object(psd),
        "isActive": true,
        "testStatus": "active",
        "createdAt": now,
        "updatedAt": now,
    });
    state.db.upsert_connection(&conn).await?;
    state.notify_connection_change("created", Some(&conn_id), Some("xai")).await;
    Ok((conn_id, email))
}

async fn exchange_antigravity(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
) -> Result<(String, Option<String>), String> {
    let allow_private = state.config.allow_private_upstreams;
    let token_url = env_override(
        "ANTIGRAVITY_TOKEN_URL",
        ANTIGRAVITY_TOKEN_URL_DEFAULT,
        allow_private,
    );
    validate_external_url(&token_url, allow_private)?;

    let resp = state
        .http_client
        .post(&token_url)
        .header(header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", ANTIGRAVITY_CLIENT_ID),
            ("client_secret", ANTIGRAVITY_CLIENT_SECRET),
            ("code", code),
            ("redirect_uri", redirect_uri),
        ])
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| redact_secrets(&e.to_string()))?;

    let status = resp.status();
    let tokens: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        let msg = tokens
            .get("error_description")
            .or_else(|| tokens.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("Antigravity token exchange failed");
        return Err(format!("{} (HTTP {})", redact_secrets(msg), status.as_u16()));
    }
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Antigravity token response missing access_token".to_string())?;

    // Optional userinfo lookup
    let userinfo_url = env_override(
        "ANTIGRAVITY_USERINFO_URL",
        ANTIGRAVITY_USERINFO_URL_DEFAULT,
        allow_private,
    );
    let email = if validate_external_url(&userinfo_url, allow_private).is_ok() {
        state
            .http_client
            .get(&userinfo_url)
            .bearer_auth(access_token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| {
                // parsed inline below via async block
                Some(r)
            })
    } else {
        None
    };
    let email_str = match email {
        Some(r) => r
            .json::<Value>()
            .await
            .ok()
            .and_then(|u| u.get("email").and_then(|v| v.as_str()).map(String::from)),
        None => None,
    };

    // Optional loadCodeAssist + onboardUser project resolution
    let load_url = env_override(
        "ANTIGRAVITY_LOAD_CODE_ASSIST_URL",
        ANTIGRAVITY_LOAD_CODE_ASSIST_DEFAULT,
        allow_private,
    );
    let mut project_id: Option<String> = None;
    if validate_external_url(&load_url, allow_private).is_ok() {
        if let Ok(lr) = state
            .http_client
            .post(&load_url)
            .bearer_auth(access_token)
            .json(&json!({ "metadata": { "ideType": "ANTIGRAVITY" } }))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            if lr.status().is_success() {
                if let Ok(ld) = lr.json::<Value>().await {
                    project_id = ld
                        .get("cloudaicompanionProject")
                        .and_then(|p| {
                            p.as_str()
                                .or_else(|| p.get("id").and_then(|i| i.as_str()))
                        })
                        .map(String::from);
                }
            }
        }
    }
    if project_id.is_none() {
        let onboard_url = env_override(
            "ANTIGRAVITY_ONBOARD_USER_URL",
            ANTIGRAVITY_ONBOARD_USER_DEFAULT,
            allow_private,
        );
        if validate_external_url(&onboard_url, allow_private).is_ok() {
            if let Ok(or) = state
                .http_client
                .post(&onboard_url)
                .bearer_auth(access_token)
                .json(&json!({ "tierId": "legacy-tier", "metadata": { "ideType": "ANTIGRAVITY" } }))
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                if or.status().is_success() {
                    if let Ok(od) = or.json::<Value>().await {
                        project_id = od
                            .get("response")
                            .and_then(|r| r.get("cloudaicompanionProject"))
                            .and_then(|p| {
                                p.as_str()
                                    .or_else(|| p.get("id").and_then(|i| i.as_str()))
                            })
                            .map(String::from);
                    }
                }
            }
        }
    }

    let mut psd = Map::new();
    if let Some(pid) = project_id {
        psd.insert("projectId".to_string(), Value::String(pid));
    }

    let expires_at = tokens
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|s| (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339());
    let now = chrono::Utc::now().to_rfc3339();
    let conn_id = uuid::Uuid::new_v4().to_string();
    let conn = json!({
        "id": conn_id,
        "provider": "antigravity",
        "authType": "oauth",
        "name": email_str.as_deref().map(|e| format!("Antigravity ({e})")).unwrap_or_else(|| "Antigravity (OAuth)".to_string()),
        "email": email_str,
        "accessToken": access_token,
        "refreshToken": tokens.get("refresh_token").cloned().unwrap_or(Value::Null),
        "expiresAt": expires_at,
        "providerSpecificData": Value::Object(psd),
        "isActive": true,
        "testStatus": "active",
        "createdAt": now,
        "updatedAt": now,
    });
    state.db.upsert_connection(&conn).await?;
    state.notify_connection_change("created", Some(&conn_id), Some("antigravity")).await;
    Ok((conn_id, email_str))
}

async fn handle_proxy_callback(
    state: AppState,
    provider: String,
    app_port: u16,
    q: HashMap<String, String>,
) -> Response {
    let oauth_error = q.get("error").map(|s| s.trim()).filter(|s| !s.is_empty());
    let code = q.get("code").map(|s| s.trim()).filter(|s| !s.is_empty());
    let oauth_state = q.get("state").map(|s| s.trim()).filter(|s| !s.is_empty());

    // Mode A: server-side exchange if a matching pending session is registered
    if let Some(st) = oauth_state {
        if let Some(session) = get_session(&provider, st) {
            if let Some(err) = oauth_error {
                let desc = q
                    .get("error_description")
                    .map(|s| s.as_str())
                    .unwrap_or(err);
                update_session_error(&provider, st, desc.to_string());
                return result_html(false, "Authorization failed", desc);
            }
            let Some(code_val) = code else {
                let msg = "Missing authorization code";
                update_session_error(&provider, st, msg.to_string());
                return result_html(false, "Authorization failed", msg);
            };
            let res = match provider.as_str() {
                "codex" => {
                    exchange_codex(
                        &state,
                        code_val,
                        &session.redirect_uri,
                        session.code_verifier.as_deref().unwrap_or(""),
                    )
                    .await
                }
                "xai" => {
                    exchange_xai(
                        &state,
                        code_val,
                        &session.redirect_uri,
                        session.code_verifier.as_deref().unwrap_or(""),
                    )
                    .await
                }
                "antigravity" => {
                    exchange_antigravity(&state, code_val, &session.redirect_uri).await
                }
                _ => Err("Unsupported proxy provider".to_string()),
            };
            return match res {
                Ok((conn_id, email)) => {
                    update_session_done(&provider, st, conn_id, email.clone());
                    let msg = email
                        .map(|e| format!("Connected {provider} account ({e}). You can close this tab."))
                        .unwrap_or_else(|| format!("Connected {provider} account. You can close this tab."));
                    result_html(true, "Connected", &msg)
                }
                Err(err_msg) => {
                    update_session_error(&provider, st, err_msg.clone());
                    result_html(false, "Token exchange failed", &err_msg)
                }
            };
        }
    }

    // Mode B: legacy 302 redirect back to main app callback URL
    let mut target = format!("http://localhost:{app_port}/callback");
    if !q.is_empty() {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &q {
            ser.append_pair(k, v);
        }
        target.push('?');
        target.push_str(&ser.finish());
    }
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    if let Ok(hv) = HeaderValue::from_str(&target) {
        resp.headers_mut().insert(header::LOCATION, hv);
    }
    resp
}

/// GET /api/oauth/{provider}/start-proxy
pub async fn start_proxy_handler(
    state: AppState,
    provider: &str,
    q: &HashMap<String, String>,
) -> Response {
    let Some(default_port) = provider_port(provider) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Proxy only supported for codex/xai/antigravity" })),
        )
            .into_response();
    };
    let app_port: u16 = match q.get("app_port").and_then(|s| s.parse::<u16>().ok()) {
        Some(p) if p > 0 => p,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Missing app_port" })),
            )
                .into_response();
        }
    };

    let port = proxy_port_override(provider, default_port, state.config.allow_private_upstreams);
    stop_proxy(provider);

    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            return Json(json!({
                "success": false,
                "port": port,
                "error": format!("Failed to bind 127.0.0.1:{port}: {e}"),
                "serverSide": false,
            }))
            .into_response();
        }
    };
    let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);

    let (tx, rx) = oneshot::channel::<()>();
    if let Ok(mut reg) = registry().lock() {
        reg.shutdowns.insert(provider.to_string(), tx);
    }

    let prov_owned = provider.to_string();
    let st_clone = state.clone();
    let cb_handler = {
        let p = prov_owned.clone();
        let s = st_clone.clone();
        move |Query(params): Query<HashMap<String, String>>| {
            let pp = p.clone();
            let ss = s.clone();
            async move { handle_proxy_callback(ss, pp, app_port, params).await }
        }
    };
    let router = Router::new()
        .route("/callback", get(cb_handler.clone()))
        .route("/auth/callback", get(cb_handler.clone()))
        .route("/oauth-callback", get(cb_handler));

    let prov_task = prov_owned.clone();
    tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            tokio::select! {
                _ = rx => {},
                _ = tokio::time::sleep(PROXY_TIMEOUT) => {},
            }
        });
        let _ = server.await;
        if let Ok(mut reg) = registry().lock() {
            reg.shutdowns.remove(&prov_task);
        }
    });

    let oauth_state = q.get("state").map(|s| s.trim()).unwrap_or("");
    let redirect_uri = q.get("redirect_uri").map(|s| s.trim()).unwrap_or("");
    let code_verifier = q
        .get("code_verifier")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let server_side = if !oauth_state.is_empty() && !redirect_uri.is_empty() {
        register_session(provider, oauth_state, redirect_uri, code_verifier)
    } else {
        false
    };

    Json(json!({
        "success": true,
        "port": bound_port,
        "serverSide": server_side,
    }))
    .into_response()
}

/// GET /api/oauth/{provider}/poll-status?state=...
pub async fn poll_status_handler(provider: &str, q: &HashMap<String, String>) -> Response {
    if !is_supported_proxy_provider(provider) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Poll only supported for codex/xai/antigravity" })),
        )
            .into_response();
    }
    let Some(st) = q.get("state").map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing state" })),
        )
            .into_response();
    };
    let Some(session) = get_session(provider, st) else {
        return Json(json!({ "status": "unknown" })).into_response();
    };
    if session.status == "done" || session.status == "error" {
        clear_session(provider, st);
        return Json(json!({
            "status": session.status,
            "connectionId": session.connection_id,
            "email": session.email,
            "error": session.error,
        }))
        .into_response();
    }
    Json(json!({ "status": session.status })).into_response()
}

/// GET /api/oauth/{provider}/stop-proxy
pub async fn stop_proxy_handler(provider: &str) -> Response {
    if !is_supported_proxy_provider(provider) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Proxy only supported for codex/xai/antigravity" })),
        )
            .into_response();
    }
    stop_proxy(provider);
    Json(json!({ "success": true })).into_response()
}

fn extract_code_from_input(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if let Ok(parsed) = url::Url::parse(trimmed) {
            let mut code = None;
            let mut st = None;
            for (k, v) in parsed.query_pairs() {
                if k == "code" && !v.trim().is_empty() {
                    code = Some(v.trim().to_string());
                } else if k == "state" && !v.trim().is_empty() {
                    st = Some(v.trim().to_string());
                }
            }
            return code.map(|c| (c, st));
        }
    }
    Some((trimmed.to_string(), None))
}

/// POST /api/oauth/xai/manual-code — accept raw code or full callback URL.
pub async fn xai_manual_code(state: AppState, body: Value) -> Response {
    let raw_code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
    let raw_state = body
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let Some((code, url_state)) = extract_code_from_input(raw_code) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing xAI authorization code" })),
        )
            .into_response();
    };
    let state_key = if !raw_state.is_empty() {
        raw_state
    } else {
        url_state.unwrap_or_default()
    };
    if state_key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "xAI OAuth session state is required" })),
        )
            .into_response();
    }
    let Some(session) = get_session("xai", &state_key) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "xAI OAuth session not found; restart the login flow and paste the code again" })),
        )
            .into_response();
    };

    let res = exchange_xai(
        &state,
        &code,
        &session.redirect_uri,
        session.code_verifier.as_deref().unwrap_or(""),
    )
    .await;
    clear_session("xai", &state_key);
    stop_proxy("xai");

    match res {
        Ok((conn_id, email)) => Json(json!({
            "success": true,
            "connection": {
                "id": conn_id,
                "provider": "xai",
                "email": email,
            }
        }))
        .into_response(),
        Err(msg) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": msg })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_code_from_callback_url_and_raw() {
        assert_eq!(
            extract_code_from_input("http://127.0.0.1:56121/callback?code=abc123&state=st9"),
            Some(("abc123".to_string(), Some("st9".to_string())))
        );
        assert_eq!(
            extract_code_from_input("  plain_code_xyz  "),
            Some(("plain_code_xyz".to_string(), None))
        );
        assert_eq!(extract_code_from_input("   "), None);
    }

    #[test]
    fn test_xai_endpoint_validation() {
        assert!(is_valid_xai_endpoint("https://auth.x.ai/oauth2/token"));
        assert!(is_valid_xai_endpoint("https://x.ai/oauth2/authorize"));
        assert!(!is_valid_xai_endpoint("http://auth.x.ai/oauth2/token"));
        assert!(!is_valid_xai_endpoint("https://evil.example.com/oauth2/token"));
        assert!(!is_valid_xai_endpoint("https://notx.ai/oauth2/token"));
    }

    #[test]
    fn test_decode_jwt_payload() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"email":"dev@x.ai","sub":"u1"}"#);
        let tok = format!("hdr.{payload}.sig");
        let parsed = decode_jwt_payload(&tok).unwrap();
        assert_eq!(parsed["email"], "dev@x.ai");
        assert_eq!(parsed["sub"], "u1");
    }
}
