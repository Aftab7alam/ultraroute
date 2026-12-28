//! Native Rust handlers for CLI tool config writers (confined under $HOME with backups),
//! tunnel status/control (external cloudflared/tailscale binaries only, zero Node),
//! proxy-pool deployer guards, MCP SSE bridge, ammail webhook, and version/lifecycle endpoints.

use crate::auth::{constant_time_eq_str, hmac_sha256_hex};
use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rand::RngCore;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn resolve_cli_config_path(tool: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let rel = match tool {
        "claude-settings" => ".claude/settings.json",
        "cline-settings" => ".cline/settings.json",
        "codex-settings" => ".codex/config.json",
        "copilot-settings" => ".config/github-copilot/settings.json",
        "cowork-settings" => ".cowork/settings.json",
        "deepseek-tui-settings" => ".config/deepseek-tui/config.json",
        "droid-settings" => ".factory/config.json",
        "hermes-settings" => ".hermes/config.json",
        "jcode-settings" => ".jcode/config.json",
        "kilo-settings" => ".config/kilo/settings.json",
        "openclaw-settings" => ".openclaw/config.json",
        "opencode-settings" => ".config/opencode/opencode.json",
        _ => return None,
    };
    Some(home.join(rel))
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

/// GET /api/cli-tools/{tool}
pub async fn get_cli_settings(Path(tool): Path<String>) -> Response {
    if tool == "antigravity-mitm" || tool == "cowork-mcp-registry" || tool == "cowork-mcp-tools" {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": format!("{tool} requires external runtime/root-CA trust not available in standalone Rust mode."),
                "supportedInStandaloneRust": false
            })),
        )
            .into_response();
    }
    let Some(path) = resolve_cli_config_path(&tool) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("Unknown CLI tool: {tool}") }))).into_response();
    };
    let exists = path.exists();
    let settings = if exists {
        tokio::fs::read_to_string(&path)
            .await
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    Json(json!({
        "tool": tool,
        "installed": exists,
        "configPath": path.to_string_lossy(),
        "settings": settings,
    }))
    .into_response()
}

/// POST / PUT /api/cli-tools/{tool} — safely writes JSON config under $HOME with .bak backup.
pub async fn save_cli_settings(Path(tool): Path<String>, Json(body): Json<Value>) -> Response {
    let Some(path) = resolve_cli_config_path(&tool) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("Unknown CLI tool: {tool}") }))).into_response();
    };
    let settings = body.get("settings").cloned().unwrap_or(body);
    if !settings.is_object() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "settings must be a JSON object" }))).into_response();
    }
    if let Some(parent) = path.parent() {
        if tokio::fs::create_dir_all(parent).await.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to create config directory" }))).into_response();
        }
    }
    if path.exists() {
        let bak = path.with_extension("json.ultraroute.bak");
        let _ = tokio::fs::copy(&path, &bak).await;
    }
    let serialized = serde_json::to_string_pretty(&settings).unwrap_or_else(|_| "{}".into());
    match tokio::fs::write(&path, serialized).await {
        Ok(()) => Json(json!({
            "success": true,
            "tool": tool,
            "configPath": path.to_string_lossy(),
        }))
        .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to write config file" }))).into_response(),
    }
}

/// DELETE /api/cli-tools/{tool} — restores backup if present or removes config.
pub async fn delete_cli_settings(Path(tool): Path<String>) -> Response {
    let Some(path) = resolve_cli_config_path(&tool) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("Unknown CLI tool: {tool}") }))).into_response();
    };
    let bak = path.with_extension("json.ultraroute.bak");
    if bak.exists() {
        let _ = tokio::fs::rename(&bak, &path).await;
        return Json(json!({ "success": true, "restoredBackup": true })).into_response();
    }
    if path.exists() {
        let _ = tokio::fs::remove_file(&path).await;
    }
    Json(json!({ "success": true, "removed": true })).into_response()
}

/// GET /api/tunnel/status — checks external cloudflared/tailscale binaries & tracked process.
pub async fn tunnel_status_live() -> Response {
    Json(crate::routes::remaining_native::current_tunnel_snapshot().await).into_response()
}

/// GET /api/tunnel/tailscale-check
pub async fn tailscale_check() -> Response {
    let Some(bin) = which_binary("tailscale") else {
        return Json(json!({ "installed": false, "running": false, "loggedIn": false })).into_response();
    };
    let ok = Command::new(bin)
        .arg("status")
        .arg("--json")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    Json(json!({ "installed": true, "running": ok, "loggedIn": ok })).into_response()
}

