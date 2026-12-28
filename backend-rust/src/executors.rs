use crate::translator::{
    gemini_req_to_openai, hmac_sha256_hex, openai_req_to_anthropic, openai_req_to_gemini,
    openai_req_to_responses,
};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    OpenAi,
    Anthropic,
    Gemini,
    GeminiCliEnvelope,
    Responses,
    CommandCodeNdjson,
    QoderEnvelope,
    KiroEventStream,
    GrokNdjson,
    PerplexitySse,
    CursorConnectRpc,
}

#[derive(Debug, Clone)]
pub struct PreparedUpstreamRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    pub raw_body: Option<Vec<u8>>,
    pub wire_format: WireFormat,
}

#[derive(Debug, Clone)]
pub struct ParsedUpstreamError {
    pub message: String,
    pub retry_after: Option<String>,
}

const OPENCODE_GO_CLAUDE_MODELS: &[&str] = &["minimax-m2.5", "minimax-m2.7"];
const NODE_FALLBACK_PROVIDERS: &[&str] = &[];

pub fn requires_node_fallback(provider_id: &str) -> bool {
    NODE_FALLBACK_PROVIDERS.contains(&provider_id)
}

fn is_vertex_sa_json(api_key: Option<&str>) -> bool {
    api_key
        .map(|k| k.trim_start().starts_with('{'))
        .unwrap_or(false)
}

