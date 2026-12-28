//! Native Rust handlers for CodeBuddy account/settings/job management,
//! Ammail-backed email alias generation, connection injection, debug screenshot
//! status/serving, and SSRF-guarded HTTP/HTTPS proxy probing.
//!
//! Browser-driven signup execution (`run` / `run-all`) is NOT ported because
//! it depends on Camoufox/Playwright and missing `*_signup.py` scripts; those
//! actions return an explicit 501 with zero Node or Python subprocesses.

use crate::routes::system_tools::ammail_request;
use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use rand::seq::SliceRandom;
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path as StdPath, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const DEBUG_SCREENSHOT_PATH: &str = "/tmp/9router_debug.png";
const FALLBACK_1X1_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

const HUMAN_FIRST_NAMES: &[&str] = &[
    "daniel", "nisa", "alif", "rahma", "rifki", "putri", "andi", "budi", "citra", "dewi", "eka",
    "fitri", "galih", "hana", "indra", "joko", "kiki", "lina", "maya", "nanda", "okta", "putu",
    "rendi", "sari", "tania", "umar", "vina", "wawan", "yusuf", "zahra", "anggi", "bagas", "dimas",
    "elis", "farah", "gita", "hadi", "iman", "jihan", "khalid", "luna", "mira", "naufal", "olivia",
    "rizki", "salsa", "tegar", "yoga", "ayu", "rama", "lia", "yanto", "wati", "rian", "intan",
    "sigit", "alex", "chris", "emma", "james", "kate", "leo", "mike", "nora", "oliver", "paula",
    "quinn", "ryan", "sara", "tom", "vera", "will",
];

fn generate_human_alias() -> String {
    let mut rng = rand::thread_rng();
    let first = HUMAN_FIRST_NAMES[rng.gen_range(0..HUMAN_FIRST_NAMES.len())];
    let digits = |rng: &mut rand::rngs::ThreadRng, n: usize| -> String {
        (0..n).map(|_| char::from(b'0' + rng.gen_range(0..10))).collect()
    };
    let style = rng.gen_range(0..4);
    let dlen = 2 + rng.gen_range(0..3);
    match style {
        0 => format!("{first}{}", digits(&mut rng, dlen)),
        1 => format!("{first}.{}", digits(&mut rng, dlen)),
        2 => format!("{first}_{}", digits(&mut rng, dlen)),
        _ => {
            let mut second = HUMAN_FIRST_NAMES[rng.gen_range(0..HUMAN_FIRST_NAMES.len())];
            while second == first {
                second = HUMAN_FIRST_NAMES[rng.gen_range(0..HUMAN_FIRST_NAMES.len())];
            }
            let dlen2 = 1 + rng.gen_range(0..3);
            format!("{first}.{second}{}", digits(&mut rng, dlen2))
        }
    }
}

fn generate_strong_password(length: usize) -> String {
    let lower = b"abcdefghijklmnopqrstuvwxyz";
    let upper = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let digit = b"0123456789";
    let symbol = b"!@#$%^&*-_=+";
    let all = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#$%^&*-_=+";
    let mut rng = rand::thread_rng();
    let mut chars = Vec::with_capacity(length.max(12));
    chars.push(lower[rng.gen_range(0..lower.len())] as char);
    chars.push(upper[rng.gen_range(0..upper.len())] as char);
    chars.push(digit[rng.gen_range(0..digit.len())] as char);
    chars.push(symbol[rng.gen_range(0..symbol.len())] as char);
    while chars.len() < length.max(12) {
        chars.push(all[rng.gen_range(0..all.len())] as char);
    }
    chars.shuffle(&mut rng);
    chars.into_iter().collect()
}

fn provider_profiles_subdir(provider: &str) -> &'static str {
    match provider {
        "leonardo" => "leonardo",
        "weavy" => "weavy",
        "kimi-coding" | "kimi" => "kimi",
        "qoder" => "qoder",
        "cloudflare" | "cloudflare-ai" => "cloudflare",
        _ => "codebuddy",
    }
}

