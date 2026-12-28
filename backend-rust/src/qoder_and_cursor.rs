//! Native Rust implementation of:
//!   1. Qoder COSY (RSA PKCS#1 v1.5 + AES-128-CBC + MD5) signer, model-list fetcher/cache,
//!      WAF body encoder, and PKCE device-token OAuth flow.
//!   2. Cursor Connect-RPC protobuf wire encoder/decoder, Jyh cipher checksum,
//!      gzip/zlib/raw-deflate frame decompression, and OpenAI SSE/JSON conversion.

use crate::translator::{normalize_qoder_messages, qoder_encode_body};
use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use md5::{Digest as Md5Digest, Md5};
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

// ==================== QODER COSY ====================

pub const QODER_OPENAPI_BASE: &str = "https://openapi.qoder.sh";
pub const QODER_LOGIN_URL: &str = "https://qoder.com/device/selectAccounts";
pub const QODER_CHAT_URL_ENCODED: &str =
    "https://api3.qoder.sh/algo/api/v2/service/pro/sse/agent_chat_generation?FetchKeys=llm_model_result&AgentId=agent_common&Encode=1";
pub const QODER_MODEL_LIST_URL: &str = "https://api3.qoder.sh/algo/api/v2/model/list";

#[cfg(test)]
pub const QODER_CHAT_SIG_PATH: &str = "/api/v2/service/pro/sse/agent_chat_generation";

pub const QODER_IDE_VERSION: &str = "1.0.0";
pub const QODER_CLIENT_TYPE: &str = "5";
pub const QODER_DATA_POLICY: &str = "disagree";
pub const QODER_LOGIN_VERSION: &str = "v2";
pub const QODER_MACHINE_OS: &str = "x86_64_windows";
pub const QODER_MACHINE_TYPE: &str = "5";

pub const QODER_RSA_PUBLIC_KEY_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDA8iMH5c02LilrsERw9t6Pv5Nc\n\
4k6Pz1EaDicBMpdpxKduSZu5OANqUq8er4GM95omAGIOPOh+Nx0spthYA2BqGz+l\n\
6HRkPJ7S236FZz73In/KVuLnwI8JJ2CbuJap8kvheCCZpmAWpb/cPx/3Vr/J6I17\n\
XcW+ML9FoCI6AOvOzwIDAQAB\n\
-----END PUBLIC KEY-----";

pub struct QoderCreds<'a> {
    pub user_id: &'a str,
    pub auth_token: &'a str,
    pub name: &'a str,
    pub email: &'a str,
    pub machine_id: Option<&'a str>,
}

pub fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn aes_128_cbc_pkcs7_b64(plaintext: &[u8], key: &[u8; 16]) -> Result<String, String> {
    let cipher = Aes128CbcEnc::new(key.into(), key.into());
    let encrypted = cipher.encrypt_padded_vec_mut::<Pkcs7>(plaintext);
    Ok(B64.encode(encrypted))
}

fn rsa_encrypt_pkcs1_b64(pubkey: &RsaPublicKey, data: &[u8]) -> Result<String, String> {
    let mut rng = rand::thread_rng();
    let enc = pubkey
        .encrypt(&mut rng, Pkcs1v15Encrypt, data)
        .map_err(|e| format!("COSY RSA encrypt failed: {e}"))?;
    Ok(B64.encode(enc))
}

fn compute_sig_path(request_url: &str) -> String {
    let Ok(parsed) = url::Url::parse(request_url) else {
        return String::new();
    };
    let path = parsed.path();
    path.strip_prefix("/algo").unwrap_or(path).to_string()
}

