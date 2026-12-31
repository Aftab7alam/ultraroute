use crate::providers::families::openai_compatible::{prepare_openai_generic, strip_known_tail};
use crate::providers::{PreparedUpstreamRequest, WireFormat};
use crate::translator::openai_req_to_anthropic;
use serde_json::Value;

const OPENCODE_GO_CLAUDE_MODELS: &[&str] = &["minimax-m2.5", "minimax-m2.7"];

pub fn prepare_anthropic(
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

pub fn prepare_opencode_go(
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

pub fn prepare_xiaomi_tokenplan(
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