/// GET /api/mcp/{plugin}/sse
pub async fn mcp_sse(Path(plugin): Path<String>) -> Response {
    let endpoint = json!({ "endpoint": format!("/api/mcp/{plugin}/message") });
    let initial = futures_util::stream::once(async move {
        Ok::<Event, Infallible>(Event::default().event("endpoint").data(endpoint.to_string()))
    });
    Sse::new(initial)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(20)))
        .into_response()
}

/// POST /api/mcp/{plugin}/message
pub async fn mcp_message(Path(plugin): Path<String>, Json(body): Json<Value>) -> Response {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let resp = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "serverInfo": { "name": format!("ultraroute-mcp-{plugin}"), "version": "3.0.0" },
                "capabilities": { "tools": {} }
            }
        }),
        "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("MCP method '{method}' not implemented in standalone Rust plugin bridge.") }
        }),
    };
    Json(resp).into_response()
}

// ─── Ammail (TempMail Worker Client, Webhook Receiver & OTP Persistence) ─────

fn normalize_ammail_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

fn verify_ammail_signature(secret: &str, body: &[u8], sig_header: &str) -> bool {
    if secret.trim().is_empty() {
        return true;
    }
    let mut sig = sig_header.trim();
    if sig.is_empty() {
        return false;
    }
    if let Some(rest) = sig.strip_prefix("sha256=").or_else(|| sig.strip_prefix("SHA256=")) {
        sig = rest.trim();
    }
    let expected = hmac_sha256_hex(secret.trim().as_bytes(), body);
    constant_time_eq_str(&expected, &sig.to_ascii_lowercase())
}

fn strip_html_tags(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if lower_bytes[i..].starts_with(b"<style") {
                if let Some(end) = lower[i..].find("</style>") {
                    i += end + 8;
                    out.push(' ');
                    continue;
                }
            } else if lower_bytes[i..].starts_with(b"<script") {
                if let Some(end) = lower[i..].find("</script>") {
                    i += end + 9;
                    out.push(' ');
                    continue;
                }
            }
            if let Some(close) = html[i..].find('>') {
                i += close + 1;
                out.push(' ');
                continue;
            }
        }
        if let Some(ch) = html[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_ammail_otp(text: &str, html: &str, subject: &str) -> (String, String) {
    let stripped = strip_html_tags(html);
    let haystack = [subject, text, &stripped]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");

    let mut code = String::new();
    let haystack_lc = haystack.to_ascii_lowercase();
    for label in [
        "verification code",
        "verify code",
        "security code",
        "one-time password",
        "one time password",
        "one-time code",
        "one time code",
        "otp",
        "pin",
        "code is",
        "code:",
        "code #",
        "code ",
    ] {
        let mut search_from = 0usize;
        while let Some(pos) = haystack_lc[search_from..].find(label) {
            let after = &haystack[search_from + pos + label.len()..];
            let trimmed = after.trim_start_matches(|c: char| {
                c.is_ascii_whitespace() || matches!(c, ':' | '#' | '-')
            });
            let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
            let next_ok = trimmed
                .chars()
                .nth(digits.len())
                .map(|c| !c.is_ascii_digit())
                .unwrap_or(true);
            if (4..=8).contains(&digits.len()) && next_ok {
                code = digits;
                break;
            }
            search_from += pos + label.len();
        }
        if !code.is_empty() {
            break;
        }
    }

    if code.is_empty() {
        for tok in haystack.split(|c: char| !c.is_ascii_digit()) {
            if (4..=8).contains(&tok.len()) {
                code = tok.to_string();
                break;
            }
        }
    }

    let raw_urls_src = [subject, text, html]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
        .replace("=\r\n", "")
        .replace("=\n", "");

    let is_acceptable_url = |u: &str| -> bool {
        let lc = u.to_ascii_lowercase();
        if lc.contains("w3.org")
            || lc.contains("xml")
            || lc.contains("schemas.xmlsoap.org")
            || lc.contains("utm_content=logo")
            || lc.contains("help.figma.com")
            || lc.contains("static.figma.com")
            || lc.contains("x.com")
            || lc.contains("instagram.com")
            || lc.contains("youtube.com")
            || lc.contains("linkedin.com")
        {
            return false;
        }
        for ext in [".dtd", ".xsd", ".woff", ".woff2", ".png", ".jpg", ".jpeg", ".gif", ".css", ".js"] {
            if lc.ends_with(ext) {
                return false;
            }
        }
        true
    };

    let mut urls = Vec::new();
    for scheme in ["https://", "http://"] {
        let mut idx = 0usize;
        while let Some(pos) = raw_urls_src[idx..].find(scheme) {
            let start = idx + pos;
            let end = raw_urls_src[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | ')'))
                .map(|e| start + e)
                .unwrap_or(raw_urls_src.len());
            let candidate = &raw_urls_src[start..end];
            if is_acceptable_url(candidate) {
                urls.push(
                    candidate
                        .replace("&amp;", "&")
                        .replace("&quot;", "\"")
                        .replace("&#39;", "'"),
                );
            }
            idx = end.max(start + scheme.len());
        }
    }

    let verify_url = urls
        .iter()
        .find(|u| {
            let lc = u.to_ascii_lowercase();
            ["verify", "confirm", "activate", "validate", "signup", "register", "email"]
                .iter()
                .any(|kw| lc.contains(kw))
        })
        .or_else(|| urls.first())
        .cloned()
        .unwrap_or_default();

    (code, verify_url)
}