fn build_profile_dir(provider: &str, email: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let base = cwd.join("profiles").join(provider_profiles_subdir(provider));
    let safe_email: String = email
        .trim()
        .to_ascii_lowercase()
        .replace('@', "_at_")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    base.join(safe_email).to_string_lossy().to_string()
}

fn remove_confined_profile_dir(raw_dir: Option<&str>) {
    let Some(dir_str) = raw_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let cwd = match std::env::current_dir() {
        Ok(c) => c,
        Err(_) => return,
    };
    let allowed_root = match cwd.join("profiles").canonicalize() {
        Ok(p) => p,
        Err(_) => return,
    };
    let candidate = match StdPath::new(dir_str).canonicalize() {
        Ok(p) => p,
        Err(_) => return,
    };
    if candidate.starts_with(&allowed_root) && candidate != allowed_root && candidate.is_dir() {
        let _ = std::fs::remove_dir_all(&candidate);
    }
}

fn build_connection_from_account(acc: &Value) -> Value {
    let provider = acc
        .get("provider")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("codebuddy")
        .to_string();
    let email = acc.get("email").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let secret = acc.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let mut conn = json!({
        "id": Uuid::new_v4().to_string(),
        "provider": provider,
        "authType": "apikey",
        "name": email,
        "email": email,
        "priority": 1,
        "isActive": true,
        "testStatus": "unknown",
        "createdAt": now,
        "updatedAt": now,
    });
    if let Some(obj) = conn.as_object_mut() {
        match provider.as_str() {
            "leonardo" | "weavy" => {
                obj.insert("authType".into(), Value::String("cookie".into()));
                obj.insert("cookie".into(), Value::String(secret));
            }
            "kimi-coding" => {
                obj.insert("authType".into(), Value::String("oauth".into()));
                obj.insert("accessToken".into(), Value::String(secret.clone()));
                obj.insert("apiKey".into(), Value::String(secret));
            }
            "kiro" => {
                obj.insert("apiKey".into(), Value::String(secret.clone()));
                obj.insert("accessToken".into(), Value::String(secret));
            }
            "qoder" => {
                obj.insert("apiKey".into(), Value::String(secret.clone()));
                obj.insert("accessToken".into(), Value::String(secret));
                obj.insert("providerSpecificData".into(), json!({ "userId": email }));
            }
            _ => {
                obj.insert("apiKey".into(), Value::String(secret));
            }
        }
    }
    conn
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedProxy {
    server: String,
    scheme: String,
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
}

fn parse_proxy_string(raw: &str) -> Option<ParsedProxy> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    if let Some((scheme_raw, rest)) = s.split_once("://") {
        let scheme = scheme_raw.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https" | "socks" | "socks4" | "socks5") {
            return None;
        }
        if let Some((creds, hostport)) = rest.rsplit_once('@') {
            let (host, port_str) = hostport.rsplit_once(':')?;
            let port = port_str.parse::<u16>().ok()?;
            if host.is_empty() {
                return None;
            }
            let (user, pass) = creds.split_once(':').unwrap_or((creds, ""));
            return Some(ParsedProxy {
                server: format!("{scheme}://{host}:{port}"),
                scheme,
                host: host.to_string(),
                port,
                username: if user.is_empty() { None } else { Some(user.to_string()) },
                password: if pass.is_empty() { None } else { Some(pass.to_string()) },
            });
        }

        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() == 4 {
            if let Ok(port) = parts[1].parse::<u16>() {
                return Some(ParsedProxy {
                    server: format!("http://{}:{port}", parts[0]),
                    scheme: "http".into(),
                    host: parts[0].to_string(),
                    port,
                    username: Some(parts[2].to_string()),
                    password: Some(parts[3].to_string()),
                });
            }
        }
        if parts.len() == 2 {
            let port = parts[1].parse::<u16>().ok()?;
            if parts[0].is_empty() {
                return None;
            }
            return Some(ParsedProxy {
                server: format!("{scheme}://{}:{port}", parts[0]),
                scheme,
                host: parts[0].to_string(),
                port,
                username: None,
                password: None,
            });
        }
        return None;
    }

    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 4 {
        let port = parts[1].parse::<u16>().ok()?;
        if parts[0].is_empty() {
            return None;
        }
        return Some(ParsedProxy {
            server: format!("http://{}:{port}", parts[0]),
            scheme: "http".into(),
            host: parts[0].to_string(),
            port,
            username: Some(parts[2].to_string()),
            password: Some(parts[3].to_string()),
        });
    }
    if parts.len() == 2 {
        let port = parts[1].parse::<u16>().ok()?;
        if parts[0].is_empty() {
            return None;
        }
        return Some(ParsedProxy {
            server: format!("http://{}:{port}", parts[0]),
            scheme: "http".into(),
            host: parts[0].to_string(),
            port,
            username: None,
            password: None,
        });
    }

    None
}

