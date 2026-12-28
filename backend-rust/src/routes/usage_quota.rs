//! Native Rust port of GET /api/usage/{connectionId} across all 16 providers
//! with pre-poll OAuth/cookie credential refresh and single force-refresh retry.

use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use serde_json::{json, Map, Value};
use std::time::Duration;

const USAGE_APIKEY_PROVIDERS: &[&str] = &[
    "glm",
    "glm-cn",
    "minimax",
    "minimax-cn",
    "codebuddy",
    "cloudflare-ai",
];

const AUTH_EXPIRED_PATTERNS: &[&str] = &[
    "expired",
    "authentication",
    "unauthorized",
    "401",
    "re-authorize",
];

const ANTIGRAVITY_IMPORTANT_MODELS: &[&str] = &[
    "gemini-3-flash-agent",
    "gemini-3.5-flash-low",
    "gemini-3.5-flash-extra-low",
    "gemini-pro-agent",
    "gemini-3.1-pro-low",
    "claude-sonnet-4-6",
    "claude-opus-4-6-thinking",
    "gpt-oss-120b-medium",
    "gemini-3-flash",
];

const ANTIGRAVITY_CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const ANTIGRAVITY_CLIENT_SECRET: &str = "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";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const DEFAULT_KIRO_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";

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

fn is_auth_expired_message(usage: &Value) -> bool {
    let Some(msg) = usage.get("message").and_then(|v| v.as_str()) else {
        return false;
    };
    let lc = msg.to_ascii_lowercase();
    AUTH_EXPIRED_PATTERNS.iter().any(|p| lc.contains(p))
}

fn parse_reset_time(v: Option<&Value>) -> Value {
    let Some(val) = v else {
        return Value::Null;
    };
    if val.is_null() {
        return Value::Null;
    }
    if let Some(num) = val.as_f64() {
        if num.is_finite() && num > 0.0 {
            let ms = if num < 1e12 { (num * 1000.0) as i64 } else { num as i64 };
            if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                return Value::String(dt.to_rfc3339());
            }
        }
        return Value::Null;
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Value::Null;
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(num) = trimmed.parse::<i64>() {
                let ms = if num < 1_000_000_000_000 { num * 1000 } else { num };
                if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                    return Value::String(dt.to_rfc3339());
                }
            }
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
            return Value::String(dt.with_timezone(&Utc).to_rfc3339());
        }
    }
    Value::Null
}

fn to_f64(v: Option<&Value>, fallback: f64) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(fallback),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(fallback),
        _ => fallback,
    }
}

fn needs_token_refresh(conn: &Value) -> bool {
    let access = conn
        .get("accessToken")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let refresh = conn
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if access.is_empty() {
        return !refresh.is_empty();
    }
    let exp_str = conn
        .get("expiresAt")
        .or_else(|| conn.get("tokenExpiresAt"))
        .and_then(|v| v.as_str());
    let Some(exp_str) = exp_str else {
        return false;
    };
    let Ok(exp) = chrono::DateTime::parse_from_rfc3339(exp_str) else {
        return false;
    };
    let lead = chrono::Duration::minutes(5);
    exp.with_timezone(&Utc) <= Utc::now() + lead
}