pub fn build_cosy_headers_with_key(
    body: &[u8],
    request_url: &str,
    creds: &QoderCreds<'_>,
    pubkey: &RsaPublicKey,
) -> Result<Vec<(String, String)>, String> {
    if creds.user_id.trim().is_empty() {
        return Err("cosy: user id is empty".to_string());
    }
    if creds.auth_token.trim().is_empty() {
        return Err("cosy: auth token is empty".to_string());
    }

    let uuid_str = uuid::Uuid::new_v4().to_string();
    let mut aes_key = [0u8; 16];
    aes_key.copy_from_slice(&uuid_str.as_bytes()[..16]);

    let user_info = json!({
        "uid": creds.user_id,
        "security_oauth_token": creds.auth_token,
        "name": creds.name,
        "aid": "",
        "email": creds.email,
    });
    let info_b64 = aes_128_cbc_pkcs7_b64(user_info.to_string().as_bytes(), &aes_key)?;
    let cosy_key = rsa_encrypt_pkcs1_b64(pubkey, &aes_key)?;

    let timestamp = chrono::Utc::now().timestamp().to_string();
    let req_id = uuid::Uuid::new_v4().to_string();
    let payload_json = json!({
        "version": "v1",
        "requestId": req_id,
        "info": info_b64,
        "cosyVersion": QODER_IDE_VERSION,
        "ideVersion": "",
    });
    let payload_b64 = B64.encode(payload_json.to_string().as_bytes());

    let sig_path = compute_sig_path(request_url);
    // Concatenate raw bytes directly so non-ASCII bytes match JS Buffer.from(..., "latin1")
    let mut sig_input = Vec::with_capacity(payload_b64.len() + cosy_key.len() + timestamp.len() + body.len() + sig_path.len() + 8);
    sig_input.extend_from_slice(payload_b64.as_bytes());
    sig_input.push(b'\n');
    sig_input.extend_from_slice(cosy_key.as_bytes());
    sig_input.push(b'\n');
    sig_input.extend_from_slice(timestamp.as_bytes());
    sig_input.push(b'\n');
    sig_input.extend_from_slice(body);
    sig_input.push(b'\n');
    sig_input.extend_from_slice(sig_path.as_bytes());
    let sig = md5_hex(&sig_input);

    let machine_id = creds
        .machine_id
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let body_hash = md5_hex(body);
    let body_len = body.len().to_string();

    Ok(vec![
        ("Authorization".into(), format!("Bearer COSY.{payload_b64}.{sig}")),
        ("Cosy-Key".into(), cosy_key),
        ("Cosy-User".into(), creds.user_id.to_string()),
        ("Cosy-Date".into(), timestamp),
        ("Cosy-Version".into(), QODER_IDE_VERSION.into()),
        ("Cosy-Machineid".into(), machine_id.clone()),
        ("Cosy-Machinetoken".into(), machine_id),
        ("Cosy-Machinetype".into(), QODER_MACHINE_TYPE.into()),
        ("Cosy-Machineos".into(), QODER_MACHINE_OS.into()),
        ("Cosy-Clienttype".into(), QODER_CLIENT_TYPE.into()),
        ("Cosy-Clientip".into(), "127.0.0.1".into()),
        ("Cosy-Bodyhash".into(), body_hash),
        ("Cosy-Bodylength".into(), body_len),
        ("Cosy-Sigpath".into(), sig_path),
        ("Cosy-Data-Policy".into(), QODER_DATA_POLICY.into()),
        ("Cosy-Organization-Id".into(), String::new()),
        ("Cosy-Organization-Tags".into(), String::new()),
        ("Login-Version".into(), QODER_LOGIN_VERSION.into()),
        ("X-Request-Id".into(), uuid::Uuid::new_v4().to_string()),
    ])
}

pub fn build_cosy_headers(
    body: &[u8],
    request_url: &str,
    creds: &QoderCreds<'_>,
) -> Result<Vec<(String, String)>, String> {
    let pubkey = RsaPublicKey::from_public_key_pem(QODER_RSA_PUBLIC_KEY_PEM)
        .map_err(|e| format!("Invalid Qoder RSA public key: {e}"))?;
    build_cosy_headers_with_key(body, request_url, creds, &pubkey)
}

#[derive(Clone)]
struct CachedModelConfig {
    fetched_at: Instant,
    data: Value,
}

fn qoder_model_cache() -> &'static Mutex<HashMap<String, CachedModelConfig>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedModelConfig>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub async fn fetch_qoder_model_config(
    client: &reqwest::Client,
    creds: &QoderCreds<'_>,
    model_list_url: Option<&str>,
) -> Option<Value> {
    let cache_key = creds.user_id.to_string();
    if let Ok(guard) = qoder_model_cache().lock() {
        if let Some(entry) = guard.get(&cache_key) {
            if entry.fetched_at.elapsed() < Duration::from_secs(3600) {
                return Some(entry.data.clone());
            }
        }
    }
    let url = model_list_url.unwrap_or(QODER_MODEL_LIST_URL);
    let headers = build_cosy_headers(b"", url, creds).ok()?;
    let mut req = client.get(url).header("Accept", "application/json");
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    if let Ok(mut guard) = qoder_model_cache().lock() {
        guard.insert(
            cache_key,
            CachedModelConfig {
                fetched_at: Instant::now(),
                data: body.clone(),
            },
        );
    }
    Some(body)
}

pub fn build_qoder_chat_payload(
    model_id: &str,
    oai_body: &Value,
    model_config: Option<&Value>,
) -> Value {
    let msgs = oai_body
        .get("messages")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let (norm_msgs, system_prompt) = normalize_qoder_messages(msgs);
    let mut payload = json!({
        "chat_id": uuid::Uuid::new_v4().to_string(),
        "model": model_id,
        "messages": norm_msgs,
        "stream": true,
        "agent_id": "agent_common",
    });
    if !system_prompt.is_empty() {
        payload["system"] = Value::String(system_prompt);
    }
    if let Some(max_tok) = oai_body.get("max_tokens").or_else(|| oai_body.get("max_completion_tokens")) {
        payload["max_tokens"] = max_tok.clone();
    }
    if let Some(temp) = oai_body.get("temperature") {
        payload["temperature"] = temp.clone();
    }
    if let Some(tools) = oai_body.get("tools") {
        if tools.is_array() {
            payload["tools"] = tools.clone();
        }
    }
    if let Some(cfg) = model_config {
        if let Some(list) = cfg
            .get("data")
            .and_then(|d| d.get("models").or(Some(d)))
            .and_then(|v| v.as_array())
        {
            if let Some(found) = list
                .iter()
                .find(|m| m.get("id").or_else(|| m.get("model")).and_then(|v| v.as_str()) == Some(model_id))
            {
                if let Some(ctx) = found.get("model_config").cloned() {
                    payload["model_config"] = ctx;
                }
            }
        }
    }
    payload
}