fn browser_automation_501(action: &str) -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": format!(
                "Browser signup action '{action}' requires Camoufox/Playwright and missing signup scripts (*_signup.py) that are not available in standalone Rust mode."
            ),
            "supportedInStandaloneRust": false,
            "missingRuntime": "Camoufox/Playwright headless browser engine + signup scripts",
        })),
    )
        .into_response()
}

/// GET /api/automation/codebuddy
pub async fn codebuddy_get(State(state): State<AppState>) -> Response {
    let _ = state.db.heal_dangling_codebuddy_state().await;
    let accounts = match state.db.list_codebuddy_accounts().await {
        Ok(a) => a,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response()
        }
    };
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let active_job = state
        .db
        .get_latest_codebuddy_job(false)
        .await
        .ok()
        .flatten()
        .unwrap_or(Value::Null);

    let accounts_out: Vec<Value> = accounts
        .into_iter()
        .map(|a| {
            json!({
                "id": a["id"],
                "email": a["email"],
                "api_key": a["apiKey"],
                "api_key_status": a["apiKeyStatus"],
                "last_error": a["lastError"],
                "provider": a["provider"],
            })
        })
        .collect();

    Json(json!({
        "supportedInStandaloneRust": true,
        "browserAutomationAvailable": false,
        "accounts": accounts_out,
        "active_job_id": "",
        "active_job": active_job,
        "settings": {
            "auto_9router": settings.get("codebuddy_auto_9router").and_then(|v| v.as_str()).unwrap_or("0"),
            "browser_headless": settings.get("codebuddy_browser_headless").and_then(|v| v.as_str()).unwrap_or("1") != "0",
            "debug_mode": settings.get("codebuddy_debug_mode").and_then(|v| v.as_str()).unwrap_or("0") == "1",
            "leave_canva_team": settings.get("codebuddy_leave_canva_team").and_then(|v| v.as_str()).unwrap_or("0"),
            "proxy_enabled": settings.get("codebuddy_proxy_enabled").and_then(|v| v.as_str()).unwrap_or("0") == "1",
            "proxy_pool": settings.get("codebuddy_proxy_pool").and_then(|v| v.as_str()).unwrap_or("[]"),
            "leonardo_invite_link": settings.get("leonardo_invite_link").and_then(|v| v.as_str()).unwrap_or(""),
            "codebuddy_2captcha_api_key": settings.get("codebuddy_2captcha_api_key").and_then(|v| v.as_str()).unwrap_or(""),
        }
    }))
    .into_response()
}

