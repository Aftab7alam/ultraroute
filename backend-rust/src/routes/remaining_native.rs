//! Native Rust implementations of remaining backend routes:
//!   - Cursor IDE SQLite auto-import (`state.vscdb`, read-only parameterized query)
//!   - Kiro AWS SSO cache auto-import (`$HOME/.aws/sso/cache/*.json`)
//!   - Kiro social OAuth (`social-authorize`, `social-exchange`)
//!   - Proxy-pool relay deployers (Cloudflare Workers, Deno Deploy, Vercel)
//!   - Cowork MCP registry & tools probe (SSRF-guarded) + cowork-settings (POST 403 disabled)
//!   - Antigravity MITM status & model aliases (privileged OS CA/hosts ops honestly 403)
//!   - Native `cloudflared` / `tailscale` tunnel control (direct Command, zero shell)
//!   - Leonardo admin config (pure KV store)

use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::Row;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

fn decode_jwt_email(token: &str) -> Option<String> {
    let part = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(part).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.get("email")
        .or_else(|| val.get("sub"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

// ==================== CURSOR & KIRO AUTO-IMPORT ====================

fn default_cursor_db_paths() -> Vec<PathBuf> {
    if let Ok(override_path) = std::env::var("CURSOR_STATE_DB_PATH") {
        let p = override_path.trim();
        if !p.is_empty() {
            return vec![PathBuf::from(p)];
        }
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        home.join(".config/Cursor/User/globalStorage/state.vscdb"),
        home.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb"),
        home.join("AppData/Roaming/Cursor/User/globalStorage/state.vscdb"),
    ]
}

/// GET /api/oauth/cursor/auto-import
pub async fn cursor_auto_import() -> Response {
    let paths = default_cursor_db_paths();
    let Some(db_path) = paths.into_iter().find(|p| p.is_file()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "found": false,
                "error": "Cursor state.vscdb not found on this machine. Import tokens manually via POST /api/oauth/cursor/import."
            })),
        )
            .into_response();
    };

    let url = format!("sqlite://{}", db_path.to_string_lossy());
    let opts = match SqliteConnectOptions::from_str(&url) {
        Ok(o) => o.read_only(true),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "found": false, "error": format!("Invalid Cursor DB path: {e}") })),
            )
                .into_response();
        }
    };
    let pool = match SqlitePoolOptions::new().max_connections(1).connect_with(opts).await {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "found": false, "error": format!("Failed to open Cursor DB read-only: {e}") })),
            )
                .into_response();
        }
    };

    let rows = sqlx::query(
        "SELECT key, value FROM ItemTable WHERE key IN ('cursorAuth/accessToken', 'storage.serviceMachineId', 'cursorAuth/cachedEmail', 'telemetry.machineId')",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    pool.close().await;

    let mut kv: HashMap<String, String> = HashMap::new();
    for row in rows {
        let k: String = row.try_get("key").unwrap_or_default();
        let v: String = row.try_get("value").unwrap_or_default();
        kv.insert(k, v);
    }

    let Some(access_token) = kv.get("cursorAuth/accessToken").filter(|s| !s.trim().is_empty()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "found": false, "error": "Cursor accessToken not found in state.vscdb" })),
        )
            .into_response();
    };

    let machine_id = kv
        .get("storage.serviceMachineId")
        .or_else(|| kv.get("telemetry.machineId"))
        .cloned()
        .unwrap_or_default();
    let email = kv
        .get("cursorAuth/cachedEmail")
        .cloned()
        .or_else(|| decode_jwt_email(access_token));

    Json(json!({
        "found": true,
        "accessToken": access_token,
        "machineId": if machine_id.is_empty() { Value::Null } else { Value::String(machine_id) },
        "email": email,
        "source": db_path.to_string_lossy(),
    }))
    .into_response()
}