pub fn prepare_qoder_signed_raw(
    model_id: &str,
    request_url: &str,
    creds: &QoderCreds<'_>,
    oai_body: &Value,
    model_config: Option<&Value>,
) -> Result<(Vec<(String, String)>, Vec<u8>), String> {
    let payload = build_qoder_chat_payload(model_id, oai_body, model_config);
    let raw_json = serde_json::to_vec(&payload).unwrap_or_default();
    let encoded_body = qoder_encode_body(&raw_json);
    let mut headers = build_cosy_headers(&encoded_body, request_url, creds)?;
    headers.push(("Content-Type".into(), "application/json".into()));
    headers.push(("Accept".into(), "text/event-stream".into()));
    headers.push(("Accept-Encoding".into(), "identity".into()));
    Ok((headers, encoded_body))
}

pub fn qoder_initiate_device_flow() -> (String, String, String, String) {
    let nonce = uuid::Uuid::new_v4().to_string();
    let mut verifier_bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut verifier_bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(verifier_bytes);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = url::Url::parse(QODER_LOGIN_URL).expect("static qoder login url");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("nonce", &nonce);
        q.append_pair("challenge", &challenge);
        q.append_pair("challenge_method", "S256");
    }
    (url.to_string(), nonce, verifier, challenge)
}

pub async fn qoder_poll_device_token(
    client: &reqwest::Client,
    nonce: &str,
    verifier: &str,
    challenge: &str,
    poll_base_override: Option<&str>,
) -> Result<(u16, Value), String> {
    let default_url = format!("{QODER_OPENAPI_BASE}/api/v1/deviceToken/poll");
    let base = poll_base_override.unwrap_or(&default_url);
    let mut url = url::Url::parse(base).map_err(|e| format!("Invalid Qoder poll URL: {e}"))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("nonce", nonce);
        q.append_pair("verifier", verifier);
        q.append_pair("challenge_method", "S256");
        q.append_pair("challenge", challenge);
    }
    let resp = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| crate::safety::redact_secrets(&e.to_string()))?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    Ok((status, body))
}

pub async fn qoder_fetch_user_info(
    client: &reqwest::Client,
    access_token: &str,
    userinfo_url_override: Option<&str>,
) -> Option<Value> {
    let default_url = format!("{QODER_OPENAPI_BASE}/api/v1/userinfo");
    let url = userinfo_url_override.unwrap_or(&default_url);
    let resp = client
        .get(url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

// ==================== CURSOR CONNECT-RPC ====================

const WIRE_VARINT: u32 = 0;
const WIRE_FIXED64: u32 = 1;
const WIRE_LEN: u32 = 2;
const WIRE_FIXED32: u32 = 5;

fn sha256_hex(input: &str, salt: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    h.update(salt.as_bytes());
    hex::encode(h.finalize())
}

pub fn generate_cursor_session_id(token: &str) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, token.as_bytes()).to_string()
}

pub fn generate_cursor_checksum(machine_id: &str) -> String {
    let ts = (chrono::Utc::now().timestamp_millis() / 1_000_000) as u64;
    let mut bytes = [
        ((ts >> 40) & 0xFF) as u8,
        ((ts >> 32) & 0xFF) as u8,
        ((ts >> 24) & 0xFF) as u8,
        ((ts >> 16) & 0xFF) as u8,
        ((ts >> 8) & 0xFF) as u8,
        (ts & 0xFF) as u8,
    ];
    let mut t: u8 = 165;
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (*b ^ t).wrapping_add((i & 0xFF) as u8);
        t = *b;
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    format!("{encoded}{machine_id}")
}

pub fn build_cursor_headers(access_token: &str, machine_id: Option<&str>) -> Vec<(String, String)> {
    let clean = access_token
        .split_once("::")
        .map(|(_, rest)| rest)
        .unwrap_or(access_token);
    let eff_mid = machine_id
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| sha256_hex(clean, "machineId"));
    let session_id = generate_cursor_session_id(clean);
    let client_key = sha256_hex(clean, "");
    let checksum = generate_cursor_checksum(&eff_mid);
    let arch = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x64" };
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };

    vec![
        ("authorization".into(), format!("Bearer {clean}")),
        ("connect-accept-encoding".into(), "gzip".into()),
        ("connect-protocol-version".into(), "1".into()),
        ("content-type".into(), "application/connect+proto".into()),
        ("user-agent".into(), "connect-es/1.6.1".into()),
        ("x-amzn-trace-id".into(), format!("Root={}", uuid::Uuid::new_v4())),
        ("x-client-key".into(), client_key),
        ("x-cursor-checksum".into(), checksum),
        ("x-cursor-client-version".into(), "3.1.0".into()),
        ("x-cursor-client-type".into(), "ide".into()),
        ("x-cursor-client-os".into(), os.into()),
        ("x-cursor-client-arch".into(), arch.into()),
        ("x-cursor-client-device-type".into(), "desktop".into()),
        ("x-cursor-config-version".into(), uuid::Uuid::new_v4().to_string()),
        ("x-cursor-timezone".into(), "UTC".into()),
        ("x-ghost-mode".into(), "true".into()),
        ("x-request-id".into(), uuid::Uuid::new_v4().to_string()),
        ("x-session-id".into(), session_id),
    ]
}