async fn refresh_credentials(
    state: &AppState,
    conn: &Value,
    force: bool,
) -> Result<(Value, bool), String> {
    let provider = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    if !force && !needs_token_refresh(conn) {
        return Ok((conn.clone(), false));
    }

    let refresh_token = conn
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if refresh_token.is_empty() && provider != "github" {
        if conn
            .get("accessToken")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            return Ok((conn.clone(), false));
        }
        return Err("No refresh token available. Please re-authorize the connection.".to_string());
    }

    let allow_private = state.config.allow_private_upstreams;
    let psd = conn.get("providerSpecificData").and_then(|v| v.as_object());

    async fn send_json_if_ok(req: reqwest::RequestBuilder) -> Option<Value> {
        let resp = req.timeout(Duration::from_secs(12)).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json().await.ok()
    }

    let refresh_result: Option<Value> = match provider {
        "claude" => {
            let url = env_override(
                "CLAUDE_TOKEN_URL",
                "https://console.anthropic.com/v1/oauth/token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            let client_id = std::env::var("CLAUDE_OAUTH_CLIENT_ID")
                .unwrap_or_else(|_| "9d1c250a-e61b-44d9-88ed-5944d1962f5e".to_string());
            send_json_if_ok(state.http_client.post(&url).json(&json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": client_id,
            })))
            .await
        }
        "codex" => {
            let url = env_override(
                "CODEX_TOKEN_URL",
                "https://auth.openai.com/oauth/token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            send_json_if_ok(state.http_client.post(&url).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", CODEX_CLIENT_ID),
                ("refresh_token", refresh_token.as_str()),
            ]))
            .await
        }
        "xai" => {
            let url = env_override(
                "XAI_TOKEN_URL",
                "https://auth.x.ai/oauth2/token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            send_json_if_ok(state.http_client.post(&url).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", XAI_CLIENT_ID),
                ("refresh_token", refresh_token.as_str()),
            ]))
            .await
        }
        "antigravity" | "gemini-cli" => {
            let url = env_override(
                "GOOGLE_TOKEN_URL",
                "https://oauth2.googleapis.com/token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            let cid = std::env::var(format!("{}_OAUTH_CLIENT_ID", provider.to_ascii_uppercase().replace('-', "_")))
                .unwrap_or_else(|_| ANTIGRAVITY_CLIENT_ID.to_string());
            let csec = std::env::var(format!("{}_OAUTH_CLIENT_SECRET", provider.to_ascii_uppercase().replace('-', "_")))
                .unwrap_or_else(|_| ANTIGRAVITY_CLIENT_SECRET.to_string());
            send_json_if_ok(state.http_client.post(&url).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", cid.as_str()),
                ("client_secret", csec.as_str()),
                ("refresh_token", refresh_token.as_str()),
            ]))
            .await
        }
        "qwen" => {
            let url = env_override(
                "QWEN_TOKEN_URL",
                "https://chat.qwen.ai/api/v1/oauth2/token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            let cid = std::env::var("QWEN_OAUTH_CLIENT_ID").unwrap_or_default();
            send_json_if_ok(state.http_client.post(&url).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", cid.as_str()),
                ("refresh_token", refresh_token.as_str()),
            ]))
            .await
        }
        "iflow" => {
            let url = env_override(
                "IFLOW_TOKEN_URL",
                "https://iflow.cn/oauth/token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            send_json_if_ok(state.http_client.post(&url).form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
            ]))
            .await
        }
        "github" => {
            if refresh_token.is_empty() {
                return Ok((conn.clone(), false));
            }
            let url = env_override(
                "GITHUB_TOKEN_URL",
                "https://github.com/login/oauth/access_token",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            let cid = std::env::var("GITHUB_OAUTH_CLIENT_ID").unwrap_or_default();
            send_json_if_ok(
                state
                    .http_client
                    .post(&url)
                    .header(header::ACCEPT, "application/json")
                    .form(&[
                        ("grant_type", "refresh_token"),
                        ("client_id", cid.as_str()),
                        ("refresh_token", refresh_token.as_str()),
                    ]),
            )
            .await
        }
        "qoder" => {
            let url = env_override(
                "QODER_REFRESH_URL",
                "https://openapi.qoder.sh/api/v2/auth/refresh",
                allow_private,
            );
            validate_external_url(&url, allow_private)?;
            send_json_if_ok(
                state
                    .http_client
                    .post(&url)
                    .json(&json!({ "refresh_token": refresh_token })),
            )
            .await
        }
        "kiro" => {
            let auth_method = psd
                .and_then(|p| p.get("authMethod").and_then(|v| v.as_str()))
                .unwrap_or("idc");
            if auth_method == "google" || auth_method == "github" {
                let url = env_override(
                    "KIRO_SOCIAL_REFRESH_URL",
                    "https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken",
                    allow_private,
                );
                validate_external_url(&url, allow_private)?;
                send_json_if_ok(
                    state
                        .http_client
                        .post(&url)
                        .json(&json!({ "refreshToken": refresh_token })),
                )
                .await
            } else {
                let region = psd
                    .and_then(|p| p.get("region").and_then(|v| v.as_str()))
                    .unwrap_or("us-east-1");
                let cid = psd
                    .and_then(|p| p.get("clientId").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let csec = psd
                    .and_then(|p| p.get("clientSecret").and_then(|v| v.as_str()))
                    .unwrap_or("");
                if cid.is_empty() || csec.is_empty() {
                    return Ok((conn.clone(), false));
                }
                let default_url = format!("https://oidc.{region}.amazonaws.com/token");
                let url = env_override("KIRO_TOKEN_URL", &default_url, allow_private);
                validate_external_url(&url, allow_private)?;
                send_json_if_ok(state.http_client.post(&url).json(&json!({
                    "clientId": cid,
                    "clientSecret": csec,
                    "grantType": "refresh_token",
                    "refreshToken": refresh_token,
                })))
                .await
            }
        }
        _ => None,
    };

    let Some(res) = refresh_result else {
        if conn
            .get("accessToken")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            return Ok((conn.clone(), false));
        }
        return Err("Failed to refresh credentials. Please re-authorize the connection.".to_string());
    };

    let mut updated = conn.clone();
    let now = Utc::now().to_rfc3339();
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("updatedAt".to_string(), Value::String(now.clone()));
        obj.insert("lastRefreshAt".to_string(), Value::String(now));
        if let Some(at) = res
            .get("access_token")
            .or_else(|| res.get("accessToken"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            obj.insert("accessToken".to_string(), Value::String(at.to_string()));
        }
        if let Some(rt) = res
            .get("refresh_token")
            .or_else(|| res.get("refreshToken"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            obj.insert("refreshToken".to_string(), Value::String(rt.to_string()));
        }
        if let Some(idt) = res
            .get("id_token")
            .or_else(|| res.get("idToken"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            obj.insert("idToken".to_string(), Value::String(idt.to_string()));
        }
        if let Some(secs) = res
            .get("expires_in")
            .or_else(|| res.get("expiresIn"))
            .and_then(|v| v.as_i64())
        {
            let exp = (Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339();
            obj.insert("expiresAt".to_string(), Value::String(exp));
            obj.insert("expiresIn".to_string(), json!(secs));
        } else if let Some(exp) = res.get("expiresAt").and_then(|v| v.as_str()) {
            obj.insert("expiresAt".to_string(), Value::String(exp.to_string()));
        }
    }
    let _ = state.db.upsert_connection(&updated).await;
    Ok((updated, true))
}

async fn get_github_usage(state: &AppState, access_token: &str) -> Result<Value, String> {
    if access_token.is_empty() {
        return Err("No GitHub access token available. Please re-authorize the connection.".into());
    }
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "GITHUB_USAGE_URL",
        "https://api.github.com/copilot_internal/user",
        allow_private,
    );
    validate_external_url(&url, allow_private)?;
    let resp = state
        .http_client
        .get(&url)
        .header(header::AUTHORIZATION, format!("token {access_token}"))
        .header(header::ACCEPT, "application/json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header(header::USER_AGENT, "GitHubCopilotChat/0.26.7")
        .header("Editor-Version", "vscode/1.100.0")
        .header("Editor-Plugin-Version", "copilot-chat/0.26.7")
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| redact_secrets(&e.to_string()))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("GitHub API error ({code}): {}", redact_secrets(&text)));
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if let Some(snapshots) = data.get("quota_snapshots").and_then(|v| v.as_object()) {
        let reset_at = parse_reset_time(data.get("quota_reset_date"));
        let fmt_snap = |q: Option<&Value>| -> Value {
            let Some(q) = q else {
                return json!({ "used": 0, "total": 0, "unlimited": true, "resetAt": reset_at });
            };
            let ent = to_f64(q.get("entitlement"), 0.0);
            let rem = to_f64(q.get("remaining"), 0.0);
            json!({
                "used": ent - rem,
                "total": ent,
                "remaining": rem,
                "unlimited": q.get("unlimited").and_then(|v| v.as_bool()).unwrap_or(false),
                "resetAt": reset_at,
            })
        };
        return Ok(json!({
            "plan": data.get("copilot_plan").cloned().unwrap_or(Value::Null),
            "resetDate": data.get("quota_reset_date").cloned().unwrap_or(Value::Null),
            "quotas": {
                "chat": fmt_snap(snapshots.get("chat")),
                "completions": fmt_snap(snapshots.get("completions")),
                "premium_interactions": fmt_snap(snapshots.get("premium_interactions")),
            }
        }));
    }
    if data.get("monthly_quotas").is_some() || data.get("limited_user_quotas").is_some() {
        let monthly = data.get("monthly_quotas").and_then(|v| v.as_object());
        let used = data.get("limited_user_quotas").and_then(|v| v.as_object());
        let reset_at = parse_reset_time(data.get("limited_user_reset_date"));
        return Ok(json!({
            "plan": data.get("copilot_plan").or_else(|| data.get("access_type_sku")).cloned().unwrap_or(Value::Null),
            "resetDate": data.get("limited_user_reset_date").cloned().unwrap_or(Value::Null),
            "quotas": {
                "chat": {
                    "used": to_f64(used.and_then(|u| u.get("chat")), 0.0),
                    "total": to_f64(monthly.and_then(|m| m.get("chat")), 0.0),
                    "unlimited": false,
                    "resetAt": reset_at,
                },
                "completions": {
                    "used": to_f64(used.and_then(|u| u.get("completions")), 0.0),
                    "total": to_f64(monthly.and_then(|m| m.get("completions")), 0.0),
                    "unlimited": false,
                    "resetAt": reset_at,
                }
            }
        }));
    }
    Ok(json!({ "message": "GitHub Copilot connected. Unable to parse quota data." }))
}

fn normalize_project_id(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        let t = s.trim();
        return if t.is_empty() { None } else { Some(t.to_string()) };
    }
    v.get("id")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

async fn load_code_assist(state: &AppState, access_token: &str, mode_one: bool) -> Option<Value> {
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "CLOUDCODE_LOAD_URL",
        "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
        allow_private,
    );
    if validate_external_url(&url, allow_private).is_err() {
        return None;
    }
    let body = if mode_one {
        json!({ "metadata": { "ideType": "ANTIGRAVITY" }, "mode": 1 })
    } else {
        json!({ "metadata": { "ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED" } })
    };
    state
        .http_client
        .post(&url)
        .bearer_auth(access_token)
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success())?
        .json()
        .await
        .ok()
}