/// POST /api/automation/codebuddy
pub async fn codebuddy_post(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match action {
        "settings" => {
            let mut settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
            if let Some(obj) = settings.as_object_mut() {
                for (src, dst) in [
                    ("auto_9router", "codebuddy_auto_9router"),
                    ("browser_headless", "codebuddy_browser_headless"),
                    ("debug_mode", "codebuddy_debug_mode"),
                    ("leave_canva_team", "codebuddy_leave_canva_team"),
                    ("proxy_enabled", "codebuddy_proxy_enabled"),
                ] {
                    if let Some(v) = body.get(src) {
                        let truthy = match v {
                            Value::Bool(b) => *b,
                            Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
                            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                            _ => false,
                        };
                        obj.insert(dst.into(), Value::String(if truthy { "1" } else { "0" }.into()));
                    }
                }
                for (src, dst) in [
                    ("proxy_pool", "codebuddy_proxy_pool"),
                    ("leonardo_invite_link", "leonardo_invite_link"),
                    ("codebuddy_2captcha_api_key", "codebuddy_2captcha_api_key"),
                ] {
                    if let Some(v) = body.get(src) {
                        obj.insert(dst.into(), v.clone());
                    }
                }
            }
            if state.db.save_settings(&settings).await.is_err() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Failed to save settings" })),
                )
                    .into_response();
            }
            Json(json!({ "ok": true })).into_response()
        }
        "auto-generate-email" => {
            let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
            let base_url = settings.get("ammail_base_url").and_then(|v| v.as_str()).unwrap_or("");
            let fallback_url = settings
                .get("ammail_cf_workers_dev_url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let api_key = settings.get("ammail_api_key").and_then(|v| v.as_str()).unwrap_or("");
            if base_url.trim().is_empty() || api_key.trim().is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Ammail is not configured in Settings." })),
                )
                    .into_response();
            }

            let target_provider = body
                .get("provider")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("leonardo");
            let count = body
                .get("count")
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .unwrap_or(1)
                .clamp(1, 50);
            let domain = body
                .get("domain")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let mut created = Vec::new();
            let mut errors = Vec::new();

            for _ in 0..count {
                let mut inbox_res: Option<Value> = None;
                let mut last_err = String::from("Failed to create an Ammail inbox");
                for _attempt in 0..3 {
                    let alias_try = generate_human_alias();
                    let mut payload = json!({ "alias": alias_try });
                    if let Some(d) = domain {
                        payload["domain"] = Value::String(d.to_ascii_lowercase());
                    }
                    match ammail_request(
                        &state,
                        base_url,
                        fallback_url,
                        api_key,
                        reqwest::Method::POST,
                        "/api/inboxes",
                        Some(payload),
                    )
                    .await
                    {
                        Ok(res) => {
                            inbox_res = Some(res);
                            break;
                        }
                        Err((_, msg)) => {
                            let lc = msg.to_ascii_lowercase();
                            last_err = msg;
                            if lc.contains("alias")
                                && (lc.contains("exist") || lc.contains("taken") || lc.contains("conflict"))
                            {
                                continue;
                            }
                            break;
                        }
                    }
                }
                let Some(res) = inbox_res else {
                    errors.push(last_err);
                    continue;
                };
                let email = res
                    .pointer("/inbox/address")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let alias = res
                    .pointer("/inbox/alias")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if email.is_empty() {
                    errors.push("Ammail did not return an inbox address".into());
                    continue;
                }
                let password = generate_strong_password(16);
                let profile_dir = build_profile_dir(target_provider, &email);
                match state
                    .db
                    .insert_codebuddy_account(&email, &password, &profile_dir, "email", &alias, target_provider)
                    .await
                {
                    Ok(id) => created.push(json!({ "id": id, "email": email })),
                    Err(e) => errors.push(e),
                }
            }

            let mut out = json!({
                "ok": true,
                "created": created,
                "errors": errors,
                "browserAutomationAvailable": false,
            });
            if body.get("run_now").and_then(|v| v.as_bool()).unwrap_or(false) {
                out["job_error"] = json!(
                    "Accounts created, but browser signup automation requires Camoufox/Playwright and missing signup scripts (*_signup.py)."
                );
            }
            Json(out).into_response()
        }
        "add-google" => {
            let raw = body
                .get("accounts_text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if raw.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Input is empty." })),
                )
                    .into_response();
            }
            let target_provider = body
                .get("provider")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("codebuddy");
            let existing = state.db.list_codebuddy_accounts().await.unwrap_or_default();
            let mut existing_emails: HashSet<String> = existing
                .into_iter()
                .filter(|a| {
                    a.get("provider").and_then(|v| v.as_str()).unwrap_or("codebuddy")
                        == target_provider
                })
                .filter_map(|a| a.get("email").and_then(|v| v.as_str()).map(|s| s.to_ascii_lowercase()))
                .collect();

            let mut created = Vec::new();
            let mut skipped = Vec::new();
            let mut parse_errors = Vec::new();

            for line_raw in raw.lines() {
                let line = line_raw.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let normalized = line.replacen(',', ":", 1);
                let Some((email_raw, pass_raw)) = normalized.split_once(':') else {
                    parse_errors.push(line.to_string());
                    continue;
                };
                let email = email_raw.trim().to_ascii_lowercase();
                let password = pass_raw.trim();
                if email.is_empty() || password.is_empty() {
                    parse_errors.push(line.to_string());
                    continue;
                }
                if existing_emails.contains(&email) {
                    skipped.push(email);
                    continue;
                }
                let profile_dir = build_profile_dir(target_provider, &email);
                match state
                    .db
                    .insert_codebuddy_account(&email, password, &profile_dir, "google", "", target_provider)
                    .await
                {
                    Ok(id) => {
                        created.push(id);
                        existing_emails.insert(email);
                    }
                    Err(e) => parse_errors.push(format!("{email}: {e}")),
                }
            }

            let mut out = json!({
                "created": created,
                "skipped": skipped,
                "parse_errors": parse_errors,
                "browserAutomationAvailable": false,
            });
            if body.get("run_now").and_then(|v| v.as_bool()).unwrap_or(false) {
                out["job_error"] = json!(
                    "Accounts added, but browser signup automation requires Camoufox/Playwright and missing signup scripts (*_signup.py)."
                );
            }
            Json(out).into_response()
        }
        "run-all" => browser_automation_501("run-all"),
        "stop" => Json(json!({ "ok": true, "message": "No active jobs found." })).into_response(),
        "bulk-delete" => {
            let allowed: HashSet<&str> = ["pending", "failed", "ready"].into_iter().collect();
            let valid_statuses: Vec<String> = body
                .get("statuses")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| allowed.contains(*s))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if valid_statuses.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "No valid statuses provided" })),
                )
                    .into_response();
            }
            let provider = body
                .get("provider")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let delete_from_router = body
                .get("deleteFrom9router")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let accounts = state.db.list_codebuddy_accounts().await.unwrap_or_default();
            let mut deleted = 0usize;
            for acc in accounts {
                let status = acc.get("apiKeyStatus").and_then(|v| v.as_str()).unwrap_or("");
                let acc_provider = acc.get("provider").and_then(|v| v.as_str()).unwrap_or("codebuddy");
                if !valid_statuses.iter().any(|s| s == status) {
                    continue;
                }
                if let Some(p) = provider {
                    if acc_provider != p {
                        continue;
                    }
                }
                let Some(id) = acc.get("id").and_then(|v| v.as_i64()) else {
                    continue;
                };
                if delete_from_router {
                    if let Some(email) = acc.get("email").and_then(|v| v.as_str()) {
                        let _ = state
                            .db
                            .delete_connection_by_email_and_provider(email, acc_provider)
                            .await;
                    }
                }
                if state.db.delete_codebuddy_account(id).await.is_ok() {
                    remove_confined_profile_dir(acc.get("profileDir").and_then(|v| v.as_str()));
                    deleted += 1;
                }
            }
            Json(json!({ "deleted": deleted, "statuses": valid_statuses })).into_response()
        }
        "bulk-delete-ids" => {
            let Some(ids) = body.get("ids").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "No IDs provided" })),
                )
                    .into_response();
            };
            let delete_from_router = body
                .get("deleteFrom9router")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut deleted = 0usize;
            for id_val in ids {
                let Some(id) = id_val
                    .as_i64()
                    .or_else(|| id_val.as_str().and_then(|s| s.parse::<i64>().ok()))
                else {
                    continue;
                };
                if let Ok(Some(acc)) = state.db.get_codebuddy_account(id).await {
                    if delete_from_router {
                        if let (Some(email), Some(prov)) = (
                            acc.get("email").and_then(|v| v.as_str()),
                            acc.get("provider").and_then(|v| v.as_str()),
                        ) {
                            let _ = state.db.delete_connection_by_email_and_provider(email, prov).await;
                        }
                    }
                    if state.db.delete_codebuddy_account(id).await.is_ok() {
                        remove_confined_profile_dir(acc.get("profileDir").and_then(|v| v.as_str()));
                        deleted += 1;
                    }
                }
            }
            Json(json!({ "deleted": deleted })).into_response()
        }
        "bulk-add-to-9router" => {
            let provider_filter = body
                .get("provider")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let accounts = state.db.list_codebuddy_accounts().await.unwrap_or_default();
            let ready: Vec<Value> = accounts
                .into_iter()
                .filter(|a| {
                    let st = a.get("apiKeyStatus").and_then(|v| v.as_str()).unwrap_or("");
                    let key_ok = a
                        .get("apiKey")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.is_empty())
                        .unwrap_or(false);
                    let prov_ok = provider_filter
                        .map(|p| a.get("provider").and_then(|v| v.as_str()).unwrap_or("codebuddy") == p)
                        .unwrap_or(true);
                    st == "ready" && key_ok && prov_ok
                })
                .collect();
            if ready.is_empty() {
                return Json(json!({
                    "ok": true,
                    "total": 0,
                    "success": 0,
                    "failed": 0,
                    "message": "No ready accounts found."
                }))
                .into_response();
            }
            let mut success = 0usize;
            let mut failed = 0usize;
            let mut errors = Vec::new();
            for acc in &ready {
                let conn = build_connection_from_account(acc);
                match state.db.upsert_connection(&conn).await {
                    Ok(()) => success += 1,
                    Err(e) => {
                        failed += 1;
                        errors.push(json!({ "email": acc["email"], "error": e }));
                    }
                }
            }
            Json(json!({
                "ok": true,
                "total": ready.len(),
                "success": success,
                "failed": failed,
                "errors": errors,
                "message": format!("✓ {success}/{} accounts were added to 9Router.", ready.len()),
            }))
            .into_response()
        }
        "clear-logs" => {
            let _ = state.db.dismiss_finished_codebuddy_jobs().await;
            Json(json!({ "ok": true })).into_response()
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Unknown action" })),
        )
            .into_response(),
    }
}