fn enc_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    out.push((v & 0x7F) as u8);
}

fn enc_field_varint(out: &mut Vec<u8>, field_num: u32, v: u64) {
    enc_varint(out, ((field_num << 3) | WIRE_VARINT) as u64);
    enc_varint(out, v);
}

fn enc_field_bytes(out: &mut Vec<u8>, field_num: u32, data: &[u8]) {
    enc_varint(out, ((field_num << 3) | WIRE_LEN) as u64);
    enc_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn enc_field_str(out: &mut Vec<u8>, field_num: u32, s: &str) {
    enc_field_bytes(out, field_num, s.as_bytes());
}

fn extract_msg_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn format_cursor_tool_name(name: &str) -> String {
    let base = if name.is_empty() { "tool" } else { name };
    if let Some(rest) = base.strip_prefix("mcp__") {
        if let Some((srv, tool)) = rest.split_once("__") {
            return format!(
                "mcp_{}_{}",
                if srv.is_empty() { "custom" } else { srv },
                if tool.is_empty() { "tool" } else { tool }
            );
        }
        return format!("mcp_custom_{}", if rest.is_empty() { "tool" } else { rest });
    }
    if base.starts_with("mcp_") {
        base.to_string()
    } else {
        format!("mcp_custom_{base}")
    }
}

fn parse_cursor_tool_name(formatted: &str) -> (String, String) {
    let Some(tail) = formatted.strip_prefix("mcp_") else {
        return ("custom".into(), if formatted.is_empty() { "tool".into() } else { formatted.into() });
    };
    if let Some((srv, tool)) = tail.split_once('_') {
        (
            if srv.is_empty() { "custom".into() } else { srv.into() },
            if tool.is_empty() { "tool".into() } else { tool.into() },
        )
    } else {
        ("custom".into(), if tail.is_empty() { "tool".into() } else { tail.into() })
    }
}

fn enc_tool_result(tool_call_id: &str, name: &str, result_content: &str) -> Vec<u8> {
    let formatted = format_cursor_tool_name(name);
    let (server_name, selected_tool) = parse_cursor_tool_name(&formatted);
    let (call_id, model_call_id) = match tool_call_id.split_once("\nmc_") {
        Some((a, b)) => (a, Some(b)),
        None => (tool_call_id, None),
    };

    let mut mcp_res = Vec::new();
    enc_field_str(&mut mcp_res, 1, &selected_tool);
    enc_field_str(&mut mcp_res, 2, result_content);

    let mut cv2_res = Vec::new();
    enc_field_varint(&mut cv2_res, 1, 19);
    enc_field_bytes(&mut cv2_res, 28, &mcp_res);
    enc_field_str(&mut cv2_res, 35, call_id);
    if let Some(mc) = model_call_id {
        enc_field_str(&mut cv2_res, 48, mc);
    }
    enc_field_varint(&mut cv2_res, 49, 1);

    let mut mcp_tool = Vec::new();
    enc_field_str(&mut mcp_tool, 1, &selected_tool);
    enc_field_str(&mut mcp_tool, 3, "{}");
    enc_field_str(&mut mcp_tool, 4, &server_name);
    let mut mcp_params = Vec::new();
    enc_field_bytes(&mut mcp_params, 1, &mcp_tool);

    let mut cv2_call = Vec::new();
    enc_field_varint(&mut cv2_call, 1, 19);
    enc_field_bytes(&mut cv2_call, 27, &mcp_params);
    enc_field_str(&mut cv2_call, 3, call_id);
    enc_field_str(&mut cv2_call, 9, &formatted);
    enc_field_str(&mut cv2_call, 10, "{}");
    enc_field_varint(&mut cv2_call, 48, 1);
    if let Some(mc) = model_call_id {
        enc_field_str(&mut cv2_call, 49, mc);
    }

    let mut tr = Vec::new();
    enc_field_str(&mut tr, 1, call_id);
    enc_field_str(&mut tr, 2, &formatted);
    enc_field_varint(&mut tr, 3, 1);
    if let Some(mc) = model_call_id {
        enc_field_str(&mut tr, 12, mc);
    }
    enc_field_str(&mut tr, 5, "{}");
    enc_field_bytes(&mut tr, 8, &cv2_res);
    enc_field_bytes(&mut tr, 11, &cv2_call);
    tr
}

pub fn wrap_connect_rpc_frame(payload: &[u8], compress: bool) -> Vec<u8> {
    let (flags, data) = if compress {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), flate2::Compression::default());
        let _ = enc.write_all(payload);
        (0x01u8, enc.finish().unwrap_or_else(|_| payload.to_vec()))
    } else {
        (0x00u8, payload.to_vec())
    };
    let len = data.len() as u32;
    let mut frame = Vec::with_capacity(5 + data.len());
    frame.push(flags);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&data);
    frame
}

