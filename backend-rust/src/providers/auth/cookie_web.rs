use crate::providers::families::openai_compatible::strip_known_tail;
use crate::providers::{PreparedUpstreamRequest, WireFormat};
use serde_json::Value;

pub fn prepare_kiro(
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

pub fn prepare_grok_web(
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

pub fn prepare_perplexity_web(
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