/// GET /api/automation/codebuddy/{id}
pub async fn codebuddy_by_id_get(
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Response {
    let Ok(id) = id_str.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid account id" }))).into_response();
    };
    match state.db.get_codebuddy_account(id).await {
        Ok(Some(acc)) => Json(json!({
            "id": acc["id"],
            "email": acc["email"],
            "api_key_status": acc["apiKeyStatus"],
            "last_error": acc["lastError"],
            "provider": acc["provider"],
            "signup_method": acc["signupMethod"],
            "created_at": acc["createdAt"],
        }))
        .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Account not found" }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

/// POST /api/automation/codebuddy/{id}
pub async fn codebuddy_by_id_post(
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Ok(id) = id_str.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid account id" }))).into_response();
    };
    let acc = match state.db.get_codebuddy_account(id).await {
        Ok(Some(a)) => a,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "Account not found" }))).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    };
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match action {
        "run" => browser_automation_501("run"),
        "add-to-9router" => {
            let status = acc.get("apiKeyStatus").and_then(|v| v.as_str()).unwrap_or("");
            let key_ok = acc
                .get("apiKey")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if status != "ready" || !key_ok {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "The account is not ready (restricted or failed)." })),
                )
                    .into_response();
            }
            let conn = build_connection_from_account(&acc);
            let prov = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("codebuddy");
            let email = acc.get("email").and_then(|v| v.as_str()).unwrap_or("");
            match state.db.upsert_connection(&conn).await {
                Ok(()) => Json(json!({
                    "ok": true,
                    "email": email,
                    "message": format!("✓ {email} was added to the {prov} provider in 9Router.")
                }))
                .into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Failed to add the account to 9Router: {e}") })),
                )
                    .into_response(),
            }
        }
        "delete" => {
            if body.get("deleteFrom9router").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let (Some(email), Some(prov)) = (
                    acc.get("email").and_then(|v| v.as_str()),
                    acc.get("provider").and_then(|v| v.as_str()),
                ) {
                    let _ = state.db.delete_connection_by_email_and_provider(email, prov).await;
                }
            }
            let _ = state.db.delete_codebuddy_account(id).await;
            remove_confined_profile_dir(acc.get("profileDir").and_then(|v| v.as_str()));
            Json(json!({ "ok": true })).into_response()
        }
        _ => (StatusCode::BAD_REQUEST, Json(json!({ "error": "Unknown action" }))).into_response(),
    }
}