/// GET /api/oauth/kiro/auto-import
pub async fn kiro_auto_import() -> Response {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "found": false, "error": "HOME directory is not set" })),
        )
            .into_response();
    };
    let cache_dir = home.join(".aws/sso/cache");
    let mut rd = match tokio::fs::read_dir(&cache_dir).await {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "found": false, "error": "AWS SSO cache directory not found" })),
            )
                .into_response();
        }
    };

    let mut files = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("json") {
            files.push(p);
        }
    }
    // Check kiro-auth-token.json first
    files.sort_by_key(|p| {
        if p.file_name().and_then(|n| n.to_str()) == Some("kiro-auth-token.json") {
            0
        } else {
            1
        }
    });

    for path in files {
        let Ok(raw) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let refresh = val
            .get("refreshToken")
            .or_else(|| val.get("refresh_token"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if refresh.starts_with("aorAAAAAG") || path.file_name().and_then(|n| n.to_str()) == Some("kiro-auth-token.json") {
            if !refresh.is_empty() {
                return Json(json!({
                    "found": true,
                    "refreshToken": refresh,
                    "accessToken": val.get("accessToken").or_else(|| val.get("access_token")).cloned().unwrap_or(Value::Null),
                    "clientId": val.get("clientId").cloned().unwrap_or(Value::Null),
                    "clientSecret": val.get("clientSecret").cloned().unwrap_or(Value::Null),
                    "region": val.get("region").and_then(|v| v.as_str()).unwrap_or("us-east-1"),
                    "profileArn": val.get("profileArn").cloned().unwrap_or(Value::Null),
                    "authMethod": val.get("authMethod").and_then(|v| v.as_str()).unwrap_or("idc"),
                    "source": path.to_string_lossy(),
                }))
                .into_response();
            }
        }
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "found": false, "error": "No Kiro refresh token found in ~/.aws/sso/cache" })),
    )
        .into_response()
}

// ==================== KIRO SOCIAL OAUTH ====================

fn kiro_social_base() -> String {
    std::env::var("KIRO_SOCIAL_AUTH_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://prod.us-east-1.auth.desktop.kiro.dev".to_string())
}

#[derive(Deserialize, Default)]
pub struct KiroSocialQuery {
    provider: Option<String>,
    redirect_uri: Option<String>,
}

/// GET /api/oauth/kiro/social-authorize
pub async fn kiro_social_authorize(
    State(state): State<AppState>,
    Query(q): Query<KiroSocialQuery>,
) -> Response {
    let idp = match q.provider.as_deref().unwrap_or("google").to_ascii_lowercase().as_str() {
        "github" => "Github",
        _ => "Google",
    };
    let redirect_uri = q
        .redirect_uri
        .unwrap_or_else(|| "kiro://kiro.kiroAgent/authenticate-success".to_string());
    let (verifier, challenge) = crate::routes::oauth::generate_pkce_pair();
    let oauth_state = uuid::Uuid::new_v4().to_string();

    if let Ok(mut map) = state.oauth_sessions.lock() {
        map.insert(
            oauth_state.clone(),
            json!({
                "provider": "kiro-social",
                "idp": idp,
                "redirectUri": redirect_uri,
                "codeVerifier": verifier,
                "createdAt": chrono::Utc::now().timestamp(),
            }),
        );
    }

    let base = kiro_social_base();
    let mut auth_url = match url::Url::parse(&format!("{base}/login")) {
        Ok(u) => u,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("Invalid KIRO_SOCIAL_AUTH_URL: {e}") }))).into_response();
        }
    };
    {
        let mut pairs = auth_url.query_pairs_mut();
        pairs.append_pair("idp", idp);
        pairs.append_pair("redirect_uri", &redirect_uri);
        pairs.append_pair("code_challenge", &challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", &oauth_state);
    }
    Json(json!({
        "authUrl": auth_url.to_string(),
        "state": oauth_state,
        "provider": idp.to_ascii_lowercase(),
        "codeChallengeMethod": "S256",
        "redirectUri": redirect_uri,
    }))
    .into_response()
}

