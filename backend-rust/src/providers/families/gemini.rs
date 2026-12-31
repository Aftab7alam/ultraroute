use crate::providers::families::openai_compatible::strip_known_tail;
use crate::providers::{PreparedUpstreamRequest, WireFormat};
use crate::translator::{gemini_req_to_openai, openai_req_to_gemini};
use serde_json::{json, Value};

pub fn prepare_gemini(
    model_id: &str,
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    let _ = gemini_req_to_openai;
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

pub fn prepare_gemini_cli(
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

pub fn prepare_vertex(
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

pub fn prepare_antigravity(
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