#[derive(Deserialize)]
pub struct DeleteAccountQuery {
    #[serde(rename = "deleteFrom9router")]
    delete_from_9router: Option<bool>,
}

/// DELETE /api/automation/codebuddy/{id}
pub async fn codebuddy_by_id_delete(
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(q): Query<DeleteAccountQuery>,
) -> Response {
    let Ok(id) = id_str.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid account id" }))).into_response();
    };
    let acc = match state.db.get_codebuddy_account(id).await {
        Ok(Some(a)) => a,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "Account not found" }))).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    };
    if q.delete_from_9router.unwrap_or(false) {
        if let (Some(email), Some(prov)) = (
            acc.get("email").and_then(|v| v.as_str()),
            acc.get("provider").and_then(|v| v.as_str()),
        ) {
            let _ = state.db.delete_connection_by_email_and_provider(email, prov).await;
        }
    }
    let _ = state.db.delete_codebuddy_account(id).await;
    remove_confined_profile_dir(acc.get("profileDir").and_then(|v| v.as_str()));
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
pub struct DebugVncQuery {
    action: Option<String>,
}

/// GET /api/automation/codebuddy/debug-vnc
pub async fn debug_vnc_get(Query(q): Query<DebugVncQuery>) -> Response {
    let age_ms = std::fs::metadata(DEBUG_SCREENSHOT_PATH)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|mtime| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
            let mod_d = mtime.duration_since(UNIX_EPOCH).ok()?;
            Some(now.saturating_sub(mod_d).as_millis() as u64)
        });

    if q.action.as_deref() == Some("screenshot") {
        if let Some(age) = age_ms {
            if age <= 10_000 {
                if let Ok(bytes) = tokio::fs::read(DEBUG_SCREENSHOT_PATH).await {
                    let mut resp = Response::new(axum::body::Body::from(bytes));
                    resp.headers_mut()
                        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
                    resp.headers_mut().insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
                    );
                    resp.headers_mut()
                        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
                    if let Ok(hv) = HeaderValue::from_str(&age.to_string()) {
                        resp.headers_mut().insert("x-screenshot-age", hv);
                    }
                    return resp;
                }
            }
        }
        let pixel = base64::engine::general_purpose::STANDARD
            .decode(FALLBACK_1X1_PNG_B64)
            .unwrap_or_default();
        let mut resp = Response::new(axum::body::Body::from(pixel));
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return resp;
    }

    match age_ms {
        Some(age) => Json(json!({ "available": age < 10_000, "age": age })).into_response(),
        None => Json(json!({ "available": false })).into_response(),
    }
}