/// POST /api/oauth/kiro/social-exchange
pub async fn kiro_social_exchange(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("").trim();
    let req_state = body.get("state").and_then(|v| v.as_str()).unwrap_or("").trim();
    if code.is_empty() || req_state.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "code and state are required" }))).into_response();
    }
    let session = state.oauth_sessions.lock().ok().and_then(|mut m| m.remove(req_state));
    let Some(session) = session else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid or expired OAuth state" }))).into_response();
    };
    if session.get("provider").and_then(|v| v.as_str()) != Some("kiro-social") {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "OAuth state does not match kiro social flow" }))).into_response();
    }

    let verifier = session.get("codeVerifier").and_then(|v| v.as_str()).unwrap_or("");
    let redirect_uri = session.get("redirectUri").and_then(|v| v.as_str()).unwrap_or("");
    let base = kiro_social_base();
    let token_url = format!("{base}/oauth/token");
    if let Err(msg) = validate_external_url(&token_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    let resp = match state
        .http_client
        .post(&token_url)
        .header("content-type", "application/json")
        .json(&json!({
            "code": code,
            "code_verifier": verifier,
            "redirect_uri": redirect_uri,
        }))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response();
        }
    };
    if !resp.status().is_success() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": format!("Kiro social token exchange failed (HTTP {})", resp.status().as_u16()) })),
        )
            .into_response();
    }
    let tokens: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let access_token = tokens.get("accessToken").or_else(|| tokens.get("access_token")).and_then(|v| v.as_str()).unwrap_or("");
    if access_token.is_empty() {
        return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Kiro did not return accessToken" }))).into_response();
    }
    let email = decode_jwt_email(access_token);
    let now = chrono::Utc::now().to_rfc3339();
    let conn = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "provider": "kiro",
        "authType": "oauth",
        "name": email.as_deref().map(|e| format!("Kiro ({e})")).unwrap_or_else(|| "Kiro (Social)".into()),
        "email": email,
        "accessToken": access_token,
        "refreshToken": tokens.get("refreshToken").or_else(|| tokens.get("refresh_token")).cloned().unwrap_or(Value::Null),
        "providerSpecificData": {
            "authMethod": "social",
            "profileArn": tokens.get("profileArn").cloned().unwrap_or(Value::Null),
        },
        "isActive": true,
        "testStatus": "active",
        "createdAt": now,
        "updatedAt": now,
    });
    if state.db.upsert_connection(&conn).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save Kiro connection" }))).into_response();
    }
    state.notify_connection_change("created", conn["id"].as_str(), Some("kiro")).await;
    // Never echo secrets back
    Json(json!({
        "success": true,
        "connection": {
            "id": conn["id"],
            "provider": "kiro",
            "authType": "oauth",
            "name": conn["name"],
            "email": conn["email"],
            "testStatus": "active",
        }
    }))
    .into_response()
}

// ==================== PROXY-POOL RELAY DEPLOYERS ====================

fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

async fn save_deployed_proxy_pool(
    state: &AppState,
    name: &str,
    proxy_url: &str,
    platform: &str,
    meta: Value,
) -> Response {
    let now = chrono::Utc::now().to_rfc3339();
    let pool = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "name": name,
        "proxyUrl": proxy_url,
        "type": platform,
        "status": "active",
        "isActive": true,
        "meta": meta,
        "createdAt": now,
        "updatedAt": now,
    });
    if state.db.upsert_proxy_pool(&pool).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Relay deployed, but failed to persist proxy pool record" })),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(json!({ "success": true, "proxyPool": pool })),
    )
        .into_response()
}

const RELAY_WORKER_JS: &str = r#"export default {
  async fetch(req) {
    const target = req.headers.get("x-target-url");
    if (!target) return new Response("ultraroute-relay ok", { status: 200 });
    return fetch(target, { method: req.method, headers: req.headers, body: req.body });
  }
};"#;

/// POST /api/proxy-pools/cloudflare-deploy
pub async fn cloudflare_deploy(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let account_id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("").trim();
    let api_token = body.get("apiToken").and_then(|v| v.as_str()).unwrap_or("").trim();
    let worker_name = body
        .get("workerName")
        .or_else(|| body.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("ultraroute-relay")
        .trim()
        .to_ascii_lowercase();
    if account_id.is_empty() || api_token.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "accountId and apiToken are required" }))).into_response();
    }
    if !is_valid_slug(&worker_name) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "workerName must be a lowercase DNS-safe slug" }))).into_response();
    }
    let api_base = std::env::var("CLOUDFLARE_API_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.cloudflare.com".into());
    let api_base = api_base.trim_end_matches('/');
    let deploy_url = format!("{api_base}/client/v4/accounts/{account_id}/workers/scripts/{worker_name}");
    if let Err(msg) = validate_external_url(&deploy_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    let form = reqwest::multipart::Form::new()
        .part(
            "metadata",
            reqwest::multipart::Part::text(json!({ "main_module": "worker.js", "compatibility_date": "2024-11-01" }).to_string())
                .mime_str("application/json")
                .unwrap(),
        )
        .part(
            "worker.js",
            reqwest::multipart::Part::text(RELAY_WORKER_JS.to_string())
                .file_name("worker.js")
                .mime_str("application/javascript+module")
                .unwrap(),
        );
    let resp = match state
        .http_client
        .put(&deploy_url)
        .header("Authorization", format!("Bearer {api_token}"))
        .multipart(form)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    };
    if !resp.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("Cloudflare deploy failed (HTTP {})", resp.status().as_u16()) })),
        )
            .into_response();
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let subdomain = data
        .get("result")
        .and_then(|r| r.get("subdomain"))
        .and_then(|v| v.as_str())
        .unwrap_or("workers.dev");
    let proxy_url = format!("https://{worker_name}.{subdomain}");
    save_deployed_proxy_pool(
        &state,
        &worker_name,
        &proxy_url,
        "cloudflare",
        json!({ "accountId": account_id, "workerName": worker_name }),
    )
    .await
}