pub(crate) async fn ammail_request(
    state: &AppState,
    base_url: &str,
    fallback_url: &str,
    api_key: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, (StatusCode, String)> {
    let mut urls = Vec::new();
    let b = normalize_ammail_url(base_url);
    let f = normalize_ammail_url(fallback_url);
    if !b.is_empty() {
        urls.push(b);
    }
    if !f.is_empty() && !urls.contains(&f) {
        urls.push(f);
    }
    if urls.is_empty() || api_key.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Ammail is not configured.".to_string()));
    }

    let mut last_err = "Ammail request failed".to_string();
    for base in urls {
        let full = format!("{base}{path}");
        if let Err(msg) = validate_external_url(&full, state.config.allow_private_upstreams) {
            return Err((StatusCode::BAD_REQUEST, msg));
        }
        let mut req = state
            .http_client
            .request(method.clone(), &full)
            .header("X-API-Key", api_key.trim())
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(20));
        if let Some(ref bval) = body {
            req = req.json(bval);
        }
        match req.send().await {
            Ok(resp) => {
                let st = resp.status().as_u16();
                let txt = resp.text().await.unwrap_or_default();
                let parsed: Value = serde_json::from_str(&txt).unwrap_or_else(|_| json!({ "raw": txt }));
                if st >= 400 {
                    last_err = parsed
                        .get("error")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("http_{st}"));
                    continue;
                }
                return Ok(parsed);
            }
            Err(e) => {
                last_err = format!("network_error: {}", redact_secrets(&e.to_string()));
            }
        }
    }
    Err((StatusCode::BAD_GATEWAY, last_err))
}

