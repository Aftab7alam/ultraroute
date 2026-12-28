use crate::state::AppState;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

const PUBLIC_API_PATHS: &[&str] = &[
    "/api/health",
    "/api/init",
    "/api/locale",
    "/api/auth/login",
    "/api/auth/logout",
    "/api/auth/status",
    "/api/auth/oidc/start",
    "/api/auth/oidc/callback",
    "/api/version",
    "/api/settings/require-login",
    "/api/automation/ammail/webhook",
];

const PUBLIC_PREFIXES: &[&str] = &["/v1", "/v1beta", "/api/v1", "/api/v1beta"];

const ALWAYS_PROTECTED: &[&str] = &[
    "/api/shutdown",
    "/api/settings/database",
    "/api/version/shutdown",
    "/api/version/update",
];

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SessionClaims {
    pub authenticated: bool,
    #[serde(default)]
    pub oidc: Option<bool>,
    #[serde(rename = "oidcName", default)]
    pub oidc_name: Option<String>,
    #[serde(rename = "oidcEmail", default)]
    pub oidc_email: Option<String>,
    pub iat: usize,
    pub exp: usize,
}

#[derive(Clone, Default)]
pub struct LoginLimiter {
    inner: Arc<Mutex<HashMap<String, FailRecord>>>,
}

#[derive(Clone, Debug)]
struct FailRecord {
    count: u32,
    locked_until: Option<Instant>,
    last_attempt: Instant,
}

const MAX_ATTEMPTS: u32 = 5;
const LOCK_DURATION: Duration = Duration::from_secs(60);

impl LoginLimiter {
    pub fn check_lock(&self, ip: &str) -> Option<u64> {
        let mut map = self.inner.lock().unwrap();
        if let Some(rec) = map.get(ip) {
            if let Some(until) = rec.locked_until {
                if until > Instant::now() {
                    return Some((until - Instant::now()).as_secs().max(1));
                }
            }
            if rec.last_attempt.elapsed() > Duration::from_secs(600) {
                map.remove(ip);
            }
        }
        None
    }

    pub fn record_fail(&self, ip: &str) -> (u32, Option<u64>) {
        let mut map = self.inner.lock().unwrap();
        let rec = map.entry(ip.to_string()).or_insert(FailRecord {
            count: 0,
            locked_until: None,
            last_attempt: Instant::now(),
        });
        rec.last_attempt = Instant::now();
        rec.count += 1;
        if rec.count >= MAX_ATTEMPTS {
            rec.locked_until = Some(Instant::now() + LOCK_DURATION);
            rec.count = 0;
            (0, Some(LOCK_DURATION.as_secs()))
        } else {
            (MAX_ATTEMPTS - rec.count, None)
        }
    }

    pub fn record_success(&self, ip: &str) {
        self.inner.lock().unwrap().remove(ip);
    }
}

pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    bool::from(ha.ct_eq(&hb)) && a.len() == b.len()
}

pub fn create_session_token(secret: &str) -> Result<String, String> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = SessionClaims {
        authenticated: true,
        oidc: None,
        oidc_name: None,
        oidc_email: None,
        iat: now,
        exp: now + 24 * 60 * 60,
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| format!("JWT encode failed: {e}"))
}

pub fn verify_session_token(secret: &str, token: &str) -> Option<SessionClaims> {
    if token.is_empty() {
        return None;
    }
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = true;
    decode::<SessionClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .ok()
    .map(|d| d.claims)
}

pub fn extract_dashboard_token(headers: &HeaderMap) -> Option<String> {
    if let Some(cookie_hdr) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix("9r_session=") {
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    if let Some(hdr) = headers.get("x-9r-session").and_then(|v| v.to_str().ok()) {
        let trimmed = hdr.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub fn should_use_secure_cookie(headers: &HeaderMap, force_secure: bool) -> bool {
    if force_secure {
        return true;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

pub fn build_session_cookie(token: &str, secure: bool) -> String {
    if secure {
        format!("9r_session={token}; Path=/; HttpOnly; Secure; SameSite=None; Partitioned; Max-Age=86400")
    } else {
        format!("9r_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=86400")
    }
}

pub fn clear_session_cookie(secure: bool) -> String {
    if secure {
        "9r_session=; Path=/; HttpOnly; Secure; SameSite=None; Partitioned; Max-Age=0".to_string()
    } else {
        "9r_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0".to_string()
    }
}

pub fn generate_api_key_with_machine(secret: &str, machine_id: &str) -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    let key_id: String = (0..6)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect();
    // Match HMAC-SHA256(secret, machineId + keyId) first 8 hex chars
    let crc = hmac_sha256_hex_prefix(secret.as_bytes(), format!("{machine_id}{key_id}").as_bytes());
    format!("sk-{machine_id}-{key_id}-{crc}")
}

fn hmac_sha256_hex_prefix(key: &[u8], msg: &[u8]) -> String {
    hmac_sha256_hex(key, msg)[..8].to_string()
}

pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    // RFC 2104 HMAC-SHA256 without adding an extra crate dependency
    let block_size = 64;
    let mut k = vec![0u8; block_size];
    if key.len() > block_size {
        let digest = Sha256::digest(key);
        k[..digest.len()].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = vec![0x36u8; block_size];
    let mut opad = vec![0x5cu8; block_size];
    for i in 0..block_size {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_hash);
    let mac = outer.finalize();
    hex::encode(mac)
}

pub fn derive_machine_id(salt: &str) -> String {
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "ultraroute-host".into());
    let mut h = Sha256::new();
    h.update(host.as_bytes());
    h.update(salt.as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}

pub fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(v) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(rest) = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")) {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

pub fn client_ip(headers: &HeaderMap) -> String {
    if let Some(fwd) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = fwd.split(',').next() {
            let t = first.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    "127.0.0.1".to_string()
}

pub async fn auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();

    let is_api_or_proxy = path == "/api"
        || path.starts_with("/api/")
        || path == "/v1"
        || path.starts_with("/v1/")
        || path == "/v1beta"
        || path.starts_with("/v1beta/");
    if !is_api_or_proxy {
        return next.run(req).await;
    }

    if PUBLIC_API_PATHS
        .iter()
        .any(|p| path == *p || path.starts_with(&format!("{p}/")))
    {
        return next.run(req).await;
    }
    if PUBLIC_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return next.run(req).await;
    }

    // Internal CLI / self-probe token
    if let Some(cli) = req.headers().get("x-9r-cli-token").and_then(|v| v.to_str().ok()) {
        if constant_time_eq_str(cli, &state.cli_token) {
            return next.run(req).await;
        }
    }

    let always_protected = ALWAYS_PROTECTED
        .iter()
        .any(|p| path == *p || path.starts_with(&format!("{p}/")));

    let settings = match state.db.get_settings().await {
        Ok(s) => s,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Auth error" })),
            )
                .into_response();
        }
    };

    let require_login = settings
        .get("requireLogin")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if let Some(token) = extract_dashboard_token(req.headers()) {
        if verify_session_token(&state.config.jwt_secret, &token).is_some() {
            return next.run(req).await;
        }
    }

    if !require_login && !always_protected {
        return next.run(req).await;
    }

    if let Some(api_key) = extract_api_key(req.headers()) {
        if matches!(state.db.validate_api_key(&api_key).await, Ok(true)) {
            return next.run(req).await;
        }
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized" })),
    )
        .into_response()
}