pub fn generate_cursor_body(model_id: &str, oai_body: &Value) -> Vec<u8> {
    let tools = oai_body
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let has_tools = !tools.is_empty();
    let msgs = oai_body
        .get("messages")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    // Collect system messages into instruction text (field 3)
    let mut system_parts = Vec::new();
    let mut conv_msgs: Vec<(u64, String, Vec<(String, String, String)>)> = Vec::new();
    for m in msgs {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let text = extract_msg_text(m);
        match role {
            "system" | "developer" => {
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "tool" => {
                let cid = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                conv_msgs.push((2, String::new(), vec![(cid.into(), name.into(), text)]));
            }
            "assistant" => conv_msgs.push((2, text, Vec::new())),
            _ => conv_msgs.push((1, text, Vec::new())),
        }
    }
    if conv_msgs.is_empty() {
        conv_msgs.push((1, String::new(), Vec::new()));
    }

    let mut req = Vec::new();
    let mut msg_ids = Vec::new();
    for (idx, (role_num, content, tool_results)) in conv_msgs.iter().enumerate() {
        let mid = uuid::Uuid::new_v4().to_string();
        let is_last = idx + 1 == conv_msgs.len();
        let mut msg_buf = Vec::new();
        enc_field_str(&mut msg_buf, 1, content);
        enc_field_varint(&mut msg_buf, 2, *role_num);
        enc_field_str(&mut msg_buf, 13, &mid);
        for (cid, name, res_content) in tool_results {
            let tr = enc_tool_result(cid, name, res_content);
            enc_field_bytes(&mut msg_buf, 18, &tr);
        }
        enc_field_varint(&mut msg_buf, 29, if has_tools { 1 } else { 0 });
        enc_field_varint(&mut msg_buf, 47, if has_tools { 2 } else { 1 });
        if is_last && has_tools {
            enc_field_bytes(&mut msg_buf, 51, &[1]);
        }
        enc_field_bytes(&mut req, 1, &msg_buf);
        msg_ids.push((mid, *role_num));
    }

    enc_field_varint(&mut req, 2, 1);
    let mut instr = Vec::new();
    if !system_parts.is_empty() {
        enc_field_str(&mut instr, 1, &system_parts.join("\n\n"));
    }
    enc_field_bytes(&mut req, 3, &instr);
    enc_field_varint(&mut req, 4, 1);

    let mut model_msg = Vec::new();
    enc_field_str(&mut model_msg, 1, model_id);
    enc_field_bytes(&mut model_msg, 4, &[]);
    enc_field_bytes(&mut req, 5, &model_msg);
    enc_field_str(&mut req, 8, "");
    enc_field_varint(&mut req, 13, 1);

    let mut unk6 = Vec::new();
    enc_field_bytes(&mut unk6, 1, &[]);
    enc_field_bytes(&mut unk6, 2, &[]);
    let mut settings = Vec::new();
    enc_field_str(&mut settings, 1, r"cursor\aisettings");
    enc_field_bytes(&mut settings, 3, &[]);
    enc_field_bytes(&mut settings, 6, &unk6);
    enc_field_varint(&mut settings, 8, 1);
    enc_field_varint(&mut settings, 9, 1);
    enc_field_bytes(&mut req, 15, &settings);

    enc_field_varint(&mut req, 19, 1);
    enc_field_str(&mut req, 23, &uuid::Uuid::new_v4().to_string());

    let mut meta = Vec::new();
    enc_field_str(&mut meta, 1, "linux");
    enc_field_str(&mut meta, 2, if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" });
    enc_field_str(&mut meta, 3, "v20.0.0");
    enc_field_str(&mut meta, 4, "/");
    enc_field_str(&mut meta, 5, &chrono::Utc::now().to_rfc3339());
    enc_field_bytes(&mut req, 26, &meta);

    enc_field_varint(&mut req, 27, if has_tools { 1 } else { 0 });
    if has_tools {
        enc_field_bytes(&mut req, 29, &[1]);
    }
    for (mid, role_num) in msg_ids {
        let mut m = Vec::new();
        enc_field_str(&mut m, 1, &mid);
        enc_field_varint(&mut m, 3, role_num);
        enc_field_bytes(&mut req, 30, &m);
    }
    for tool in tools {
        let name = tool
            .get("function")
            .and_then(|f| f.get("name"))
            .or_else(|| tool.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let desc = tool
            .get("function")
            .and_then(|f| f.get("description"))
            .or_else(|| tool.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = tool
            .get("function")
            .and_then(|f| f.get("parameters"))
            .or_else(|| tool.get("input_schema"));
        let mut t = Vec::new();
        if !name.is_empty() {
            enc_field_str(&mut t, 1, name);
        }
        if !desc.is_empty() {
            enc_field_str(&mut t, 2, desc);
        }
        if let Some(p) = params {
            if p.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                enc_field_str(&mut t, 3, &p.to_string());
            }
        }
        enc_field_str(&mut t, 4, "custom");
        enc_field_bytes(&mut req, 34, &t);
    }

    let thinking_level = match oai_body.get("reasoning_effort").and_then(|v| v.as_str()) {
        Some("medium") => 1,
        Some("high") => 2,
        _ => 0,
    };
    enc_field_varint(&mut req, 35, 0);
    enc_field_varint(&mut req, 38, 0);
    enc_field_varint(&mut req, 46, if has_tools { 2 } else { 1 });
    enc_field_str(&mut req, 47, "");
    enc_field_varint(&mut req, 48, if has_tools { 0 } else { 1 });
    enc_field_varint(&mut req, 49, thinking_level);
    enc_field_varint(&mut req, 51, 0);
    enc_field_varint(&mut req, 53, 1);
    enc_field_str(&mut req, 54, if has_tools { "Agent" } else { "Ask" });

    let mut outer = Vec::new();
    enc_field_bytes(&mut outer, 1, &req);
    wrap_connect_rpc_frame(&outer, false)
}

fn decode_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut res = 0u64;
    let mut shift = 0u32;
    while pos < buf.len() && shift <= 63 {
        let b = buf[pos];
        pos += 1;
        res |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some((res, pos));
        }
        shift += 7;
    }
    None
}

fn decode_proto_fields(data: &[u8]) -> Vec<(u32, u32, u64, &[u8])> {
    let mut out: Vec<(u32, u32, u64, &[u8])> = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some((tag, p1)) = decode_varint(data, pos) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u32;
        match wire_type {
            WIRE_VARINT => {
                let Some((v, p2)) = decode_varint(data, p1) else {
                    break;
                };
                out.push((field_num, wire_type, v, &[]));
                pos = p2;
            }
            WIRE_LEN => {
                let Some((len, p2)) = decode_varint(data, p1) else {
                    break;
                };
                let end = p2.saturating_add(len as usize).min(data.len());
                out.push((field_num, wire_type, 0, &data[p2..end]));
                pos = end;
            }
            WIRE_FIXED64 => {
                let end = p1.saturating_add(8).min(data.len());
                out.push((field_num, wire_type, 0, &data[p1..end]));
                pos = end;
            }
            WIRE_FIXED32 => {
                let end = p1.saturating_add(4).min(data.len());
                out.push((field_num, wire_type, 0, &data[p1..end]));
                pos = end;
            }
            _ => break,
        }
    }
    out
}