/// POST /api/proxy-pools/deno-deploy
pub async fn deno_deploy(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let token = body.get("accessToken").or_else(|| body.get("token")).and_then(|v| v.as_str()).unwrap_or("").trim();
    let project_name = body
        .get("projectName")
        .or_else(|| body.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("ultraroute-relay")
        .trim()
        .to_ascii_lowercase();
    if token.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "accessToken is required" }))).into_response();
    }
    if !is_valid_slug(&project_name) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "projectName must be a lowercase DNS-safe slug" }))).into_response();
    }
    let api_base = std::env::var("DENO_API_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.deno.com".into());
    let deploy_url = format!("{}/v1/projects", api_base.trim_end_matches('/'));
    if let Err(msg) = validate_external_url(&deploy_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let resp = match state
        .http_client
        .post(&deploy_url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "name": project_name }))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    };
    if !resp.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("Deno Deploy failed (HTTP {})", resp.status().as_u16()) })),
        )
            .into_response();
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let proxy_url = data
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("https://{project_name}.deno.dev"));
    save_deployed_proxy_pool(
        &state,
        &project_name,
        &proxy_url,
        "deno",
        json!({ "projectId": data.get("id").cloned().unwrap_or(Value::Null) }),
    )
    .await
}

/// POST /api/proxy-pools/vercel-deploy
pub async fn vercel_deploy(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let token = body.get("accessToken").or_else(|| body.get("token")).and_then(|v| v.as_str()).unwrap_or("").trim();
    let project_name = body
        .get("projectName")
        .or_else(|| body.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("ultraroute-relay")
        .trim()
        .to_ascii_lowercase();
    if token.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "accessToken is required" }))).into_response();
    }
    if !is_valid_slug(&project_name) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "projectName must be a lowercase DNS-safe slug" }))).into_response();
    }
    let api_base = std::env::var("VERCEL_API_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.vercel.com".into());
    let deploy_url = format!("{}/v13/deployments", api_base.trim_end_matches('/'));
    if let Err(msg) = validate_external_url(&deploy_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let resp = match state
        .http_client
        .post(&deploy_url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({
            "name": project_name,
            "files": [{ "file": "api/index.js", "data": RELAY_WORKER_JS }],
            "projectSettings": { "framework": Value::Null }
        }))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    };
    if !resp.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("Vercel deploy failed (HTTP {})", resp.status().as_u16()) })),
        )
            .into_response();
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let host = data
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let proxy_url = if host.starts_with("http") {
        host.to_string()
    } else if !host.is_empty() {
        format!("https://{host}")
    } else {
        format!("https://{project_name}.vercel.app")
    };
    save_deployed_proxy_pool(
        &state,
        &project_name,
        &proxy_url,
        "vercel",
        json!({ "deploymentId": data.get("id").cloned().unwrap_or(Value::Null) }),
    )
    .await
}

// ==================== COWORK MCP & SETTINGS ====================

fn mcp_registry_cache() -> &'static Mutex<Option<(Instant, Value)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[derive(Deserialize, Default)]
pub struct McpRegistryQuery {
    search: Option<String>,
    q: Option<String>,
}