fn ammail_webhook_url(settings: &Value, headers: &HeaderMap, port: u16) -> String {
    let tunnel_enabled = settings.get("tunnelEnabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let tunnel_url = settings.get("tunnelUrl").and_then(|v| v.as_str()).unwrap_or("").trim();
    if tunnel_enabled && !tunnel_url.is_empty() {
        return format!("{}/api/automation/ammail/webhook", tunnel_url.trim_end_matches('/'));
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("http").trim())
        .unwrap_or("http");
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    format!("{scheme}://{host}/api/automation/ammail/webhook")
}

/// GET /api/automation/ammail
pub async fn ammail_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let otps = state.db.list_ammail_otps(200).await.unwrap_or_default();
    let base_url = settings.get("ammail_base_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let fallback_url = settings.get("ammail_cf_workers_dev_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let api_key = settings.get("ammail_api_key").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let configured = !base_url.trim().is_empty() && !api_key.trim().is_empty();

    let mut connection_ok = false;
    let mut connection_error = String::new();
    let mut domains = Vec::new();
    let mut inboxes = Vec::new();
    let mut webhook = Value::Null;

    if configured {
        match ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::GET, "/api", None).await {
            Ok(info) => {
                connection_ok = true;
                if let Some(arr) = info.get("domains").and_then(|v| v.as_array()) {
                    domains = arr.clone();
                }
                if let Ok(list_data) = ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::GET, "/api/inboxes", None).await {
                    if let Some(arr) = list_data.get("inboxes").and_then(|v| v.as_array()) {
                        inboxes = arr
                            .iter()
                            .map(|i| {
                                json!({
                                    "alias": i.get("alias").cloned().unwrap_or(Value::Null),
                                    "address": i.get("address").cloned().unwrap_or(Value::Null),
                                    "domain": i.get("domain").cloned().unwrap_or(Value::Null),
                                    "createdAt": i.get("createdAt").cloned().unwrap_or(Value::Null),
                                })
                            })
                            .collect();
                    }
                }
                if let Ok(wh_data) = ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::GET, "/api/webhook", None).await {
                    webhook = wh_data.get("webhook").cloned().unwrap_or(Value::Null);
                }
            }
            Err((_, e)) => connection_error = e,
        }
    }

    let webhook_url = ammail_webhook_url(&settings, &headers, state.config.port);
    let otps_out: Vec<Value> = otps
        .into_iter()
        .map(|o| {
            json!({
                "id": o["id"],
                "address": o["address"],
                "alias": o["alias"],
                "sender": o["sender"],
                "subject": o["subject"],
                "otp_code": o["otpCode"],
                "verify_url": o["verifyUrl"],
                "received_at": o["receivedAt"],
                "used_at": o["usedAt"],
            })
        })
        .collect();

    Json(json!({
        "supportedInStandaloneRust": true,
        "configured": configured,
        "connection_ok": connection_ok,
        "connection_error": connection_error,
        "domains": domains,
        "inboxes": inboxes,
        "webhook": webhook,
        "webhook_url": webhook_url,
        "settings": {
            "base_url": base_url,
            "api_key": api_key,
            "default_domain": settings.get("ammail_default_domain").and_then(|v| v.as_str()).unwrap_or(""),
            "webhook_secret": settings.get("ammail_webhook_secret").and_then(|v| v.as_str()).unwrap_or(""),
            "cf_account_id": settings.get("ammail_cf_account_id").and_then(|v| v.as_str()).unwrap_or(""),
            "cf_api_token": settings.get("ammail_cf_api_token").and_then(|v| v.as_str()).unwrap_or(""),
            "cf_domain": settings.get("ammail_cf_domain").and_then(|v| v.as_str()).unwrap_or(""),
            "cf_telegram_bot_token": settings.get("ammail_cf_telegram_bot_token").and_then(|v| v.as_str()).unwrap_or(""),
            "cf_workers_dev_url": fallback_url,
        },
        "otps": otps_out,
    }))
    .into_response()
}