pub enum CursorEvent {
    Text(String),
    Thinking(String),
    ToolCall { id: String, name: String, arguments: String },
    Error(String),
}

fn decompress_cursor_payload(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if flate2::read::GzDecoder::new(payload).read_to_end(&mut out).is_ok() && !out.is_empty() {
        return out;
    }
    out.clear();
    if flate2::read::ZlibDecoder::new(payload).read_to_end(&mut out).is_ok() && !out.is_empty() {
        return out;
    }
    out.clear();
    if flate2::read::DeflateDecoder::new(payload).read_to_end(&mut out).is_ok() && !out.is_empty() {
        return out;
    }
    payload.to_vec()
}

pub fn decode_cursor_frame(flags: u8, payload: &[u8]) -> Vec<CursorEvent> {
    let raw = if (flags & 0x01) != 0 {
        decompress_cursor_payload(payload)
    } else {
        payload.to_vec()
    };

    // Connect-RPC trailer / error frame (flags & 0x02)
    if (flags & 0x02) != 0 {
        if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
            if let Some(err) = val.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Cursor Connect-RPC stream error");
                return vec![CursorEvent::Error(msg.to_string())];
            }
        }
        return Vec::new();
    }

    let mut events = Vec::new();
    for (fnum, wt, _, bytes) in decode_proto_fields(&raw) {
        if wt != WIRE_LEN {
            continue;
        }
        if fnum == 1 {
            // ClientSideToolV2Call
            let mut id = String::new();
            let mut name = String::new();
            let mut args = String::new();
            for (tf, tw, _, tb) in decode_proto_fields(bytes) {
                if tw != WIRE_LEN {
                    continue;
                }
                match tf {
                    3 => {
                        let s = String::from_utf8_lossy(tb);
                        id = s.lines().next().unwrap_or("").to_string();
                    }
                    9 if name.is_empty() => name = String::from_utf8_lossy(tb).to_string(),
                    10 if args.is_empty() => args = String::from_utf8_lossy(tb).to_string(),
                    27 => {
                        for (mf, mw, _, mb) in decode_proto_fields(tb) {
                            if mf == 1 && mw == WIRE_LEN {
                                for (nf, nw, _, nb) in decode_proto_fields(mb) {
                                    if nw != WIRE_LEN {
                                        continue;
                                    }
                                    if nf == 1 {
                                        name = String::from_utf8_lossy(nb).to_string();
                                    } else if nf == 3 {
                                        args = String::from_utf8_lossy(nb).to_string();
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !id.is_empty() && !name.is_empty() {
                events.push(CursorEvent::ToolCall {
                    id,
                    name,
                    arguments: if args.is_empty() { "{}".into() } else { args },
                });
            }
        } else if fnum == 2 {
            // StreamUnifiedChatResponse
            for (rf, rw, _, rb) in decode_proto_fields(bytes) {
                if rw != WIRE_LEN {
                    continue;
                }
                if rf == 1 {
                    let t = String::from_utf8_lossy(rb).to_string();
                    if !t.is_empty() {
                        events.push(CursorEvent::Text(t));
                    }
                } else if rf == 25 {
                    for (hf, hw, _, hb) in decode_proto_fields(rb) {
                        if hf == 1 && hw == WIRE_LEN {
                            let th = String::from_utf8_lossy(hb).to_string();
                            if !th.is_empty() {
                                events.push(CursorEvent::Thinking(th));
                            }
                        }
                    }
                }
            }
        }
    }
    events
}

pub fn drain_connect_rpc_frames(buf: &mut Vec<u8>) -> Vec<CursorEvent> {
    let mut events = Vec::new();
    while buf.len() >= 5 {
        let flags = buf[0];
        let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
        if buf.len() < 5 + len {
            break;
        }
        let payload = buf[5..5 + len].to_vec();
        buf.drain(..5 + len);
        events.extend(decode_cursor_frame(flags, &payload));
    }
    events
}

pub fn cursor_connect_rpc_to_openai_sse<S, E>(
    stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let created = chrono::Utc::now().timestamp();
    futures_util::stream::unfold(
        (Box::pin(stream), Vec::<u8>::new(), false, model, id, created, 0usize),
        |(mut s, mut buf, done, model, id, created, mut tc_idx)| async move {
            if done {
                return None;
            }
            loop {
                match s.next().await {
                    Some(Ok(chunk)) => {
                        buf.extend_from_slice(&chunk);
                        let events = drain_connect_rpc_frames(&mut buf);
                        if events.is_empty() {
                            continue;
                        }
                        let mut out = String::new();
                        for ev in events {
                            let val = match ev {
                                CursorEvent::Text(text) => json!({
                                    "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                                    "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": Value::Null }]
                                }),
                                CursorEvent::Thinking(th) => json!({
                                    "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                                    "choices": [{ "index": 0, "delta": { "reasoning_content": th }, "finish_reason": Value::Null }]
                                }),
                                CursorEvent::ToolCall { id: tid, name, arguments } => {
                                    let idx = tc_idx;
                                    tc_idx += 1;
                                    json!({
                                        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                                        "choices": [{ "index": 0, "delta": { "tool_calls": [{ "index": idx, "id": tid, "type": "function", "function": { "name": name, "arguments": arguments } }] }, "finish_reason": Value::Null }]
                                    })
                                }
                                CursorEvent::Error(msg) => json!({
                                    "error": { "message": crate::safety::redact_secrets(&msg), "type": "upstream_error" }
                                }),
                            };
                            out.push_str(&format!("data: {val}\n\n"));
                        }
                        return Some((Ok(Bytes::from(out)), (s, buf, false, model, id, created, tc_idx)));
                    }
                    Some(Err(e)) => {
                        let msg = crate::safety::redact_secrets(&e.to_string());
                        let out = format!("data: {}\n\ndata: [DONE]\n\n", json!({ "error": { "message": msg } }));
                        return Some((Ok(Bytes::from(out)), (s, buf, true, model, id, created, tc_idx)));
                    }
                    None => {
                        let out = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({
                                "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                                "choices": [{ "index": 0, "delta": {}, "finish_reason": if tc_idx > 0 { "tool_calls" } else { "stop" } }]
                            })
                        );
                        return Some((Ok(Bytes::from(out)), (s, buf, true, model, id, created, tc_idx)));
                    }
                }
            }
        },
    )
}

pub fn cursor_connect_rpc_to_openai_json(raw: &[u8], model: &str) -> Value {
    let mut buf = raw.to_vec();
    let events = drain_connect_rpc_frames(&mut buf);
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    let mut err_msg = None;
    for ev in events {
        match ev {
            CursorEvent::Text(t) => text.push_str(&t),
            CursorEvent::Thinking(th) => thinking.push_str(&th),
            CursorEvent::ToolCall { id, name, arguments } => {
                tool_calls.push(json!({
                    "id": id, "type": "function",
                    "function": { "name": name, "arguments": arguments }
                }));
            }
            CursorEvent::Error(e) => err_msg = Some(e),
        }
    }
    if let Some(e) = err_msg {
        return json!({ "error": { "message": crate::safety::redact_secrets(&e), "type": "upstream_error" } });
    }
    let mut message = json!({ "role": "assistant", "content": text });
    if !thinking.is_empty() {
        message["reasoning_content"] = Value::String(thinking);
    }
    let finish = if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
        "tool_calls"
    } else {
        "stop"
    };
    json!({
        "id": format!("chatcmpl-{}", uuid::Uuid::new_v4()),
        "object": "chat.completion",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_qoder_cosy_headers_with_real_pubkey_and_md5() {
        let body = br#"{"hello":"world"}"#;
        let creds = QoderCreds {
            user_id: "u-123",
            auth_token: "dt-secret-token",
            name: "Tester",
            email: "tester@example.com",
            machine_id: Some("mid-fixed"),
        };
        let headers = build_cosy_headers(body, QODER_CHAT_URL_ENCODED, &creds).unwrap();
        assert_eq!(headers.len(), 19);
        let get_h = |k: &str| headers.iter().find(|(hk, _)| hk == k).map(|(_, v)| v.as_str()).unwrap();
        assert!(get_h("Authorization").starts_with("Bearer COSY."));
        assert_eq!(get_h("Cosy-User"), "u-123");
        assert_eq!(get_h("Cosy-Machineid"), "mid-fixed");
        assert_eq!(get_h("Cosy-Bodyhash"), md5_hex(body));
        assert_eq!(get_h("Cosy-Bodylength"), body.len().to_string());
        assert_eq!(get_h("Cosy-Sigpath"), QODER_CHAT_SIG_PATH);
        let auth_parts: Vec<&str> = get_h("Authorization").trim_start_matches("Bearer COSY.").split('.').collect();
        assert_eq!(auth_parts.len(), 2);
        let expected_input = format!(
            "{}\n{}\n{}\n{}\n{}",
            auth_parts[0],
            get_h("Cosy-Key"),
            get_h("Cosy-Date"),
            String::from_utf8_lossy(body),
            QODER_CHAT_SIG_PATH
        );
        assert_eq!(auth_parts[1], md5_hex(expected_input.as_bytes()));
    }

    #[test]
    fn test_qoder_device_flow_and_body_builder() {
        let (login_url, nonce, verifier, challenge) = qoder_initiate_device_flow();
        assert!(login_url.starts_with(QODER_LOGIN_URL));
        assert!(login_url.contains(&format!("nonce={nonce}")));
        assert!(login_url.contains("challenge_method=S256"));
        assert!(!verifier.is_empty() && !challenge.is_empty());

        let payload = build_qoder_chat_payload(
            "auto",
            &json!({ "messages": [{ "role": "system", "content": "sys" }, { "role": "user", "content": "hi" }] }),
            None,
        );
        assert_eq!(payload["model"], "auto");
        assert_eq!(payload["system"], "sys");
    }

    #[test]
    fn test_cursor_checksum_and_protobuf_request() {
        let hdrs = build_cursor_headers("prefix::real-tok", Some("mid-abc"));
        let get_h = |k: &str| hdrs.iter().find(|(hk, _)| hk == k).map(|(_, v)| v.as_str()).unwrap();
        assert_eq!(get_h("authorization"), "Bearer real-tok");
        assert_eq!(get_h("content-type"), "application/connect+proto");
        assert!(get_h("x-cursor-checksum").ends_with("mid-abc"));
        assert_eq!(get_h("x-session-id"), generate_cursor_session_id("real-tok"));

        let body = generate_cursor_body(
            "claude-4-sonnet",
            &json!({ "messages": [{ "role": "user", "content": "hello cursor" }] }),
        );
        assert_eq!(body[0], 0x00);
        let frame_len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        assert_eq!(body.len(), 5 + frame_len);
    }

    #[test]
    fn test_cursor_connect_rpc_chunk_boundary_gzip_decode() {
        let mut resp_inner = Vec::new();
        enc_field_str(&mut resp_inner, 1, "Hi ");
        let mut th = Vec::new();
        enc_field_str(&mut th, 1, "thinking...");
        enc_field_bytes(&mut resp_inner, 25, &th);
        let mut f1 = Vec::new();
        enc_field_bytes(&mut f1, 2, &resp_inner);
        let frame1 = wrap_connect_rpc_frame(&f1, true);

        let mut tc = Vec::new();
        enc_field_str(&mut tc, 3, "call_1\nmc_99");
        enc_field_str(&mut tc, 9, "mcp_custom_read_file");
        enc_field_str(&mut tc, 10, r#"{"path":"a.rs"}"#);
        let mut f2 = Vec::new();
        enc_field_bytes(&mut f2, 1, &tc);
        let frame2 = wrap_connect_rpc_frame(&f2, false);

        let mut combined = Vec::new();
        combined.extend_from_slice(&frame1);
        combined.extend_from_slice(&frame2);

        let mut buf = combined[..4].to_vec();
        assert!(drain_connect_rpc_frames(&mut buf).is_empty());
        buf.extend_from_slice(&combined[4..]);
        let evs = drain_connect_rpc_frames(&mut buf);
        assert_eq!(evs.len(), 3);
        let json_out = cursor_connect_rpc_to_openai_json(&combined, "claude-4-sonnet");
        assert_eq!(json_out["choices"][0]["message"]["content"], "Hi ");
        assert_eq!(json_out["choices"][0]["message"]["reasoning_content"], "thinking...");
        assert_eq!(json_out["choices"][0]["message"]["tool_calls"][0]["id"], "call_1");
        assert_eq!(json_out["choices"][0]["finish_reason"], "tool_calls");
    }
}