async fn get_gemini_usage(state: &AppState, access_token: &str, conn: &Value) -> Value {
    if access_token.is_empty() {
        return json!({ "plan": "Free", "message": "Gemini CLI access token not available." });
    }
    let mut project_id = normalize_project_id(
        conn.get("providerSpecificData")
            .and_then(|p| p.get("projectId"))
            .or_else(|| conn.get("projectId")),
    );
    let mut plan = "Free".to_string();
    if project_id.is_none() {
        if let Some(sub) = load_code_assist(state, access_token, false).await {
            project_id = normalize_project_id(sub.get("cloudaicompanionProject"));
            if let Some(t) = sub
                .get("currentTier")
                .and_then(|ct| ct.get("name"))
                .and_then(|v| v.as_str())
            {
                plan = t.to_string();
            }
        }
    }
    let Some(pid) = project_id else {
        return json!({
            "plan": plan,
            "message": "Gemini CLI project ID not available. Reconnect Gemini CLI, or configure a Google Cloud project with Gemini Code Assist access before checking quota."
        });
    };
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "GEMINI_QUOTA_URL",
        "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota",
        allow_private,
    );
    if validate_external_url(&url, allow_private).is_err() {
        return json!({ "plan": plan, "message": "Gemini CLI quota URL rejected." });
    }
    let resp = match state
        .http_client
        .post(&url)
        .bearer_auth(access_token)
        .json(&json!({ "project": pid }))
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Gemini CLI error: {}", redact_secrets(&e.to_string())) }),
    };
    if !resp.status().is_success() {
        return json!({ "plan": plan, "message": format!("Gemini CLI quota error ({}).", resp.status().as_u16()) });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let mut quotas = Map::new();
    if let Some(buckets) = data.get("buckets").and_then(|v| v.as_array()) {
        for b in buckets {
            let Some(mid) = b.get("modelId").and_then(|v| v.as_str()) else {
                continue;
            };
            if b.get("remainingFraction").is_none() {
                continue;
            }
            let frac = to_f64(b.get("remainingFraction"), 0.0);
            let total = 1000.0;
            let rem = (total * frac).round();
            let used = (total - rem).max(0.0);
            quotas.insert(
                mid.to_string(),
                json!({
                    "used": used,
                    "total": total,
                    "resetAt": parse_reset_time(b.get("resetTime")),
                    "remainingPercentage": frac * 100.0,
                    "unlimited": false,
                }),
            );
        }
    }
    json!({ "plan": plan, "quotas": quotas })
}

async fn get_antigravity_usage(state: &AppState, access_token: &str) -> Value {
    let sub_info = load_code_assist(state, access_token, true).await;
    let project_id = sub_info
        .as_ref()
        .and_then(|s| normalize_project_id(s.get("cloudaicompanionProject")));
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "ANTIGRAVITY_QUOTA_URL",
        "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
        allow_private,
    );
    if validate_external_url(&url, allow_private).is_err() {
        return json!({ "message": "Antigravity quota URL rejected.", "quotas": {} });
    }
    let body = match &project_id {
        Some(pid) => json!({ "project": pid }),
        None => json!({}),
    };
    let resp = match state
        .http_client
        .post(&url)
        .bearer_auth(access_token)
        .header("X-Client-Name", "antigravity")
        .header("X-Client-Version", "1.107.0")
        .header("x-request-source", "local")
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Antigravity error: {}", redact_secrets(&e.to_string())) }),
    };
    let code = resp.status().as_u16();
    if code == 403 {
        return json!({ "message": "Antigravity quota API access forbidden. Chat may still work.", "quotas": {} });
    }
    if code == 401 {
        return json!({ "message": "Antigravity quota API authentication expired. Chat may still work.", "quotas": {} });
    }
    if !resp.status().is_success() {
        return json!({ "message": format!("Antigravity error: Antigravity API error: {code}") });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let mut quotas = Map::new();
    if let Some(models) = data.get("models").and_then(|v| v.as_object()) {
        for (k, info) in models {
            if info.get("isInternal").and_then(|v| v.as_bool()).unwrap_or(false)
                || !ANTIGRAVITY_IMPORTANT_MODELS.contains(&k.as_str())
            {
                continue;
            }
            let Some(qi) = info.get("quotaInfo") else {
                continue;
            };
            let frac = to_f64(qi.get("remainingFraction"), 0.0);
            let total = 1000.0;
            let rem = (total * frac).round();
            let used = total - rem;
            quotas.insert(
                k.clone(),
                json!({
                    "used": used,
                    "total": total,
                    "resetAt": parse_reset_time(qi.get("resetTime")),
                    "remainingPercentage": frac * 100.0,
                    "unlimited": false,
                    "displayName": info.get("displayName").and_then(|v| v.as_str()).unwrap_or(k),
                }),
            );
        }
    }
    let plan = sub_info
        .as_ref()
        .and_then(|s| s.get("currentTier"))
        .and_then(|t| t.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown");
    json!({ "plan": plan, "quotas": quotas, "subscriptionInfo": sub_info })
}

async fn get_claude_usage(state: &AppState, access_token: &str) -> Value {
    let allow_private = state.config.allow_private_upstreams;
    let oauth_url = env_override(
        "CLAUDE_USAGE_URL",
        "https://api.anthropic.com/api/oauth/usage",
        allow_private,
    );
    let mut oauth_was_401 = false;
    if validate_external_url(&oauth_url, allow_private).is_ok() {
        if let Ok(resp) = state
            .http_client
            .get(&oauth_url)
            .bearer_auth(access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", "2023-06-01")
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            if resp.status().is_success() {
                let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                let mut quotas = Map::new();
                let mk = |w: &Value| -> Option<Value> {
                    let used = w.get("utilization")?.as_f64()?;
                    let rem = (100.0 - used).max(0.0);
                    Some(json!({
                        "used": used,
                        "total": 100,
                        "remaining": rem,
                        "remainingPercentage": rem,
                        "resetAt": parse_reset_time(w.get("resets_at")),
                        "unlimited": false,
                    }))
                };
                if let Some(w) = data.get("five_hour").and_then(mk) {
                    quotas.insert("session (5h)".to_string(), w);
                }
                if let Some(w) = data.get("seven_day").and_then(mk) {
                    quotas.insert("weekly (7d)".to_string(), w);
                }
                if let Some(obj) = data.as_object() {
                    for (k, v) in obj {
                        if let Some(model_name) = k.strip_prefix("seven_day_") {
                            if let Some(w) = mk(v) {
                                quotas.insert(format!("weekly {model_name} (7d)"), w);
                            }
                        }
                    }
                }
                return json!({
                    "plan": "Claude Code",
                    "extraUsage": data.get("extra_usage").cloned().unwrap_or(Value::Null),
                    "quotas": quotas,
                });
            }
            if resp.status().as_u16() == 401 {
                oauth_was_401 = true;
            }
        }
    }

    // Legacy settings + org usage fallback
    let settings_url = env_override(
        "CLAUDE_SETTINGS_URL",
        "https://api.anthropic.com/v1/settings",
        allow_private,
    );
    if validate_external_url(&settings_url, allow_private).is_ok() {
        if let Ok(sr) = state
            .http_client
            .get(&settings_url)
            .bearer_auth(access_token)
            .header("anthropic-version", "2023-06-01")
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            if sr.status().is_success() {
                let settings: Value = sr.json().await.unwrap_or_else(|_| json!({}));
                if let Some(org_id) = settings.get("organization_id").and_then(|v| v.as_str()) {
                    let org_base = env_override(
                        "CLAUDE_ORG_USAGE_BASE",
                        "https://api.anthropic.com/v1/organizations",
                        allow_private,
                    );
                    let org_url = format!("{}/{org_id}/usage", org_base.trim_end_matches('/'));
                    if validate_external_url(&org_url, allow_private).is_ok() {
                        if let Ok(ur) = state
                            .http_client
                            .get(&org_url)
                            .bearer_auth(access_token)
                            .header("anthropic-version", "2023-06-01")
                            .timeout(Duration::from_secs(12))
                            .send()
                            .await
                        {
                            if ur.status().is_success() {
                                let usage: Value = ur.json().await.unwrap_or_else(|_| json!({}));
                                return json!({
                                    "plan": settings.get("plan").and_then(|v| v.as_str()).unwrap_or("Unknown"),
                                    "organization": settings.get("organization_name").cloned().unwrap_or(Value::Null),
                                    "quotas": usage,
                                });
                            }
                        }
                    }
                }
                return json!({
                    "plan": settings.get("plan").and_then(|v| v.as_str()).unwrap_or("Unknown"),
                    "organization": settings.get("organization_name").cloned().unwrap_or(Value::Null),
                    "message": "Claude connected. Usage details require admin access.",
                });
            }
            if sr.status().as_u16() == 401 || oauth_was_401 {
                return json!({ "message": "Claude API authentication expired (401). Please re-authorize." });
            }
        }
    }
    if oauth_was_401 {
        return json!({ "message": "Claude API authentication expired (401). Please re-authorize." });
    }
    json!({ "message": "Claude connected. Usage API requires admin permissions." })
}