pub fn prepare_request(
    provider_id: &str,
    model_id: &str,
    base_url: &str,
    auth_header: &str,
    api_key: Option<&str>,
    provider_specific_data: Option<&Value>,
    project_id: Option<&str>,
    oai_body: &Value,
    stream: bool,
    endpoint_suffix: &str,
) -> Result<PreparedUpstreamRequest, String> {
    if endpoint_suffix != "/chat/completions" {
        return Ok(prepare_openai_generic(
            base_url,
            auth_header,
            api_key,
            oai_body,
            stream,
            endpoint_suffix,
        ));
    }

    // If a custom base URL override was explicitly provided (e.g., local test mock), honor it
    // instead of forcing Node fallback for proprietary providers during testing.
    let has_custom_override = provider_specific_data
        .and_then(|p| p.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    // Vertex SA JSON is exchanged natively via RS256 JWT in proxy.rs before calling prepare_request.
    // Raw API key paths also work directly here.
    if requires_node_fallback(provider_id) && !has_custom_override {
        return Err(format!(
            "Provider '{provider_id}' requires proprietary signing/protobuf not yet available in standalone Rust (missing offline RSA/AES/protobuf crates)."
        ));
    }

    let req = match provider_id {
        "vertex" => prepare_vertex(model_id, base_url, api_key, oai_body, stream, has_custom_override),
        "vertex-partner" => prepare_vertex_partner(base_url, api_key, provider_specific_data, project_id, oai_body, stream, has_custom_override)?,
        "qoder" => prepare_qoder(model_id, base_url, api_key, provider_specific_data, oai_body, stream, has_custom_override)?,
        "cursor" => prepare_cursor(model_id, base_url, api_key, provider_specific_data, oai_body, has_custom_override),
        "kiro" => prepare_kiro(model_id, base_url, api_key, provider_specific_data, oai_body, stream, has_custom_override),
        "grok-web" => prepare_grok_web(model_id, base_url, api_key, oai_body, has_custom_override)?,
        "perplexity-web" => prepare_perplexity_web(model_id, base_url, api_key, oai_body, has_custom_override)?,
        "antigravity" => prepare_antigravity(model_id, base_url, api_key, project_id, oai_body, stream, has_custom_override),
        "azure" => prepare_azure(model_id, base_url, api_key, provider_specific_data, oai_body, stream),
        "commandcode" => prepare_commandcode(base_url, api_key, oai_body, stream),
        "gemini-cli" => prepare_gemini_cli(model_id, base_url, api_key, project_id, oai_body, stream),
        "opencode-go" => prepare_opencode_go(model_id, api_key, oai_body, stream),
        "xiaomi-tokenplan" => prepare_xiaomi_tokenplan(model_id, base_url, api_key, oai_body, stream),
        "qwen" => prepare_qwen(api_key, provider_specific_data, oai_body, stream),
        "iflow" => prepare_iflow(base_url, api_key, oai_body, stream),
        "github" => prepare_github(base_url, api_key, provider_specific_data, oai_body, stream),
        "codex" => prepare_codex(base_url, api_key, provider_specific_data, oai_body, stream),
        "anthropic" | "claude" => prepare_anthropic(base_url, api_key, oai_body, stream),
        "gemini" | "google" => prepare_gemini(model_id, base_url, api_key, oai_body, stream),
        "ollama-local" => prepare_ollama_local(base_url, api_key, oai_body, stream),
        _ if auth_header.eq_ignore_ascii_case("x-api-key")
            && base_url.trim_end_matches('/').ends_with("/messages") =>
        {
            prepare_anthropic(base_url, api_key, oai_body, stream)
        }
        _ => prepare_openai_generic(base_url, auth_header, api_key, oai_body, stream, endpoint_suffix),
    };

    Ok(req)
}

fn strip_known_tail(base_url: &str) -> &str {
    let trimmed = base_url.trim().trim_end_matches('/');
    for tail in [
        "/chat/completions",
        "/messages",
        "/responses",
        "/embeddings",
        "/images/generations",
        "/audio/speech",
        "/audio/transcriptions",
    ] {
        if let Some(root) = trimmed.strip_suffix(tail) {
            return root;
        }
    }
    trimmed
}

fn prepare_openai_generic(
    base_url: &str,
    auth_header: &str,
    api_key: Option<&str>,
    body: &Value,
    stream: bool,
    suffix: &str,
) -> PreparedUpstreamRequest {
    let url = format!("{}{}", strip_known_tail(base_url), suffix);
    let mut headers = vec![("content-type".into(), "application/json".into())];
    if let Some(key) = api_key {
        if auth_header.eq_ignore_ascii_case("x-api-key") {
            headers.push(("x-api-key".into(), key.to_string()));
        } else {
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body: body.clone(),
        wire_format: WireFormat::OpenAi,
        raw_body: None,
    }
}

fn prepare_anthropic(
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let root = strip_known_tail(base_url);
    let url = format!("{root}/messages");
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("anthropic-version".into(), "2023-06-01".into()),
    ];
    if let Some(key) = api_key {
        headers.push(("x-api-key".into(), key.to_string()));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body: openai_req_to_anthropic(oai_body),
        wire_format: WireFormat::Anthropic,
        raw_body: None,
    }
}

fn prepare_gemini(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let root = strip_known_tail(base_url);
    let action = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let url = format!("{root}/{model_id}:{action}");
    let mut headers = vec![("content-type".into(), "application/json".into())];
    if let Some(key) = api_key {
        headers.push(("x-goog-api-key".into(), key.to_string()));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body: openai_req_to_gemini(oai_body),
        wire_format: WireFormat::Gemini,
        raw_body: None,
    }
}

fn prepare_gemini_cli(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    project_id: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let root = strip_known_tail(base_url);
    let action = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let url = format!("{root}:{action}");
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("x-goog-api-client".into(), "gl-node/22.17.0".into()),
        ("user-agent".into(), format!("GeminiCLI/0.1.5/{model_id} (linux; x64)")),
        (
            "accept".into(),
            if stream { "text/event-stream" } else { "application/json" }.into(),
        ),
    ];
    if let Some(key) = api_key {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    let inner = openai_req_to_gemini(oai_body);
    let envelope = json!({
        "project": project_id,
        "model": model_id,
        "request": inner,
    });
    PreparedUpstreamRequest {
        url,
        headers,
        body: envelope,
        wire_format: WireFormat::GeminiCliEnvelope,
        raw_body: None,
    }
}

fn prepare_azure(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let endpoint = psd
        .and_then(|p| p.get("azureEndpoint"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(base_url)
        .trim_end_matches('/');
    let api_version = psd
        .and_then(|p| p.get("apiVersion"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("2024-10-01-preview");
    let deployment = psd
        .and_then(|p| p.get("deployment"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(model_id);
    let url = format!("{endpoint}/openai/deployments/{deployment}/chat/completions?api-version={api_version}");

    let mut headers = vec![("content-type".into(), "application/json".into())];
    if let Some(key) = api_key {
        headers.push(("api-key".into(), key.to_string()));
    }
    if let Some(org) = psd.and_then(|p| p.get("organization")).and_then(|v| v.as_str()) {
        if !org.is_empty() {
            headers.push(("openai-organization".into(), org.to_string()));
        }
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body: oai_body.clone(),
        wire_format: WireFormat::OpenAi,
        raw_body: None,
    }
}

fn prepare_commandcode(
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("x-session-id".into(), uuid::Uuid::new_v4().to_string()),
    ];
    if let Some(key) = api_key {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url: base_url.trim_end_matches('/').to_string(),
        headers,
        body: oai_body.clone(),
        wire_format: WireFormat::CommandCodeNdjson,
        raw_body: None,
    }
}

fn prepare_opencode_go(
    model_id: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let is_claude = OPENCODE_GO_CLAUDE_MODELS.contains(&model_id);
    let url = if is_claude {
        "https://opencode.ai/zen/go/v1/messages"
    } else {
        "https://opencode.ai/zen/go/v1/chat/completions"
    }
    .to_string();

    let mut headers = vec![("content-type".into(), "application/json".into())];
    if is_claude {
        if let Some(key) = api_key {
            headers.push(("x-api-key".into(), key.to_string()));
        }
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    } else if let Some(key) = api_key {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    let body = if is_claude {
        openai_req_to_anthropic(oai_body)
    } else {
        oai_body.clone()
    };
    PreparedUpstreamRequest {
        url,
        headers,
        body,
        wire_format: if is_claude {
            WireFormat::Anthropic
        } else {
            WireFormat::OpenAi
        },
        raw_body: None,
    }
}

fn prepare_xiaomi_tokenplan(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let is_claude = model_id.to_ascii_lowercase().contains("claude");
    if is_claude {
        let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
        prepare_anthropic(&format!("{root}/anthropic/v1"), api_key, oai_body, stream)
    } else {
        prepare_openai_generic(base_url, "authorization", api_key, oai_body, stream, "/chat/completions")
    }
}

fn prepare_qwen(
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let host = psd
        .and_then(|p| p.get("resourceUrl"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("portal.qwen.ai");
    let url = format!("https://{host}/v1/chat/completions");

    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), "QwenCode/0.12.3 (linux; x64)".into()),
        ("x-dashscope-authtype".into(), "qwen-oauth".into()),
        ("x-dashscope-cachecontrol".into(), "enable".into()),
        ("x-dashscope-useragent".into(), "QwenCode/0.12.3 (linux; x64)".into()),
        ("x-stainless-os".into(), "Linux".into()),
        ("x-stainless-arch".into(), "x64".into()),
        ("x-stainless-lang".into(), "js".into()),
        ("x-stainless-runtime".into(), "node".into()),
        ("x-stainless-package-version".into(), "5.11.0".into()),
        ("accept".into(), if stream { "text/event-stream" } else { "application/json" }.into()),
    ];
    if let Some(key) = api_key {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }

    let mut body = oai_body.clone();
    if let Some(map) = body.as_object_mut() {
        let thinking_active = map
            .get("thinking")
            .map(|t| t.as_bool() == Some(true) || t.get("type").and_then(|v| v.as_str()) == Some("enabled"))
            .unwrap_or(false)
            || map.get("enable_thinking").and_then(|v| v.as_bool()).unwrap_or(false);
        if thinking_active {
            let incompatible = map
                .get("tool_choice")
                .map(|tc| tc.as_str() == Some("required") || tc.is_object())
                .unwrap_or(false);
            if incompatible {
                map.insert("tool_choice".into(), json!("auto"));
            }
        }
        if stream && !map.contains_key("stream_options") && !thinking_active {
            map.insert("stream_options".into(), json!({ "include_usage": true }));
        }
        let default_sys = json!({
            "role": "system",
            "content": [{ "type": "text", "text": "", "cache_control": { "type": "ephemeral" } }]
        });
        let mut msgs = vec![default_sys];
        if let Some(existing) = map.get("messages").and_then(|v| v.as_array()) {
            msgs.extend(existing.iter().cloned());
        }
        map.insert("messages".into(), Value::Array(msgs));
    }

    PreparedUpstreamRequest {
        url,
        headers,
        body,
        wire_format: WireFormat::OpenAi,
        raw_body: None,
    }
}

fn prepare_iflow(
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let session_id = format!("session-{}", uuid::Uuid::new_v4());
    let timestamp = chrono::Utc::now().timestamp_millis();
    let user_agent = "iFlow-Cli";
    let key = api_key.unwrap_or("");
    let sig_payload = format!("{user_agent}:{session_id}:{timestamp}");
    let signature = if key.is_empty() {
        String::new()
    } else {
        hmac_sha256_hex(key.as_bytes(), sig_payload.as_bytes())
    };

    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), user_agent.into()),
        ("session-id".into(), session_id),
        ("x-iflow-timestamp".into(), timestamp.to_string()),
        ("x-iflow-signature".into(), signature),
    ];
    if !key.is_empty() {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }

    let mut body = oai_body.clone();
    if stream {
        if let Some(map) = body.as_object_mut() {
            if map.contains_key("messages") && !map.contains_key("stream_options") {
                map.insert("stream_options".into(), json!({ "include_usage": true }));
            }
        }
    }

    PreparedUpstreamRequest {
        url: base_url.trim_end_matches('/').to_string(),
        headers,
        body,
        wire_format: WireFormat::OpenAi,
        raw_body: None,
    }
}

fn prepare_github(
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let token = psd
        .and_then(|p| p.get("copilotToken"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or(api_key);
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("editor-version".into(), "vscode/1.96.0".into()),
        ("editor-plugin-version".into(), "copilot-chat/0.23.0".into()),
        ("copilot-integration-id".into(), "vscode-chat".into()),
        ("openai-intent".into(), "conversation-panel".into()),
    ];
    if let Some(t) = token {
        headers.push(("authorization".into(), format!("Bearer {t}")));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url: format!("{}/chat/completions", strip_known_tail(base_url)),
        headers,
        body: oai_body.clone(),
        wire_format: WireFormat::OpenAi,
        raw_body: None,
    }
}

fn prepare_codex(
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let url = format!("{}/responses", strip_known_tail(base_url));
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("session_id".into(), uuid::Uuid::new_v4().to_string()),
        ("originator".into(), "codex_cli_rs".into()),
    ];
    if let Some(acct) = psd.and_then(|p| p.get("accountId")).and_then(|v| v.as_str()) {
        if !acct.is_empty() {
            headers.push(("chatgpt-account-id".into(), acct.to_string()));
        }
    }
    if let Some(key) = api_key {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body: openai_req_to_responses(oai_body),
        wire_format: WireFormat::Responses,
        raw_body: None,
    }
}

fn prepare_ollama_local(
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    prepare_openai_generic(base_url, "authorization", api_key, oai_body, stream, "/chat/completions")
}

/// Vertex AI raw-API-key path (Gemini global publishers endpoint).
/// Service Account JSON keys are routed to Node fallback in `prepare_request`.
fn prepare_vertex(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
    has_custom_override: bool,
) -> PreparedUpstreamRequest {
    let action = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let mut url = if has_custom_override {
        format!("{}/{model_id}:{action}", strip_known_tail(base_url))
    } else {
        format!("https://aiplatform.googleapis.com/v1/publishers/google/models/{model_id}:{action}")
    };
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("key=");
        url.push_str(key);
    }
    let mut headers = vec![("content-type".into(), "application/json".into())];
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body: openai_req_to_gemini(oai_body),
        wire_format: WireFormat::Gemini,
        raw_body: None,
    }
}

/// Vertex AI partner models (OpenAI-compatible global endpoint) using raw API key + projectId.
fn prepare_vertex_partner(
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    project_id: Option<&str>,
    oai_body: &Value,
    stream: bool,
    has_custom_override: bool,
) -> Result<PreparedUpstreamRequest, String> {
    let mut url = if has_custom_override {
        format!("{}/chat/completions", strip_known_tail(base_url))
    } else {
        let proj = psd
            .and_then(|p| p.get("projectId"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| project_id.filter(|s| !s.trim().is_empty()))
            .ok_or_else(|| {
                "Vertex partner models require projectId in providerSpecificData or Service Account JSON.".to_string()
            })?;
        format!(
            "https://aiplatform.googleapis.com/v1/projects/{proj}/locations/global/endpoints/openapi/chat/completions"
        )
    };
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("key=");
        url.push_str(key);
    }
    let mut headers = vec![("content-type".into(), "application/json".into())];
    if stream {
        headers.push(("accept".into(), "text/event-stream".into()));
    }
    Ok(PreparedUpstreamRequest {
        url,
        headers,
        body: oai_body.clone(),
        wire_format: WireFormat::OpenAi,
        raw_body: None,
    })
}

/// Qoder — uses native COSY (RSA+AES+MD5) signing + WAF encoding whenever userId + token
/// are available (both live and mock baseUrl); falls back to plain envelope on PAT/mock-only overrides.
fn prepare_qoder(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    stream: bool,
    has_custom_override: bool,
) -> Result<PreparedUpstreamRequest, String> {
    let url = if has_custom_override {
        format!("{}/chat/completions", strip_known_tail(base_url))
    } else {
        crate::qoder_and_cursor::QODER_CHAT_URL_ENCODED.to_string()
    };
    let user_id = psd
        .and_then(|p| p.get("userId").or_else(|| p.get("uid")))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let token = api_key.unwrap_or("").trim();

    if !user_id.is_empty() && !token.is_empty() {
        let name = psd.and_then(|p| p.get("name")).and_then(|v| v.as_str()).unwrap_or("");
        let email = psd.and_then(|p| p.get("email")).and_then(|v| v.as_str()).unwrap_or("");
        let machine_id = psd.and_then(|p| p.get("machineId")).and_then(|v| v.as_str());
        let model_cfg = psd.and_then(|p| p.get("_qoderModelConfig"));
        let creds = crate::qoder_and_cursor::QoderCreds {
            user_id,
            auth_token: token,
            name,
            email,
            machine_id,
        };
        let (headers, raw_bytes) =
            crate::qoder_and_cursor::prepare_qoder_signed_raw(model_id, &url, &creds, oai_body, model_cfg)?;
        return Ok(PreparedUpstreamRequest {
            url,
            headers,
            body: json!({}),
            raw_body: Some(raw_bytes),
            wire_format: WireFormat::QoderEnvelope,
        });
    }

    if !has_custom_override {
        return Err("Qoder live COSY signing requires userId in providerSpecificData and accessToken/apiKey.".into());
    }

    let mut body = oai_body.clone();
    if let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) {
        let (norm, sys) = crate::translator::normalize_qoder_messages(msgs);
        body["messages"] = Value::Array(norm);
        if !sys.is_empty() {
            body["system"] = Value::String(sys);
        }
    }
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), if stream { "text/event-stream" } else { "application/json" }.into()),
        ("accept-encoding".into(), "identity".into()),
    ];
    if !token.is_empty() {
        headers.push(("authorization".into(), format!("Bearer {token}")));
    }
    Ok(PreparedUpstreamRequest {
        url,
        headers,
        body,
        raw_body: None,
        wire_format: WireFormat::QoderEnvelope,
    })
}