/// GET /api/cli-tools/cowork-mcp-registry
pub async fn cowork_mcp_registry(
    State(state): State<AppState>,
    Query(q): Query<McpRegistryQuery>,
) -> Response {
    let base_val = {
        let cached = mcp_registry_cache()
            .lock()
            .ok()
            .and_then(|g| g.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(3600)).map(|(_, v)| v.clone()));
        if let Some(v) = cached {
            v
        } else {
            let url = std::env::var("MCP_REGISTRY_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "https://registry.modelcontextprotocol.io/v0/servers".into());
            if let Err(msg) = validate_external_url(&url, state.config.allow_private_upstreams) {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
            }
            match state.http_client.get(&url).timeout(Duration::from_secs(10)).send().await {
                Ok(r) if r.status().is_success() => {
                    let v: Value = r.json().await.unwrap_or_else(|_| json!({ "servers": [] }));
                    if let Ok(mut g) = mcp_registry_cache().lock() {
                        *g = Some((Instant::now(), v.clone()));
                    }
                    v
                }
                Ok(r) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": format!("MCP registry returned HTTP {}", r.status().as_u16()) })),
                    )
                        .into_response();
                }
                Err(e) => {
                    return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response();
                }
            }
        }
    };

    let needle = q.search.or(q.q).unwrap_or_default().to_ascii_lowercase();
    if needle.is_empty() {
        return Json(base_val).into_response();
    }
    let filtered: Vec<Value> = base_val
        .get("servers")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|s| s.to_string().to_ascii_lowercase().contains(&needle))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Json(json!({ "servers": filtered })).into_response()
}

/// POST /api/cli-tools/cowork-mcp-tools
pub async fn cowork_mcp_tools(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    if url.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "url is required" }))).into_response();
    }
    if let Err(msg) = validate_external_url(url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    let mut req = state
        .http_client
        .post(url)
        .timeout(Duration::from_secs(8))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }));
    if let Some(hdrs) = body.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in hdrs {
            if let Some(s) = v.as_str() {
                req = req.header(k.as_str(), s);
            }
        }
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    };
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("MCP server returned HTTP {status}") })),
        )
            .into_response();
    }
    let parsed: Value = if ct.contains("event-stream") {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:").map(|d| d.trim()))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v.get("result").is_some())
            .unwrap_or_else(|| json!({ "result": { "tools": [] } }))
    } else {
        serde_json::from_str(&text).unwrap_or_else(|_| json!({ "result": { "tools": [] } }))
    };
    let tools = parsed
        .get("result")
        .and_then(|r| r.get("tools"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    Json(json!({ "tools": tools })).into_response()
}

/// GET /api/cli-tools/cowork-settings
pub async fn cowork_settings_get() -> Response {
    Json(json!({
        "enabled": false,
        "installed": false,
        "disabledReason": "Cowork is disabled for security.",
    }))
    .into_response()
}

/// POST /api/cli-tools/cowork-settings — intentionally disabled (403) matching Node RCE safeguard.
pub async fn cowork_settings_post() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": "Cowork is disabled" }))).into_response()
}

/// DELETE /api/cli-tools/cowork-settings
pub async fn cowork_settings_delete() -> Response {
    Json(json!({ "success": true, "removed": true })).into_response()
}

// ==================== ANTIGRAVITY MITM ====================

/// GET /api/cli-tools/antigravity-mitm
pub async fn antigravity_mitm_get(State(state): State<AppState>) -> Response {
    let dns_enabled = state
        .db
        .kv_get("mitm", "dnsStatus")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.get("enabled").and_then(|b| b.as_bool()))
        .unwrap_or(false);
    Json(json!({
        "running": false,
        "dnsEnabled": dns_enabled,
        "caInstalled": false,
        "port": 443,
        "supportedInStandaloneRust": false,
        "note": "Privileged /etc/hosts, root CA, and port 443 MITM interception require host root privileges.",
    }))
    .into_response()
}

/// POST / PATCH / DELETE /api/cli-tools/antigravity-mitm
pub async fn antigravity_mitm_privileged() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "Privileged MITM operations (/etc/hosts, OS root CA trust, port 443 bind) are disabled in standalone Rust mode."
        })),
    )
        .into_response()
}

/// GET /api/cli-tools/antigravity-mitm/alias
pub async fn antigravity_mitm_alias_get(State(state): State<AppState>) -> Response {
    let aliases = state.db.kv_get_all("mitmAlias").await.unwrap_or_default();
    let map: serde_json::Map<String, Value> = aliases.into_iter().collect();
    Json(json!({ "aliases": Value::Object(map) })).into_response()
}