fn format_codex_window(w: &Value) -> Value {
    let used = to_f64(w.get("used_percent").or_else(|| w.get("percent_used")), 0.0).clamp(0.0, 100.0);
    json!({
        "used": used,
        "total": 100,
        "remaining": (100.0 - used).max(0.0),
        "resetAt": parse_reset_time(w.get("reset_at").or_else(|| w.get("resets_at")).or_else(|| w.get("resetAt"))),
        "unlimited": false,
    })
}

fn append_codex_windows(quotas: &mut Map<String, Value>, prefix: &str, snapshot: Option<&Value>) {
    let Some(snap) = snapshot.filter(|v| v.is_object()) else {
        return;
    };
    let rl = snap
        .get("rate_limit")
        .filter(|v| v.is_object())
        .unwrap_or(snap);
    if let Some(p) = rl
        .get("primary_window")
        .or_else(|| rl.get("primary"))
        .or_else(|| snap.get("primary_window"))
        .or_else(|| snap.get("primary"))
    {
        let key = if prefix.is_empty() { "session".to_string() } else { format!("{prefix}_session") };
        quotas.insert(key, format_codex_window(p));
    }
    if let Some(s) = rl
        .get("secondary_window")
        .or_else(|| rl.get("secondary"))
        .or_else(|| snap.get("secondary_window"))
        .or_else(|| snap.get("secondary"))
    {
        let key = if prefix.is_empty() { "weekly".to_string() } else { format!("{prefix}_weekly") };
        quotas.insert(key, format_codex_window(s));
    }
}