/// Cursor — native Connect-RPC protobuf wire request + Jyh cipher checksum headers.
fn prepare_cursor(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    has_custom_override: bool,
) -> PreparedUpstreamRequest {
    let url = if has_custom_override {
        format!("{}/chat/completions", strip_known_tail(base_url))
    } else {
        "https://api2.cursor.sh/aiserver.v1.ChatService/StreamUnifiedChatWithTools".to_string()
    };
    let machine_id = psd.and_then(|p| p.get("machineId")).and_then(|v| v.as_str());
    let headers = crate::qoder_and_cursor::build_cursor_headers(api_key.unwrap_or(""), machine_id);
    let raw_bytes = crate::qoder_and_cursor::generate_cursor_body(model_id, oai_body);
    PreparedUpstreamRequest {
        url,
        headers,
        body: json!({}),
        raw_body: Some(raw_bytes),
        wire_format: WireFormat::CursorConnectRpc,
    }
}

/// Kiro (AWS CodeWhisperer) — builds full `conversationState` request payload and decodes
/// AWS EventStream binary responses into OpenAI SSE/JSON natively in Rust.
fn prepare_kiro(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    psd: Option<&Value>,
    oai_body: &Value,
    stream: bool,
    has_custom_override: bool,
) -> PreparedUpstreamRequest {
    let url = if has_custom_override {
        format!("{}/chat/completions", strip_known_tail(base_url))
    } else {
        "https://codewhisperer.us-east-1.amazonaws.com/generateAssistantResponse".to_string()
    };
    let profile_arn = psd.and_then(|p| p.get("profileArn")).and_then(|v| v.as_str());
    let payload = crate::provider_translators::openai_req_to_kiro(model_id, oai_body, profile_arn);
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "application/vnd.amazon.eventstream".into()),
        ("x-amz-target".into(), "AmazonCodeWhispererStreamingService.GenerateAssistantResponse".into()),
        ("user-agent".into(), "AWS-SDK-JS/3.0.0 kiro-ide/1.0.0".into()),
        ("x-amz-user-agent".into(), "aws-sdk-js/3.0.0 kiro-ide/1.0.0".into()),
        ("amz-sdk-request".into(), "attempt=1; max=3".into()),
        ("amz-sdk-invocation-id".into(), uuid::Uuid::new_v4().to_string()),
    ];
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    let _ = stream;
    PreparedUpstreamRequest {
        url,
        headers,
        body: payload,
        wire_format: WireFormat::KiroEventStream,
        raw_body: None,
    }
}