/// POST /api/automation/codebuddy/test-proxy — native Rust HTTP/HTTPS proxy probe (zero Python).
pub async fn test_proxy_post(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let raw = body.get("proxy").and_then(|v| v.as_str()).unwrap_or("").trim();
    if raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "No proxy provided" })),
        )
            .into_response();
    }
    let Some(parsed) = parse_proxy_string(raw) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "Invalid proxy format" })),
        )
            .into_response();
    };
    if parsed.scheme.starts_with("socks") {
        return Json(json!({
            "ok": false,
            "error": "SOCKS proxy probing requires reqwest 'socks' feature (not enabled in this Rust build). HTTP/HTTPS proxies are supported natively.",
            "proxy_server": parsed.server,
            "runtime": "rust",
        }))
        .into_response();
    }
    let check_url = format!("{}://{}:{}", parsed.scheme, parsed.host, parsed.port);
    if let Err(msg) = validate_external_url(&check_url, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg, "runtime": "rust" })),
        )
            .into_response();
    }
    let mut proxy = match reqwest::Proxy::all(&parsed.server) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "Invalid proxy URL", "runtime": "rust" })),
            )
                .into_response()
        }
    };
    if let Some(ref u) = parsed.username {
        proxy = proxy.basic_auth(u, parsed.password.as_deref().unwrap_or(""));
    }
    let client = match reqwest::Client::builder()
        .proxy(proxy)
        .timeout(Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return Json(json!({
                "ok": false,
                "error": redact_secrets(&e.to_string()),
                "runtime": "rust",
            }))
            .into_response()
        }
    };

    let probe_url = body
        .get("probeUrl")
        .and_then(|v| v.as_str())
        .filter(|_| state.config.allow_private_upstreams)
        .unwrap_or("https://api.ipify.org?format=json");
    let started = Instant::now();
    match client.get(probe_url).send().await {
        Ok(resp) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let ip = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("ip").and_then(|x| x.as_str()).map(str::to_string));
            let ok = (200..400).contains(&status);
            Json(json!({
                "ok": ok,
                "status": status,
                "ip": ip,
                "latency_ms": latency_ms,
                "proxy_server": parsed.server,
                "runtime": "rust",
            }))
            .into_response()
        }
        Err(e) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            Json(json!({
                "ok": false,
                "error": redact_secrets(&e.to_string()),
                "latency_ms": latency_ms,
                "proxy_server": parsed.server,
                "runtime": "rust",
            }))
            .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_proxy_formats() {
        let p1 = parse_proxy_string("http://user:pass@1.2.3.4:8080").unwrap();
        assert_eq!(p1.server, "http://1.2.3.4:8080");
        assert_eq!(p1.username.as_deref(), Some("user"));
        assert_eq!(p1.password.as_deref(), Some("pass"));

        let p2 = parse_proxy_string("http://1.2.3.4:8080:alice:secret").unwrap();
        assert_eq!(p2.server, "http://1.2.3.4:8080");
        assert_eq!(p2.username.as_deref(), Some("alice"));
        assert_eq!(p2.password.as_deref(), Some("secret"));

        let p3 = parse_proxy_string("5.6.7.8:3128:bob:pw").unwrap();
        assert_eq!(p3.server, "http://5.6.7.8:3128");
        assert_eq!(p3.username.as_deref(), Some("bob"));

        let p4 = parse_proxy_string("5.6.7.8:3128").unwrap();
        assert_eq!(p4.server, "http://5.6.7.8:3128");
        assert!(p4.username.is_none());

        let p5 = parse_proxy_string("socks5://1.2.3.4:1080").unwrap();
        assert_eq!(p5.scheme, "socks5");
        assert_eq!(p5.port, 1080);

        assert!(parse_proxy_string("not-a-proxy").is_none());
    }

    #[test]
    fn generates_human_alias_and_strong_password() {
        let alias = generate_human_alias();
        assert!(alias.len() >= 4);
        assert!(alias.chars().any(|c| c.is_ascii_digit()));

        let pw = generate_strong_password(16);
        assert_eq!(pw.len(), 16);
        assert!(pw.chars().any(|c| c.is_ascii_lowercase()));
        assert!(pw.chars().any(|c| c.is_ascii_uppercase()));
        assert!(pw.chars().any(|c| c.is_ascii_digit()));
        assert!(pw.chars().any(|c| !c.is_ascii_alphanumeric()));
    }

    #[test]
    fn connection_mapping_matches_node_auth_types() {
        let leonardo = build_connection_from_account(&json!({
            "provider": "leonardo",
            "email": "u@example.com",
            "apiKey": "session=abc",
        }));
        assert_eq!(leonardo["authType"], "cookie");
        assert_eq!(leonardo["cookie"], "session=abc");
        assert!(leonardo.get("apiKey").is_none());

        let qoder = build_connection_from_account(&json!({
            "provider": "qoder",
            "email": "q@example.com",
            "apiKey": "tok-123",
        }));
        assert_eq!(qoder["accessToken"], "tok-123");
        assert_eq!(qoder["providerSpecificData"]["userId"], "q@example.com");
    }
}