async fn get_codex_usage(state: &AppState, access_token: &str) -> Result<Value, String> {
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "CODEX_USAGE_URL",
        "https://chatgpt.com/backend-api/wham/usage",
        allow_private,
    );
    validate_external_url(&url, allow_private)?;
    let resp = state
        .http_client
        .get(&url)
        .bearer_auth(access_token)
        .header(header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| redact_secrets(&e.to_string()))?;
    if !resp.status().is_success() {
        return Ok(json!({
            "message": format!("Codex connected. Usage API temporarily unavailable ({}).", resp.status().as_u16())
        }));
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let normal_rl = data
        .get("rate_limit")
        .or_else(|| data.get("rate_limits"))
        .or_else(|| data.get("rate_limits_by_limit_id").and_then(|m| m.get("codex")));
    let review_rl = data
        .get("code_review_rate_limit")
        .or_else(|| data.get("review_rate_limit"))
        .or_else(|| {
            data.get("rate_limits_by_limit_id").and_then(|m| {
                m.get("code_review")
                    .or_else(|| m.get("codex_review"))
                    .or_else(|| m.get("review"))
            })
        })
        .or_else(|| {
            data.get("additional_rate_limits")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().find(|e| {
                        let id = e
                            .get("limit_name")
                            .or_else(|| e.get("metered_feature"))
                            .or_else(|| e.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        id.contains("review")
                    })
                })
        });
    let mut quotas = Map::new();
    append_codex_windows(&mut quotas, "", normal_rl);
    append_codex_windows(&mut quotas, "review", review_rl);
    let plan = data
        .get("plan_type")
        .or_else(|| data.get("summary").and_then(|s| s.get("plan")))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let limit_reached = normal_rl
        .and_then(|s| s.get("rate_limit").unwrap_or(s).get("limit_reached"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let review_limit_reached = review_rl
        .and_then(|s| s.get("rate_limit").unwrap_or(s).get("limit_reached"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(json!({
        "plan": plan,
        "limitReached": limit_reached,
        "reviewLimitReached": review_limit_reached,
        "quotas": quotas,
    }))
}

fn parse_kiro_quota_data(data: &Value) -> Value {
    let mut quotas = Map::new();
    let reset_at = parse_reset_time(data.get("nextDateReset").or_else(|| data.get("resetDate")));
    if let Some(list) = data.get("usageBreakdownList").and_then(|v| v.as_array()) {
        for b in list {
            let rtype = b
                .get("resourceType")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            let used = to_f64(b.get("currentUsageWithPrecision"), 0.0);
            let total = to_f64(b.get("usageLimitWithPrecision"), 0.0);
            quotas.insert(
                rtype.clone(),
                json!({
                    "used": used,
                    "total": total,
                    "remaining": total - used,
                    "resetAt": reset_at,
                    "unlimited": false,
                }),
            );
            if let Some(ft) = b.get("freeTrialInfo") {
                let fu = to_f64(ft.get("currentUsageWithPrecision"), 0.0);
                let ftot = to_f64(ft.get("usageLimitWithPrecision"), 0.0);
                let ft_reset = parse_reset_time(ft.get("freeTrialExpiry"));
                quotas.insert(
                    format!("{rtype}_freetrial"),
                    json!({
                        "used": fu,
                        "total": ftot,
                        "remaining": ftot - fu,
                        "resetAt": if ft_reset.is_null() { reset_at.clone() } else { ft_reset },
                        "unlimited": false,
                    }),
                );
            }
        }
    }
    let plan = data
        .get("subscriptionInfo")
        .and_then(|s| s.get("subscriptionTitle"))
        .and_then(|v| v.as_str())
        .unwrap_or("Kiro");
    json!({ "plan": plan, "quotas": quotas })
}

async fn get_kiro_usage(state: &AppState, access_token: &str, conn: &Value) -> Value {
    let allow_private = state.config.allow_private_upstreams;
    let psd = conn.get("providerSpecificData").and_then(|v| v.as_object());
    let profile_arn = psd
        .and_then(|p| p.get("profileArn").and_then(|v| v.as_str()))
        .unwrap_or(DEFAULT_KIRO_PROFILE_ARN);
    let auth_method = psd
        .and_then(|p| p.get("authMethod").and_then(|v| v.as_str()))
        .unwrap_or("builder-id");
    let cw_base = env_override(
        "KIRO_CW_BASE_URL",
        "https://codewhisperer.us-east-1.amazonaws.com",
        allow_private,
    );
    let q_base = env_override(
        "KIRO_Q_BASE_URL",
        "https://q.us-east-1.amazonaws.com",
        allow_private,
    );
    let cw_base = cw_base.trim_end_matches('/');
    let q_base = q_base.trim_end_matches('/');

    let mut saw_auth_error = false;
    let mut errors = Vec::new();

    // Attempt 1: codewhisperer GET
    let u1 = format!("{cw_base}/getUsageLimits?isEmailRequired=true&origin=AI_EDITOR&resourceType=AGENTIC_REQUEST");
    if validate_external_url(&u1, allow_private).is_ok() {
        match state
            .http_client
            .get(&u1)
            .bearer_auth(access_token)
            .header(header::ACCEPT, "application/json")
            .header("x-amz-user-agent", "aws-sdk-js/1.0.0 KiroIDE")
            .header(header::USER_AGENT, "aws-sdk-js/1.0.0 KiroIDE")
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                if let Ok(d) = r.json::<Value>().await {
                    return parse_kiro_quota_data(&d);
                }
            }
            Ok(r) => {
                let st = r.status().as_u16();
                if st == 401 || st == 403 {
                    saw_auth_error = true;
                }
                errors.push(format!("codewhisperer-get:{st}"));
            }
            Err(e) => errors.push(format!("codewhisperer-get:{}", redact_secrets(&e.to_string()))),
        }
    }

    // Attempt 2: codewhisperer POST
    if validate_external_url(cw_base, allow_private).is_ok() {
        match state
            .http_client
            .post(cw_base)
            .bearer_auth(access_token)
            .header(header::CONTENT_TYPE, "application/x-amz-json-1.0")
            .header("x-amz-target", "AmazonCodeWhispererService.GetUsageLimits")
            .header(header::ACCEPT, "application/json")
            .json(&json!({
                "origin": "AI_EDITOR",
                "profileArn": profile_arn,
                "resourceType": "AGENTIC_REQUEST",
            }))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                if let Ok(d) = r.json::<Value>().await {
                    return parse_kiro_quota_data(&d);
                }
            }
            Ok(r) => {
                let st = r.status().as_u16();
                if st == 401 || st == 403 {
                    saw_auth_error = true;
                }
                errors.push(format!("codewhisperer-post:{st}"));
            }
            Err(e) => errors.push(format!("codewhisperer-post:{}", redact_secrets(&e.to_string()))),
        }
    }

    // Attempt 3: q.us-east-1 GET
    let u3 = format!(
        "{q_base}/getUsageLimits?origin=AI_EDITOR&profileArn={}&resourceType=AGENTIC_REQUEST",
        url::form_urlencoded::byte_serialize(profile_arn.as_bytes()).collect::<String>()
    );
    if validate_external_url(&u3, allow_private).is_ok() {
        match state
            .http_client
            .get(&u3)
            .bearer_auth(access_token)
            .header(header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                if let Ok(d) = r.json::<Value>().await {
                    return parse_kiro_quota_data(&d);
                }
            }
            Ok(r) => {
                let st = r.status().as_u16();
                if st == 401 || st == 403 {
                    saw_auth_error = true;
                }
                errors.push(format!("q-get:{st}"));
            }
            Err(e) => errors.push(format!("q-get:{}", redact_secrets(&e.to_string()))),
        }
    }

    if saw_auth_error && auth_method == "idc" {
        return json!({
            "message": "Kiro quota API is unavailable for the current AWS IAM Identity Center session. Chat may still work. If this persists after renewing your session, reconnect Kiro.",
            "quotas": {}
        });
    }
    if saw_auth_error && (auth_method == "google" || auth_method == "github") {
        return json!({
            "message": "Kiro quota API authentication expired. Chat may still work.",
            "quotas": {}
        });
    }
    if saw_auth_error {
        return json!({
            "message": "Kiro quota API rejected the current token. Chat may still work.",
            "quotas": {}
        });
    }
    let msg = errors
        .last()
        .map(|e| format!("Unable to fetch Kiro usage right now. ({e})"))
        .unwrap_or_else(|| "Unable to fetch Kiro usage right now.".to_string());
    json!({ "message": msg, "quotas": {} })
}

async fn get_glm_usage(state: &AppState, api_key: &str, provider: &str) -> Value {
    if api_key.is_empty() {
        return json!({ "message": "GLM API key not available." });
    }
    let default_url = if provider == "glm-cn" {
        "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
    } else {
        "https://api.z.ai/api/monitor/usage/quota/limit"
    };
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override("GLM_QUOTA_URL", default_url, allow_private);
    if validate_external_url(&url, allow_private).is_err() {
        return json!({ "message": "GLM quota URL rejected." });
    }
    let resp = match state
        .http_client
        .get(&url)
        .bearer_auth(api_key)
        .header(header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("GLM error: {}", redact_secrets(&e.to_string())) }),
    };
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        if code == 401 {
            return json!({ "message": "GLM API key invalid or expired." });
        }
        return json!({ "message": format!("GLM quota API error ({code}).") });
    }
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let data = body.get("data").unwrap_or(&Value::Null);
    let mut quotas = Map::new();
    if let Some(limits) = data.get("limits").and_then(|v| v.as_array()) {
        for l in limits {
            if l.get("type").and_then(|v| v.as_str()) != Some("TOKENS_LIMIT") {
                continue;
            }
            let used_pct = to_f64(l.get("percentage"), 0.0);
            let rem = (100.0 - used_pct).max(0.0);
            quotas.insert(
                "session".to_string(),
                json!({
                    "used": used_pct,
                    "total": 100,
                    "remaining": rem,
                    "remainingPercentage": rem,
                    "resetAt": parse_reset_time(l.get("nextResetTime")),
                    "unlimited": false,
                }),
            );
        }
    }
    let level = data.get("level").and_then(|v| v.as_str()).unwrap_or("");
    let plan = if level.is_empty() {
        "Unknown".to_string()
    } else {
        let mut chars = level.chars();
        match chars.next() {
            Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str().to_ascii_lowercase()),
            None => "Unknown".to_string(),
        }
    };
    json!({ "plan": plan, "quotas": quotas })
}