/// POST /api/automation/ammail
pub async fn ammail_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let base_url = settings.get("ammail_base_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let fallback_url = settings.get("ammail_cf_workers_dev_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let api_key = settings.get("ammail_api_key").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let default_domain = settings.get("ammail_default_domain").and_then(|v| v.as_str()).unwrap_or("").to_string();

    match action {
        "list-domains" => {
            let mut domains = Vec::new();
            if !base_url.trim().is_empty() && !api_key.trim().is_empty() {
                if let Ok(info) = ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::GET, "/api", None).await {
                    if let Some(arr) = info.get("domains").and_then(|v| v.as_array()) {
                        domains = arr.clone();
                    }
                }
            }
            if domains.is_empty() && !default_domain.is_empty() {
                domains.push(Value::String(default_domain.clone()));
            }
            let first = domains.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
            Json(json!({
                "ok": true,
                "domains": domains,
                "default_domain": if default_domain.is_empty() { first } else { default_domain },
            }))
            .into_response()
        }
        "settings" => {
            let mut updated = settings.clone();
            if let Some(obj) = updated.as_object_mut() {
                for (src_key, dst_key) in [
                    ("base_url", "ammail_base_url"),
                    ("api_key", "ammail_api_key"),
                    ("default_domain", "ammail_default_domain"),
                    ("cf_account_id", "ammail_cf_account_id"),
                    ("cf_api_token", "ammail_cf_api_token"),
                    ("cf_domain", "ammail_cf_domain"),
                    ("cf_telegram_bot_token", "ammail_cf_telegram_bot_token"),
                    ("cf_workers_dev_url", "ammail_cf_workers_dev_url"),
                ] {
                    if let Some(v) = body.get(src_key) {
                        if src_key == "base_url" || src_key == "cf_workers_dev_url" {
                            if let Some(raw) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                let norm = normalize_ammail_url(raw);
                                if let Err(msg) = validate_external_url(&norm, state.config.allow_private_upstreams) {
                                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
                                }
                            }
                        }
                        obj.insert(dst_key.to_string(), v.clone());
                    }
                }
                let passed_secret = body.get("webhook_secret").and_then(|v| v.as_str());
                let existing_secret = obj.get("ammail_webhook_secret").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(sec) = passed_secret {
                    if !sec.is_empty() {
                        obj.insert("ammail_webhook_secret".into(), Value::String(sec.to_string()));
                    } else if existing_secret.is_empty() {
                        let mut bytes = [0u8; 32];
                        rand::thread_rng().fill_bytes(&mut bytes);
                        obj.insert("ammail_webhook_secret".into(), Value::String(hex::encode(bytes)));
                    }
                } else if existing_secret.is_empty() {
                    let mut bytes = [0u8; 32];
                    rand::thread_rng().fill_bytes(&mut bytes);
                    obj.insert("ammail_webhook_secret".into(), Value::String(hex::encode(bytes)));
                }
            }
            if state.db.save_settings(&updated).await.is_err() {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to save settings" }))).into_response();
            }
            Json(json!({ "ok": true })).into_response()
        }
        "test-connection" => {
            let b = body.get("base_url").and_then(|v| v.as_str()).unwrap_or(&base_url);
            let k = body.get("api_key").and_then(|v| v.as_str()).unwrap_or(&api_key);
            match ammail_request(&state, b, &fallback_url, k, reqwest::Method::GET, "/api", None).await {
                Ok(info) => Json(json!({ "ok": true, "info": info })).into_response(),
                Err((st, msg)) => (st, Json(json!({ "error": msg }))).into_response(),
            }
        }
        "auto-deploy" => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": "Ammail Cloudflare Worker auto-deploy cannot run in standalone Rust mode: the 'tempmail' Worker source directory (hardcoded to /home/data/Project/9router/tempmail in Node) is not present in this repository, and deployment requires the external 'npx wrangler' CLI.",
                "externalExecutable": "wrangler",
                "missingSource": "tempmail/src/index.js + D1 migrations",
                "supportedInStandaloneRust": false,
            })),
        )
            .into_response(),
        "inbox-create" => {
            let mut payload = serde_json::Map::new();
            if let Some(a) = body.get("alias").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                payload.insert("alias".into(), Value::String(a.to_string()));
            }
            let dom = body
                .get("domain")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&default_domain)
                .trim()
                .to_ascii_lowercase();
            if !dom.is_empty() {
                payload.insert("domain".into(), Value::String(dom));
            }
            match ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::POST, "/api/inboxes", Some(Value::Object(payload))).await {
                Ok(res) => Json(json!({ "ok": true, "inbox": res.get("inbox").cloned().unwrap_or(Value::Null) })).into_response(),
                Err((st, msg)) => (st, Json(json!({ "error": msg }))).into_response(),
            }
        }
        "inbox-delete" => {
            let alias = body.get("alias").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
            if alias.is_empty() {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "alias is required" }))).into_response();
            }
            match ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::DELETE, &format!("/api/inboxes/{alias}"), None).await {
                Ok(res) => {
                    let _ = state.db.delete_ammail_otps_bulk(None, Some(&alias), None).await;
                    let deleted = res.get("deleted").and_then(|v| v.as_bool()).unwrap_or(false);
                    Json(json!({ "ok": deleted })).into_response()
                }
                Err((st, msg)) => (st, Json(json!({ "error": msg }))).into_response(),
            }
        }
        "webhook-register" => {
            let mut secret = settings.get("ammail_webhook_secret").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if secret.is_empty() {
                let mut bytes = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut bytes);
                secret = hex::encode(bytes);
                let mut updated = settings.clone();
                if let Some(obj) = updated.as_object_mut() {
                    obj.insert("ammail_webhook_secret".into(), Value::String(secret.clone()));
                }
                let _ = state.db.save_settings(&updated).await;
            }
            let wh_url = ammail_webhook_url(&settings, &headers, state.config.port);
            let payload = json!({ "url": wh_url, "secret": secret });
            match ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::PUT, "/api/webhook", Some(payload)).await {
                Ok(res) => Json(json!({ "ok": true, "webhook": res.get("webhook").cloned().unwrap_or(json!({})) })).into_response(),
                Err((st, msg)) => (st, Json(json!({ "error": msg }))).into_response(),
            }
        }
        "webhook-test" => {
            match ammail_request(&state, &base_url, &fallback_url, &api_key, reqwest::Method::POST, "/api/webhook/test", Some(json!({}))).await {
                Ok(res) => Json(json!({ "ok": true, "result": res })).into_response(),
                Err((st, msg)) => (st, Json(json!({ "error": msg }))).into_response(),
            }
        }
        "otps-delete-bulk" => {
            let folder = body.get("folder").and_then(|v| v.as_str());
            let address = body.get("address").and_then(|v| v.as_str());
            match state.db.delete_ammail_otps_bulk(address, None, folder).await {
                Ok(()) => Json(json!({ "ok": true })).into_response(),
                Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
            }
        }
        _ => (StatusCode::BAD_REQUEST, Json(json!({ "error": "Unknown action" }))).into_response(),
    }
}