fn prepare_grok_web(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    has_custom_override: bool,
) -> Result<PreparedUpstreamRequest, String> {
    let (headers, body, _) = crate::provider_translators::grok_build_request(model_id, oai_body, api_key)?;
    let url = if has_custom_override {
        strip_known_tail(base_url).to_string()
    } else {
        "https://grok.com/rest/app-chat/conversations/new".to_string()
    };
    Ok(PreparedUpstreamRequest {
        url,
        headers,
        body,
        wire_format: WireFormat::GrokNdjson,
        raw_body: None,
    })
}

fn prepare_perplexity_web(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    has_custom_override: bool,
) -> Result<PreparedUpstreamRequest, String> {
    let (headers, body, _, _) = crate::provider_translators::pplx_build_request(model_id, oai_body, api_key, None)?;
    let url = if has_custom_override {
        strip_known_tail(base_url).to_string()
    } else {
        "https://www.perplexity.ai/rest/sse/perplexity_ask".to_string()
    };
    Ok(PreparedUpstreamRequest {
        url,
        headers,
        body,
        wire_format: WireFormat::PerplexitySse,
        raw_body: None,
    })
}

fn prepare_antigravity(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    project_id: Option<&str>,
    oai_body: &Value,
    stream: bool,
    has_custom_override: bool,
) -> PreparedUpstreamRequest {
    let action = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let root = if has_custom_override {
        strip_known_tail(base_url)
    } else {
        "https://cloudcode-pa.googleapis.com"
    };
    let url = format!("{root}/v1internal:{action}");
    let body = crate::provider_translators::antigravity_transform_request(
        model_id,
        oai_body,
        project_id,
        project_id.unwrap_or("ultraroute"),
    );
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), "antigravity/1.107.0 linux/x64".into()),
        ("x-goog-api-client".into(), "gl-node/22.17.0".into()),
        ("accept".into(), if stream { "text/event-stream" } else { "application/json" }.into()),
    ];
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        headers.push(("authorization".into(), format!("Bearer {key}")));
    }
    PreparedUpstreamRequest {
        url,
        headers,
        body,
        wire_format: WireFormat::GeminiCliEnvelope,
        raw_body: None,
    }
}

