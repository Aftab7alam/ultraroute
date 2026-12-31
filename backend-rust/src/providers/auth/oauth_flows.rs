use crate::providers::families::openai_compatible::strip_known_tail;
use crate::providers::{PreparedUpstreamRequest, WireFormat};
use crate::translator::{hmac_sha256_hex, openai_req_to_responses};
use serde_json::{json, Value};

pub fn prepare_commandcode(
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

pub fn prepare_qwen(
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

pub fn prepare_iflow(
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

pub fn prepare_github(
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

pub fn prepare_codex(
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