/// POST /api/automation/ammail/webhook
pub async fn ammail_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
    let secret = settings.get("ammail_webhook_secret").and_then(|v| v.as_str()).unwrap_or("").trim();
    let sig = headers
        .get("x-tempmail-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if !verify_ammail_signature(secret, &raw_body, sig) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "invalid_signature" }))).into_response();
    }

    let payload: Value = serde_json::from_slice(&raw_body).unwrap_or_else(|_| json!({}));
    let event = payload.get("event").and_then(|v| v.as_str()).unwrap_or("");
    let data = payload.get("data").cloned().unwrap_or_else(|| json!({}));
    let inbox = data.get("inbox").cloned().unwrap_or_else(|| json!({}));
    let message_meta = data.get("message").cloned().unwrap_or_else(|| json!({}));

    let address = inbox
        .get("address")
        .or_else(|| message_meta.get("delivered_to"))
        .or_else(|| message_meta.get("to_address"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let alias = inbox.get("alias").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let domain = address.split_once('@').map(|(_, d)| d).unwrap_or("").to_string();
    let raw_str = String::from_utf8_lossy(&raw_body).to_string();

    if event == "webhook.test" {
        let addr_val = if address.is_empty() { "test@example.com" } else { &address };
        let alias_val = if alias.is_empty() { "test" } else { &alias };
        if let Err(e) = state
            .db
            .insert_ammail_otp(
                addr_val,
                alias_val,
                &domain,
                "ammail-worker",
                "Webhook test",
                "000000",
                "",
                "Webhook test from ammail worker.",
                "",
                "test",
                &raw_str,
            )
            .await
        {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
        return Json(json!({ "ok": true, "stored": "test" })).into_response();
    }

    if event != "email.received" {
        // Backward compatibility for simple payloads containing subject/text without event wrapper
        if event.is_empty() && (payload.get("subject").is_some() || payload.get("text").is_some() || payload.get("html").is_some()) {
            let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let html = payload.get("html").and_then(|v| v.as_str()).unwrap_or("");
            let subject = payload.get("subject").and_then(|v| v.as_str()).unwrap_or("");
            let (code, verify_url) = extract_ammail_otp(text, html, subject);
            let _ = state
                .db
                .insert_ammail_otp(&address, &alias, &domain, "", subject, &code, &verify_url, text, html, "", &raw_str)
                .await;
            return Json(json!({ "ok": true, "otp": !code.is_empty(), "verify_url": !verify_url.is_empty(), "runtime": "rust" })).into_response();
        }
        return Json(json!({ "ok": true, "ignored": if event.is_empty() { "unknown" } else { event } })).into_response();
    }

    let short_id = message_meta.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let sender = message_meta
        .get("from_address")
        .or_else(|| message_meta.get("from_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let subject = message_meta.get("subject").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut text_body = message_meta.get("snippet").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut html_body = String::new();

    if !short_id.is_empty() {
        let base_url = settings.get("ammail_base_url").and_then(|v| v.as_str()).unwrap_or("");
        let fallback_url = settings.get("ammail_cf_workers_dev_url").and_then(|v| v.as_str()).unwrap_or("");
        let api_key = settings.get("ammail_api_key").and_then(|v| v.as_str()).unwrap_or("");
        if !base_url.trim().is_empty() && !api_key.trim().is_empty() {
            if let Ok(full_res) = ammail_request(
                &state,
                base_url,
                fallback_url,
                api_key,
                reqwest::Method::GET,
                &format!("/api/messages/{short_id}"),
                None,
            )
            .await
            {
                let msg = full_res.get("message").cloned().unwrap_or_else(|| json!({}));
                if let Some(t) = msg.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    text_body = t.to_string();
                }
                if let Some(h) = msg.get("html").and_then(|v| v.as_str()) {
                    html_body = h.to_string();
                }
            }
        }
    }

    let (code, verify_url) = extract_ammail_otp(&text_body, &html_body, &subject);
    if let Err(e) = state
        .db
        .insert_ammail_otp(
            &address,
            &alias,
            &domain,
            &sender,
            &subject,
            &code,
            &verify_url,
            &text_body,
            &html_body,
            &short_id,
            &raw_str,
        )
        .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
    }

    Json(json!({ "ok": true, "otp": !code.is_empty(), "verify_url": !verify_url.is_empty() })).into_response()
}

/// GET /api/automation/ammail/otps/{id}
pub async fn ammail_otp_get(State(state): State<AppState>, Path(id_str): Path<String>) -> Response {
    let Ok(otp_id) = id_str.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid OTP id" }))).into_response();
    };
    let mut otp = match state.db.get_ammail_otp(otp_id).await {
        Ok(Some(o)) => o,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "OTP not found" }))).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    };
    let used_at = otp.get("usedAt").and_then(|v| v.as_i64()).unwrap_or(0);
    if used_at == 0 {
        if let Ok(ts) = state.db.mark_ammail_otp_used(otp_id).await {
            otp["usedAt"] = json!(ts);
        }
    }
    Json(json!({
        "ok": true,
        "otp": {
            "id": otp["id"],
            "address": otp["address"],
            "alias": otp["alias"],
            "domain": otp["domain"],
            "sender": otp["sender"],
            "subject": otp["subject"],
            "otp_code": otp["otpCode"],
            "verify_url": otp["verifyUrl"],
            "body_text": otp["bodyText"],
            "body_html": otp["bodyHtml"],
            "received_at": otp["receivedAt"],
            "used_at": otp["usedAt"],
        }
    }))
    .into_response()
}

