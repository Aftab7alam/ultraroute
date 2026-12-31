use crate::providers::families::openai_compatible::strip_known_tail;
use crate::providers::{PreparedUpstreamRequest, WireFormat};
use serde_json::{json, Value};

pub fn prepare_qoder(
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

pub fn prepare_cursor(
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