pub fn is_vertex_sa_credential(provider_id: &str, api_key: Option<&str>) -> bool {
    (provider_id == "vertex" || provider_id == "vertex-partner") && is_vertex_sa_json(api_key)
}

/// Extract structured message & Google RetryInfo.retryDelay from upstream error payloads.
pub fn parse_upstream_error(status: u16, body_text: &str) -> ParsedUpstreamError {
    let mut retry_after = None;
    let mut message = body_text.chars().take(500).collect::<String>();

    if let Ok(parsed) = serde_json::from_str::<Value>(body_text) {
        if let Some(m) = parsed
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|v| v.as_str())
        {
            message = m.to_string();
        } else if let Some(m) = parsed.get("message").and_then(|v| v.as_str()) {
            message = m.to_string();
        }
        if status == 429 {
            if let Some(details) = parsed
                .get("error")
                .and_then(|e| e.get("details"))
                .and_then(|v| v.as_array())
            {
                for d in details {
                    if d.get("@type").and_then(|v| v.as_str())
                        == Some("type.googleapis.com/google.rpc.RetryInfo")
                    {
                        if let Some(rd) = d.get("retryDelay").and_then(|v| v.as_str()) {
                            retry_after = Some(rd.to_string());
                            break;
                        }
                    }
                }
            }
        }
    }

    // Keep reference to gemini_req_to_openai unused warning clean inside translator tests
    let _ = gemini_req_to_openai;

    ParsedUpstreamError {
        message: crate::safety::redact_secrets(&message),
        retry_after,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_azure_executor_url_and_header() {
        let psd = json!({
            "azureEndpoint": "https://my-res.openai.azure.com/",
            "apiVersion": "2024-12-01",
            "deployment": "gpt4o-prod",
            "organization": "org_123"
        });
        let req = prepare_request(
            "azure",
            "gpt-4o",
            "https://api.openai.com",
            "authorization",
            Some("az-secret"),
            Some(&psd),
            None,
            &json!({ "model": "gpt-4o", "messages": [] }),
            true,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(
            req.url,
            "https://my-res.openai.azure.com/openai/deployments/gpt4o-prod/chat/completions?api-version=2024-12-01"
        );
        assert!(req.headers.iter().any(|(k, v)| k == "api-key" && v == "az-secret"));
        assert!(req.headers.iter().any(|(k, v)| k == "openai-organization" && v == "org_123"));
    }

    #[test]
    fn test_iflow_hmac_signature_header() {
        let req = prepare_request(
            "iflow",
            "qwen-max",
            "https://apis.iflow.cn/v1/chat/completions",
            "authorization",
            Some("sk-iflow-test"),
            None,
            None,
            &json!({ "model": "qwen-max", "messages": [{ "role": "user", "content": "hi" }] }),
            true,
            "/chat/completions",
        )
        .unwrap();
        assert!(req.headers.iter().any(|(k, v)| k == "x-iflow-signature" && v.len() == 64));
        assert_eq!(req.body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn test_gemini_cli_envelope_and_retry_info() {
        let req = prepare_request(
            "gemini-cli",
            "gemini-2.5-pro",
            "https://cloudcode-pa.googleapis.com/v1internal",
            "authorization",
            Some("ya29.tok"),
            None,
            Some("my-gcp-proj"),
            &json!({ "model": "gemini-2.5-pro", "messages": [{ "role": "user", "content": "hi" }] }),
            true,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(req.wire_format, WireFormat::GeminiCliEnvelope);
        assert!(req.url.ends_with(":streamGenerateContent?alt=sse"));
        assert_eq!(req.body["project"], "my-gcp-proj");
        assert_eq!(req.body["request"]["contents"][0]["parts"][0]["text"], "hi");

        let parsed = parse_upstream_error(
            429,
            r#"{"error":{"message":"Quota exceeded","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"12s"}]}}"#,
        );
        assert_eq!(parsed.retry_after.as_deref(), Some("12s"));
        assert_eq!(parsed.message, "Quota exceeded");
    }

    #[test]
    fn test_proprietary_executors_fallback_status() {
        // Zero providers require Node fallback now!
        for p in ["cursor", "qoder", "kiro", "grok-web", "perplexity-web", "antigravity"] {
            assert!(!requires_node_fallback(p), "{p} should be native Rust now");
        }
    }

    #[test]
    fn test_vertex_raw_api_key_and_partner_paths() {
        let req = prepare_request(
            "vertex",
            "gemini-2.5-flash",
            "https://aiplatform.googleapis.com",
            "authorization",
            Some("AIzaTestRaw"),
            None,
            None,
            &json!({ "messages": [{ "role": "user", "content": "hi" }] }),
            true,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(req.wire_format, WireFormat::Gemini);
        assert_eq!(
            req.url,
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse&key=AIzaTestRaw"
        );
        assert_eq!(req.body["contents"][0]["parts"][0]["text"], "hi");

        let psd = json!({ "projectId": "my-proj-123" });
        let partner = prepare_request(
            "vertex-partner",
            "meta/llama-3.3-70b",
            "https://aiplatform.googleapis.com",
            "authorization",
            Some("AIzaPartner"),
            Some(&psd),
            None,
            &json!({ "model": "meta/llama-3.3-70b", "messages": [] }),
            false,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(partner.wire_format, WireFormat::OpenAi);
        assert_eq!(
            partner.url,
            "https://aiplatform.googleapis.com/v1/projects/my-proj-123/locations/global/endpoints/openapi/chat/completions?key=AIzaPartner"
        );
    }

    #[test]
    fn test_qoder_and_kiro_override_wire_formats() {
        let psd = json!({ "baseUrl": "http://127.0.0.1:9999/v1" });
        let q = prepare_request(
            "qoder",
            "auto",
            "http://127.0.0.1:9999/v1",
            "authorization",
            Some("dt-test"),
            Some(&psd),
            None,
            &json!({ "messages": [{ "role": "system", "content": "sys" }, { "role": "user", "content": "hi" }] }),
            true,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(q.wire_format, WireFormat::QoderEnvelope);
        assert_eq!(q.body["system"], "sys");
        assert_eq!(q.body["messages"].as_array().unwrap().len(), 1);

        let k = prepare_request(
            "kiro",
            "claude-sonnet",
            "http://127.0.0.1:9999/v1",
            "authorization",
            Some("ktok"),
            Some(&psd),
            None,
            &json!({ "messages": [{ "role": "user", "content": "hi" }] }),
            true,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(k.wire_format, WireFormat::KiroEventStream);
        assert!(k.headers.iter().any(|(h, _)| h == "amz-sdk-invocation-id"));
    }

    #[test]
    fn test_qwen_resource_url_and_thinking_tool_choice() {
        let psd = json!({ "resourceUrl": "https://portal-us.qwen.ai/" });
        let req = prepare_request(
            "qwen",
            "qwen3-coder",
            "https://portal.qwen.ai/v1",
            "authorization",
            Some("qtok"),
            Some(&psd),
            None,
            &json!({
                "model": "qwen3-coder",
                "thinking": { "type": "enabled" },
                "tool_choice": "required",
                "messages": [{ "role": "user", "content": "hi" }]
            }),
            false,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(req.url, "https://portal-us.qwen.ai/v1/chat/completions");
        assert_eq!(req.body["tool_choice"], "auto");
        assert_eq!(req.body["messages"][0]["role"], "system");
    }
}