fn format_minimax_name(model: &Value) -> String {
    let raw = model
        .get("model_name")
        .or_else(|| model.get("modelName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return "MiniMax".to_string();
    }
    if raw == "MiniMax-M*" || raw == "general" {
        return "M-series".to_string();
    }
    raw.split(['_', '-', ' '])
        .filter(|s| !s.is_empty())
        .map(|w| {
            let lw = w.to_ascii_lowercase();
            match lw.as_str() {
                "to" => "to".to_string(),
                "tts" => "TTS".to_string(),
                "hd" => "HD".to_string(),
                _ => {
                    let mut ch = lw.chars();
                    match ch.next() {
                        Some(c) => format!("{}{}", c.to_ascii_uppercase(), ch.as_str()),
                        None => String::new(),
                    }
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn minimax_percent(model: &Value, snake: &str, camel: &str) -> Option<f64> {
    let raw = model.get(snake).or_else(|| model.get(camel))?;
    if raw.is_null() {
        return None;
    }
    let n = to_f64(Some(raw), f64::NAN);
    if n.is_finite() {
        Some(n.clamp(0.0, 100.0))
    } else {
        None
    }
}

fn build_minimax_quota(
    total: f64,
    count: f64,
    reset_at: Value,
    count_means_remaining: bool,
    provided_pct: Option<f64>,
) -> Value {
    let safe_total = total.max(0.0);
    let used = if count_means_remaining {
        (safe_total - count).max(0.0)
    } else {
        count.max(0.0).min(safe_total)
    };
    let rem = (safe_total - used).max(0.0);
    let rem_pct = provided_pct.unwrap_or_else(|| {
        if safe_total > 0.0 {
            ((rem / safe_total) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    });
    json!({
        "used": used,
        "total": safe_total,
        "remaining": rem,
        "remainingPercentage": rem_pct,
        "resetAt": reset_at,
        "unlimited": false,
    })
}

async fn get_minimax_usage(state: &AppState, api_key: &str, provider: &str) -> Value {
    if api_key.is_empty() {
        return json!({ "message": "MiniMax API key not available." });
    }
    let allow_private = state.config.allow_private_upstreams;
    let urls: Vec<String> = if allow_private {
        if let Ok(ov) = std::env::var("MINIMAX_USAGE_URL") {
            let t = ov.trim();
            if !t.is_empty() {
                vec![t.to_string()]
            } else {
                default_minimax_urls(provider)
            }
        } else {
            default_minimax_urls(provider)
        }
    } else {
        default_minimax_urls(provider)
    };

    let mut last_err = String::new();
    for (idx, url) in urls.iter().enumerate() {
        let can_fallback = idx + 1 < urls.len();
        if validate_external_url(url, allow_private).is_err() {
            continue;
        }
        let resp = match state
            .http_client
            .get(url)
            .bearer_auth(api_key)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/json")
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = redact_secrets(&e.to_string());
                if !can_fallback {
                    break;
                }
                continue;
            }
        };
        let status = resp.status().as_u16();
        let raw_text = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw_text).unwrap_or_else(|_| json!({}));
        let base_resp = payload
            .get("base_resp")
            .or_else(|| payload.get("baseResp"))
            .unwrap_or(&Value::Null);
        let api_code = to_f64(base_resp.get("status_code").or_else(|| base_resp.get("statusCode")), 0.0) as i64;
        let api_msg = base_resp
            .get("status_msg")
            .or_else(|| base_resp.get("statusMsg"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let combined_lc = format!("{api_msg} {raw_text}").to_ascii_lowercase();
        let auth_like = ["token plan", "coding plan", "invalid api key", "invalid key", "unauthorized", "inactive"]
            .iter()
            .any(|p| combined_lc.contains(p));
        if status == 401 || status == 403 || api_code == 1004 || auth_like {
            return json!({ "message": "MiniMax API key invalid or inactive. Use an active Token/Coding Plan key." });
        }
        if !(200..300).contains(&status) {
            last_err = format!("MiniMax usage endpoint error ({status})");
            if (status == 404 || status == 405 || status >= 500) && can_fallback {
                continue;
            }
            return json!({ "message": format!("MiniMax connected. {last_err}") });
        }
        if api_code != 0 {
            let em = if api_msg.is_empty() { "Upstream quota API error" } else { api_msg };
            return json!({ "message": format!("MiniMax connected. {em}") });
        }
        let models = payload
            .get("model_remains")
            .or_else(|| payload.get("modelRemains"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let count_means_rem = url.contains("/coding_plan/remains");
        let captured_ms = Utc::now().timestamp_millis();
        let mut quotas = Map::new();
        for m in &models {
            let s_tot = to_f64(m.get("current_interval_total_count").or_else(|| m.get("currentIntervalTotalCount")), 0.0).max(0.0);
            let w_tot = to_f64(m.get("current_weekly_total_count").or_else(|| m.get("currentWeeklyTotalCount")), 0.0).max(0.0);
            let s_pct = minimax_percent(m, "current_interval_remaining_percent", "currentIntervalRemainingPercent");
            let w_pct = minimax_percent(m, "current_weekly_remaining_percent", "currentWeeklyRemainingPercent");
            if s_tot <= 0.0 && w_tot <= 0.0 && s_pct.is_none() && w_pct.is_none() {
                continue;
            }
            let dname = format_minimax_name(m);
            if s_tot > 0.0 || s_pct.is_some() {
                let raw_cnt = to_f64(m.get("current_interval_usage_count").or_else(|| m.get("currentIntervalUsageCount")), 0.0).max(0.0);
                let (et, ec) = if s_tot <= 0.0 {
                    let p = s_pct.unwrap_or(0.0);
                    let c = if count_means_rem { (p).round() } else { (100.0 - p).round() };
                    (100.0, c)
                } else {
                    (s_tot, raw_cnt)
                };
                let rem_ms = to_f64(m.get("remains_time").or_else(|| m.get("remainsTime")), 0.0) as i64;
                let reset = if rem_ms > 0 {
                    chrono::DateTime::from_timestamp_millis(captured_ms + rem_ms)
                        .map(|d| Value::String(d.to_rfc3339()))
                        .unwrap_or(Value::Null)
                } else {
                    parse_reset_time(m.get("end_time").or_else(|| m.get("endTime")))
                };
                quotas.insert(
                    format!("{dname} (5h)"),
                    build_minimax_quota(et, ec, reset, count_means_rem, s_pct),
                );
            }
            if w_tot > 0.0 || w_pct.is_some() {
                let raw_cnt = to_f64(m.get("current_weekly_usage_count").or_else(|| m.get("currentWeeklyUsageCount")), 0.0).max(0.0);
                let (et, ec) = if w_tot <= 0.0 {
                    let p = w_pct.unwrap_or(0.0);
                    let c = if count_means_rem { (p).round() } else { (100.0 - p).round() };
                    (100.0, c)
                } else {
                    (w_tot, raw_cnt)
                };
                let rem_ms = to_f64(m.get("weekly_remains_time").or_else(|| m.get("weeklyRemainsTime")), 0.0) as i64;
                let reset = if rem_ms > 0 {
                    chrono::DateTime::from_timestamp_millis(captured_ms + rem_ms)
                        .map(|d| Value::String(d.to_rfc3339()))
                        .unwrap_or(Value::Null)
                } else {
                    parse_reset_time(m.get("weekly_end_time").or_else(|| m.get("weeklyEndTime")))
                };
                quotas.insert(
                    format!("{dname} (7d)"),
                    build_minimax_quota(et, ec, reset, count_means_rem, w_pct),
                );
            }
        }
        if quotas.is_empty() {
            return json!({ "message": "MiniMax connected. No quota data was returned." });
        }
        return json!({ "quotas": quotas });
    }
    if last_err.is_empty() {
        json!({ "message": "MiniMax connected. Unable to fetch usage." })
    } else {
        json!({ "message": format!("MiniMax connected. Unable to fetch usage: {last_err}") })
    }
}

fn default_minimax_urls(provider: &str) -> Vec<String> {
    if provider == "minimax-cn" {
        vec![
            "https://www.minimaxi.com/v1/api/openplatform/coding_plan/remains".to_string(),
            "https://api.minimaxi.com/v1/api/openplatform/coding_plan/remains".to_string(),
        ]
    } else {
        vec![
            "https://www.minimax.io/v1/token_plan/remains".to_string(),
            "https://api.minimax.io/v1/api/openplatform/coding_plan/remains".to_string(),
        ]
    }
}

async fn get_qoder_usage(state: &AppState, access_token: &str) -> Value {
    if access_token.is_empty() {
        return json!({ "message": "Qoder usage unavailable: no access token" });
    }
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "QODER_QUOTA_URL",
        "https://openapi.qoder.sh/api/v2/quota/usage",
        allow_private,
    );
    if validate_external_url(&url, allow_private).is_err() {
        return json!({ "message": "Qoder quota URL rejected." });
    }
    let resp = match state
        .http_client
        .get(&url)
        .bearer_auth(access_token)
        .header(header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Qoder connected. Unable to fetch usage: {}", redact_secrets(&e.to_string())) }),
    };
    if !resp.status().is_success() {
        return json!({ "message": format!("Qoder connected. Usage fetch returned {}.", resp.status().as_u16()) });
    }
    let Ok(body) = resp.json::<Value>().await else {
        return json!({ "message": "Qoder connected. Usage response was not JSON." });
    };
    let uq = body.get("userQuota").unwrap_or(&Value::Null);
    let oq = body.get("orgResourcePackage").unwrap_or(&Value::Null);
    let exp_ms = body
        .get("expiresAt")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as i64);
    let reset_at = exp_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| Value::String(d.to_rfc3339()))
        .unwrap_or(Value::Null);
    json!({
        "quotas": {
            "user": {
                "total": to_f64(uq.get("total"), 0.0),
                "used": to_f64(uq.get("used"), 0.0),
                "remaining": to_f64(uq.get("remaining"), 0.0),
                "unit": uq.get("unit").and_then(|v| v.as_str()).unwrap_or("credits"),
                "resetAt": reset_at,
            },
            "organization": {
                "total": to_f64(oq.get("total"), 0.0),
                "used": to_f64(oq.get("used"), 0.0),
                "remaining": to_f64(oq.get("remaining"), 0.0),
                "unit": oq.get("unit").and_then(|v| v.as_str()).unwrap_or("credits"),
                "resetAt": reset_at,
            }
        },
        "totalUsagePercentage": to_f64(body.get("totalUsagePercentage"), 0.0),
        "isQuotaExceeded": body.get("isQuotaExceeded").and_then(|v| v.as_bool()).unwrap_or(false),
        "expiresAt": exp_ms,
    })
}

async fn codebuddy_local_budget(state: &AppState, conn: &Value, label: &str, exhausted: bool) -> Value {
    let now = Utc::now();
    let start_of_day = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .unwrap_or(now);
    let reset_at = (start_of_day + chrono::Duration::days(1)).to_rfc3339();
    let conn_id = conn.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let used_count = state
        .db
        .count_usage_history_for_connection_since(conn_id, &start_of_day.to_rfc3339())
        .await
        .unwrap_or(0);
    let total = 250i64;
    let (used, rem, msg) = if exhausted {
        (total, 0i64, Some("Account disabled (Credits exhausted)"))
    } else {
        (used_count, (total - used_count).max(0), None)
    };
    let mut quotas = Map::new();
    quotas.insert(
        label.to_string(),
        json!({ "used": used, "total": total, "remaining": rem, "resetAt": reset_at }),
    );
    let mut out = json!({ "quotas": quotas });
    if let Some(m) = msg {
        out["message"] = Value::String(m.to_string());
    }
    out
}

async fn get_codebuddy_usage(state: &AppState, conn: &Value) -> Value {
    let token = conn
        .get("accessToken")
        .or_else(|| conn.get("apiKey"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if token.is_empty() {
        return json!({ "message": "No valid token/key found" });
    }
    let exhausted = conn.get("errorCode").and_then(|v| v.as_i64()) == Some(429)
        && conn
            .get("lastError")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase().contains("exhausted"))
            .unwrap_or(false)
        && conn.get("testStatus").and_then(|v| v.as_str()) == Some("unavailable");

    if token.starts_with("ck_") {
        return codebuddy_local_budget(state, conn, "Daily Requests (API Key Mode)", exhausted).await;
    }
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "CODEBUDDY_USAGE_URL",
        "https://www.codebuddy.ai/billing/ide/usage",
        allow_private,
    );
    if validate_external_url(&url, allow_private).is_err() {
        return json!({ "message": "CodeBuddy quota URL rejected." });
    }
    let resp = match state
        .http_client
        .get(&url)
        .header(header::ACCEPT, "application/json")
        .header("X-Api-Key", token)
        .header("X-Requested-With", "XMLHttpRequest")
        .header(header::USER_AGENT, "CLI/1.0.7 CodeBuddy/1.0.7")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Failed to fetch CodeBuddy quota: {}", redact_secrets(&e.to_string())) }),
    };
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return codebuddy_local_budget(state, conn, "Daily Requests (OAuth Restricted)", exhausted).await;
    }
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        return json!({ "message": format!("HTTP {status}: {}", redact_secrets(&text)) });
    }
    let payload: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if payload.get("code").and_then(|v| v.as_i64()).unwrap_or(-1) != 0 {
        let msg = payload
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("Tencent API returned error code");
        return json!({ "message": msg });
    }
    let ud = payload.get("data").unwrap_or(&Value::Null);
    let used = to_f64(ud.get("used"), 0.0);
    let total = to_f64(ud.get("total"), 0.0);
    let rem = (total - used).max(0.0);
    if exhausted {
        json!({
            "quotas": { "Credits": { "used": total, "total": total, "remaining": 0, "resetAt": Value::Null } },
            "message": "Account disabled (Credits exhausted)"
        })
    } else {
        json!({
            "quotas": { "Credits": { "used": used, "total": total, "remaining": rem, "resetAt": Value::Null } }
        })
    }
}

fn end_of_current_month_iso() -> String {
    let now = Utc::now();
    let (ny, nm) = if now.month() == 12 {
        (now.year() + 1, 1)
    } else {
        (now.year(), now.month() + 1)
    };
    let first_next = NaiveDate::from_ymd_opt(ny, nm, 1)
        .unwrap()
        .and_hms_milli_opt(0, 0, 0, 0)
        .unwrap();
    let last = first_next - chrono::Duration::milliseconds(1);
    Utc.from_utc_datetime(&last).to_rfc3339()
}

fn get_leonardo_usage(conn: &Value) -> Value {
    if conn
        .get("accessToken")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        return json!({ "message": "Leonardo usage unavailable: no access token" });
    }
    let balance = to_f64(conn.get("last_balance"), 150.0);
    let total = if balance > 150.0 {
        if balance <= 8500.0 { 8500.0 } else { balance }
    } else {
        150.0
    };
    let used = (total - balance).max(0.0);
    json!({
        "quotas": {
            "tokens": {
                "total": total,
                "used": used,
                "remaining": balance,
                "unit": "tokens",
                "resetAt": end_of_current_month_iso(),
            }
        },
        "balance": balance,
    })
}

fn get_weavy_usage(conn: &Value) -> Value {
    if conn
        .get("accessToken")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        return json!({ "message": "Weavy usage unavailable: no access token" });
    }
    let balance = to_f64(conn.get("last_balance"), 150.0);
    let total = if balance > 150.0 { balance } else { 150.0 };
    let used = (total - balance).max(0.0);
    json!({
        "quotas": {
            "tokens": {
                "total": total,
                "used": used,
                "remaining": balance,
                "unit": "credits",
                "resetAt": end_of_current_month_iso(),
            }
        }
    })
}

async fn get_cloudflare_ai_usage(state: &AppState, api_key: &str) -> Value {
    if api_key.is_empty() {
        return json!({ "message": "Cloudflare AI usage unavailable: no API token" });
    }
    let allow_private = state.config.allow_private_upstreams;
    let url = env_override(
        "CLOUDFLARE_VERIFY_URL",
        "https://api.cloudflare.com/client/v4/user/tokens/verify",
        allow_private,
    );
    if validate_external_url(&url, allow_private).is_err() {
        return json!({ "message": "Cloudflare verify URL rejected." });
    }
    let resp = match state
        .http_client
        .get(&url)
        .bearer_auth(api_key)
        .header(header::CONTENT_TYPE, "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Cloudflare AI usage error: {}", redact_secrets(&e.to_string())) }),
    };
    if !resp.status().is_success() {
        return json!({ "message": format!("Token invalid (HTTP {})", resp.status().as_u16()) });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let token_status = data
        .get("result")
        .and_then(|r| r.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    if token_status != "active" {
        return json!({ "message": format!("Token status: {token_status}") });
    }
    let now = Utc::now();
    let next_midnight = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .unwrap_or(now)
        + chrono::Duration::days(1);
    json!({
        "quotas": {
            "Workers AI": {
                "total": 10000,
                "used": 0,
                "remaining": 10000,
                "unit": "neurons",
                "resetAt": next_midnight.to_rfc3339(),
            }
        },
        "plan": "Free Tier",
    })
}

async fn fetch_usage_for_provider(state: &AppState, conn: &Value) -> Result<Value, String> {
    let provider = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    let access_token = conn.get("accessToken").and_then(|v| v.as_str()).unwrap_or("");
    let api_key = conn.get("apiKey").and_then(|v| v.as_str()).unwrap_or("");
    match provider {
        "github" => get_github_usage(state, access_token).await,
        "gemini-cli" => Ok(get_gemini_usage(state, access_token, conn).await),
        "antigravity" => Ok(get_antigravity_usage(state, access_token).await),
        "claude" => Ok(get_claude_usage(state, access_token).await),
        "codex" => get_codex_usage(state, access_token).await,
        "kiro" => Ok(get_kiro_usage(state, access_token, conn).await),
        "qoder" => Ok(get_qoder_usage(state, access_token).await),
        "qwen" => {
            let has_url = conn
                .get("providerSpecificData")
                .and_then(|p| p.get("resourceUrl"))
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if has_url {
                Ok(json!({ "message": "Qwen connected. Usage tracked per request." }))
            } else {
                Ok(json!({ "message": "Qwen connected. No resource URL available." }))
            }
        }
        "iflow" => Ok(json!({ "message": "iFlow connected. Usage tracked per request." })),
        "ollama" => {
            let plan = conn
                .get("providerSpecificData")
                .and_then(|p| p.get("plan"))
                .and_then(|v| v.as_str())
                .unwrap_or("Free");
            Ok(json!({
                "plan": plan,
                "message": "Ollama Cloud uses a free tier with light usage limits (resets every 5h & 7d). For detailed usage tracking, visit ollama.com/settings/keys.",
                "quotas": [],
            }))
        }
        "glm" | "glm-cn" => Ok(get_glm_usage(state, api_key, provider).await),
        "minimax" | "minimax-cn" => Ok(get_minimax_usage(state, api_key, provider).await),
        "codebuddy" | "cb" => Ok(get_codebuddy_usage(state, conn).await),
        "leonardo" => Ok(get_leonardo_usage(conn)),
        "weavy" => Ok(get_weavy_usage(conn)),
        "cloudflare-ai" => Ok(get_cloudflare_ai_usage(state, api_key).await),
        _ => Ok(json!({ "message": format!("Usage API not implemented for {provider}") })),
    }
}

/// GET /api/usage/{connectionId}
pub async fn usage_by_connection(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let mut conn = match state.db.get_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Connection not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to load connection" })),
            )
                .into_response();
        }
    };

    let provider = conn
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let auth_type = conn
        .get("authType")
        .and_then(|v| v.as_str())
        .unwrap_or("apikey");

    let is_oauth = auth_type == "oauth";
    let is_cookie = auth_type == "cookie";
    let is_apikey_eligible = auth_type == "apikey" && USAGE_APIKEY_PROVIDERS.contains(&provider.as_str());

    if !is_oauth && !is_cookie && !is_apikey_eligible {
        return Json(json!({ "message": "Usage not available for this connection" })).into_response();
    }

    if is_oauth || is_cookie {
        match refresh_credentials(&state, &conn, false).await {
            Ok((updated, _)) => conn = updated,
            Err(err) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": format!("Credential refresh failed: {err}") })),
                )
                    .into_response();
            }
        }
    }

    let mut usage = match fetch_usage_for_provider(&state, &conn).await {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response();
        }
    };

    let has_refresh = conn
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if ((is_oauth && has_refresh) || is_cookie) && is_auth_expired_message(&usage) {
        if let Ok((refreshed_conn, true)) = refresh_credentials(&state, &conn, true).await {
            if let Ok(retried) = fetch_usage_for_provider(&state, &refreshed_conn).await {
                usage = retried;
            }
        }
    }

    Json(usage).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auth_expired_detection() {
        assert!(is_auth_expired_message(&json!({ "message": "Token expired (401)" })));
        assert!(is_auth_expired_message(&json!({ "message": "Please re-authorize your account" })));
        assert!(!is_auth_expired_message(&json!({ "message": "OK", "quotas": {} })));
    }

    #[test]
    fn test_minimax_percent_only_normalization() {
        // count_means_remaining = true: 70% remaining => used 30, remaining 70
        let q_rem = build_minimax_quota(100.0, 70.0, Value::Null, true, Some(70.0));
        assert_eq!(q_rem["used"], 30.0);
        assert_eq!(q_rem["remaining"], 70.0);
        assert_eq!(q_rem["remainingPercentage"], 70.0);

        // count_means_remaining = false: 30 used => used 30, remaining 70
        let q_used = build_minimax_quota(100.0, 30.0, Value::Null, false, Some(70.0));
        assert_eq!(q_used["used"], 30.0);
        assert_eq!(q_used["remaining"], 70.0);
        assert_eq!(q_used["remainingPercentage"], 70.0);
    }

    #[test]
    fn test_parse_reset_time_seconds_ms_and_iso() {
        let sec = parse_reset_time(Some(&json!(1700000000)));
        assert!(sec.as_str().unwrap().starts_with("2023-11-14T22:13:20"));
        let ms = parse_reset_time(Some(&json!(1700000000000i64)));
        assert!(ms.as_str().unwrap().starts_with("2023-11-14T22:13:20"));
        let iso = parse_reset_time(Some(&json!("2026-01-02T03:04:05Z")));
        assert_eq!(iso.as_str().unwrap(), "2026-01-02T03:04:05+00:00");
    }
}