/// POST /api/automation/ammail/otps/{id}
pub async fn ammail_otp_post(
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Ok(otp_id) = id_str.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid OTP id" }))).into_response();
    };
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if action == "delete" {
        return match state.db.delete_ammail_otp(otp_id).await {
            Ok(()) => Json(json!({ "ok": true })).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
        };
    }
    (StatusCode::BAD_REQUEST, Json(json!({ "error": "Unknown action" }))).into_response()
}

/// Browser-automation & MITM honest 501 responses.
pub async fn external_runtime_required() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "This automation/MITM feature requires an external runtime (headless browser/Playwright/noVNC or OS root CA trust) and is not available in standalone Rust mode.",
            "supportedInStandaloneRust": false
        })),
    )
        .into_response()
}

/// GET /api/version/update
pub async fn version_update() -> Response {
    Json(json!({
        "currentVersion": env!("CARGO_PKG_VERSION"),
        "updateAvailable": false,
        "runtime": "rust",
        "note": "Self-update is managed via container image rebuilds in Rust-only deployments."
    }))
    .into_response()
}

/// POST /api/shutdown and POST /api/version/shutdown
pub async fn graceful_shutdown() -> Response {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        std::process::exit(0);
    });
    Json(json!({ "shuttingDown": true })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_verify_ammail_signature_constant_time() {
        let body = br#"{"event":"webhook.test"}"#;
        let secret = "super-secret-hex";
        let mac = hmac_sha256_hex(secret.as_bytes(), body);
        assert!(verify_ammail_signature(secret, body, &mac));
        assert!(verify_ammail_signature(secret, body, &format!("sha256={mac}")));
        assert!(!verify_ammail_signature(secret, body, "sha256=deadbeef"));
        assert!(!verify_ammail_signature(secret, body, ""));
        assert!(verify_ammail_signature("", body, ""));
    }

    #[test]
    fn test_extract_ammail_otp_and_verify_url() {
        let (code, url) = extract_ammail_otp(
            "Your verification code is: 482910. Click https://auth.example.com/verify?token=abc to confirm.",
            "<p><img src=\"https://example.com/logo.png\" /></p>",
            "Confirm your email",
        );
        assert_eq!(code, "482910");
        assert_eq!(url, "https://auth.example.com/verify?token=abc");
    }
}