/// PUT /api/cli-tools/antigravity-mitm/alias — gated on DNS enabled (403 when disabled).
pub async fn antigravity_mitm_alias_put(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let dns_enabled = state
        .db
        .kv_get("mitm", "dnsStatus")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.get("enabled").and_then(|b| b.as_bool()))
        .unwrap_or(false);
    if !dns_enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "MITM DNS is not enabled" })),
        )
            .into_response();
    }
    let Some(obj) = body.get("aliases").and_then(|v| v.as_object()).or_else(|| body.as_object()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "aliases object required" }))).into_response();
    };
    for (k, v) in obj {
        let _ = state.db.kv_set("mitmAlias", k, v).await;
    }
    Json(json!({ "success": true })).into_response()
}

// ==================== NATIVE TUNNEL MANAGEMENT ====================

struct TunnelState {
    provider: Option<String>,
    public_url: Option<String>,
    pid: Option<u32>,
    child: Option<tokio::process::Child>,
}

fn tunnel_state() -> &'static tokio::sync::Mutex<TunnelState> {
    static STATE: OnceLock<tokio::sync::Mutex<TunnelState>> = OnceLock::new();
    STATE.get_or_init(|| {
        tokio::sync::Mutex::new(TunnelState {
            provider: None,
            public_url: None,
            pid: None,
            child: None,
        })
    })
}

fn which_binary(name: &str) -> Option<String> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

pub async fn current_tunnel_snapshot() -> Value {
    let cf = which_binary("cloudflared").is_some();
    let ts = which_binary("tailscale").is_some();
    let mut guard = tunnel_state().lock().await;
    let running = if let Some(child) = guard.child.as_mut() {
        matches!(child.try_wait(), Ok(None))
    } else {
        false
    };
    if !running && guard.child.is_some() {
        guard.child = None;
        guard.pid = None;
        guard.public_url = None;
        guard.provider = None;
    }
    json!({
        "enabled": running,
        "running": running,
        "url": guard.public_url,
        "publicUrl": guard.public_url,
        "provider": guard.provider,
        "pid": guard.pid,
        "cloudflaredInstalled": cf,
        "tailscaleInstalled": ts,
        "runtime": "rust",
    })
}

/// POST /api/tunnel/{action} — direct binary execution, zero shell.
pub async fn tunnel_action(
    State(state): State<AppState>,
    axum::extract::Path(action): axum::extract::Path<String>,
) -> Response {
    match action.as_str() {
        "enable" => {
            let Some(bin) = which_binary("cloudflared") else {
                return (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(json!({
                        "error": "External executable 'cloudflared' is not installed on this host.",
                        "externalExecutable": "cloudflared",
                        "installed": false,
                    })),
                )
                    .into_response();
            };
            let local_url = format!("http://127.0.0.1:{}", state.config.port);
            let mut child = match Command::new(bin)
                .args(["tunnel", "--url", &local_url, "--no-autoupdate"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
                }
            };
            let pid = child.id();
            let mut captured_url: Option<String> = None;
            if let Some(stderr) = child.stderr.take() {
                let mut lines = BufReader::new(stderr).lines();
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    match tokio::time::timeout(Duration::from_millis(400), lines.next_line()).await {
                        Ok(Ok(Some(line))) => {
                            if let Some(pos) = line.find("https://") {
                                let candidate = line[pos..]
                                    .split_whitespace()
                                    .next()
                                    .unwrap_or("")
                                    .trim_end_matches('|');
                                if candidate.contains("trycloudflare.com") {
                                    captured_url = Some(candidate.to_string());
                                    break;
                                }
                            }
                        }
                        Ok(Ok(None)) => break,
                        _ => {}
                    }
                }
            }
            let mut guard = tunnel_state().lock().await;
            if let Some(mut old) = guard.child.take() {
                let _ = old.kill().await;
            }
            guard.provider = Some("cloudflared".into());
            guard.public_url = captured_url.clone();
            guard.pid = pid;
            guard.child = Some(child);
            Json(json!({ "success": true, "provider": "cloudflared", "url": captured_url, "pid": pid })).into_response()
        }
        "disable" => {
            let mut guard = tunnel_state().lock().await;
            if let Some(mut child) = guard.child.take() {
                let _ = child.kill().await;
            }
            guard.provider = None;
            guard.public_url = None;
            guard.pid = None;
            Json(json!({ "success": true, "running": false })).into_response()
        }
        "tailscale-enable" => {
            let Some(bin) = which_binary("tailscale") else {
                return (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(json!({
                        "error": "External executable 'tailscale' is not installed on this host.",
                        "externalExecutable": "tailscale",
                        "installed": false,
                    })),
                )
                    .into_response();
            };
            let target = format!("http://127.0.0.1:{}", state.config.port);
            let status = Command::new(bin)
                .args(["funnel", "--bg", &target])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            match status {
                Ok(s) if s.success() => {
                    let mut guard = tunnel_state().lock().await;
                    guard.provider = Some("tailscale".into());
                    Json(json!({ "success": true, "provider": "tailscale" })).into_response()
                }
                _ => (StatusCode::BAD_GATEWAY, Json(json!({ "error": "tailscale funnel failed" }))).into_response(),
            }
        }
        "tailscale-disable" => {
            if let Some(bin) = which_binary("tailscale") {
                let _ = Command::new(bin)
                    .args(["funnel", "reset"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
            let mut guard = tunnel_state().lock().await;
            guard.provider = None;
            guard.public_url = None;
            guard.pid = None;
            Json(json!({ "success": true, "running": false })).into_response()
        }
        "tailscale-install" => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": "Automated package installation is disabled for security. Install 'tailscale' manually on the host.",
                "externalExecutable": "tailscale",
            })),
        )
            .into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({ "error": format!("Unknown tunnel action: {action}") }))).into_response(),
    }
}

// ==================== LEONARDO ADMIN CONFIG (KV) ====================

async fn load_leonardo_config(state: &AppState) -> Value {
    state
        .db
        .kv_get("leonardo", "admin_config")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "models": [], "defaults": {} }))
}

/// GET /api/automation/leonardo
pub async fn leonardo_get(State(state): State<AppState>) -> Response {
    let cfg = load_leonardo_config(&state).await;
    Json(json!({ "config": cfg, "supportedInStandaloneRust": true })).into_response()
}

/// PUT /api/automation/leonardo
pub async fn leonardo_put(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let cfg = body.get("config").cloned().unwrap_or(body);
    if !cfg.is_object() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "config must be a JSON object" }))).into_response();
    }
    if state.db.kv_set("leonardo", "admin_config", &cfg).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save Leonardo config" }))).into_response();
    }
    Json(json!({ "success": true, "config": cfg })).into_response()
}

/// POST /api/automation/leonardo — supports `add-model`, `update-model`, `delete-model`.
pub async fn leonardo_post(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let mut cfg = load_leonardo_config(&state).await;
    let models = cfg
        .as_object_mut()
        .and_then(|o| o.entry("models").or_insert_with(|| json!([])).as_array_mut());
    let Some(models) = models else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Invalid stored Leonardo config" }))).into_response();
    };

    match action {
        "add-model" => {
            let Some(model) = body.get("model").filter(|v| v.is_object()).cloned() else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "model object is required" }))).into_response();
            };
            models.push(model);
        }
        "update-model" => {
            let id = body
                .get("id")
                .or_else(|| body.get("model").and_then(|m| m.get("id")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let Some(patch) = body.get("model").filter(|v| v.is_object()).cloned() else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "model object is required" }))).into_response();
            };
            if let Some(existing) = models.iter_mut().find(|m| m.get("id").and_then(|v| v.as_str()) == Some(id)) {
                *existing = patch;
            } else {
                return (StatusCode::NOT_FOUND, Json(json!({ "error": "Model not found" }))).into_response();
            }
        }
        "delete-model" => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let before = models.len();
            models.retain(|m| m.get("id").and_then(|v| v.as_str()) != Some(id));
            if models.len() == before {
                return (StatusCode::NOT_FOUND, Json(json!({ "error": "Model not found" }))).into_response();
            }
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Unsupported Leonardo action: {action}") })),
            )
                .into_response();
        }
    }

    if state.db.kv_set("leonardo", "admin_config", &cfg).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save Leonardo config" }))).into_response();
    }
    Json(json!({ "success": true, "config": cfg })).into_response()
}
