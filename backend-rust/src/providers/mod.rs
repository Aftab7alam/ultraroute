pub mod auth;
pub mod families;
pub mod registry;

pub use registry::{
    is_anthropic_compatible_provider, is_custom_embedding_provider, is_custom_node_provider,
    is_openai_compatible_provider, ProviderMeta, ProviderRegistry, StaticModelMeta,
};

use serde_json::Value;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFamily {
    OpenAiCompatible,
    Anthropic,
    Gemini,
    CustomProtocol,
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

const NODE_FALLBACK_PROVIDERS: &[&str] = &[];

pub fn requires_node_fallback(provider_id: &str) -> bool {
    NODE_FALLBACK_PROVIDERS.contains(&provider_id)
}

fn is_vertex_sa_json(api_key: Option<&str>) -> bool {
    api_key
        .map(|k| k.trim_start().starts_with('{'))
        .unwrap_or(false)
}

pub fn is_vertex_sa_credential(provider_id: &str, api_key: Option<&str>) -> bool {
    (provider_id == "vertex" || provider_id == "vertex-partner") && is_vertex_sa_json(api_key)
}

/// Classify a provider into its high-level wire family for architecture diagnostics & routing.
pub fn classify_provider_family(
    provider_id: &str,
    auth_header: &str,
    base_url: &str,
) -> ProviderFamily {
    match provider_id {
        "anthropic" | "claude" | "opencode-go" | "xiaomi-tokenplan" => ProviderFamily::Anthropic,
        "gemini" | "google" | "gemini-cli" | "vertex" | "antigravity" => ProviderFamily::Gemini,
        "qoder" | "cursor" | "kiro" | "grok-web" | "perplexity-web" | "commandcode" | "codex" => {
            ProviderFamily::CustomProtocol
        }
        _ if is_anthropic_compatible_provider(provider_id)
            || (auth_header.eq_ignore_ascii_case("x-api-key")
                && base_url.trim_end_matches('/').ends_with("/messages")) =>
        {
            ProviderFamily::Anthropic
        }
        _ => ProviderFamily::OpenAiCompatible,
    }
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
        return Ok(families::openai_compatible::prepare_openai_generic(
            base_url,
            auth_header,
            api_key,
            oai_body,
            stream,
            endpoint_suffix,
        ));
    }

    let has_custom_override = provider_specific_data
        .and_then(|p| p.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    if requires_node_fallback(provider_id) && !has_custom_override {
        return Err(format!(
            "Provider '{provider_id}' requires proprietary signing/protobuf not yet available in standalone Rust."
        ));
    }

    let req = match provider_id {
        "vertex" => families::gemini::prepare_vertex(
            model_id,
            base_url,
            api_key,
            oai_body,
            stream,
            has_custom_override,
        ),
        "vertex-partner" => families::openai_compatible::prepare_vertex_partner(
            base_url,
            api_key,
            provider_specific_data,
            project_id,
            oai_body,
            stream,
            has_custom_override,
        )?,
        "qoder" => auth::signed_clients::prepare_qoder(
            model_id,
            base_url,
            api_key,
            provider_specific_data,
            oai_body,
            stream,
            has_custom_override,
        )?,
        "cursor" => auth::signed_clients::prepare_cursor(
            model_id,
            base_url,
            api_key,
            provider_specific_data,
            oai_body,
            has_custom_override,
        ),
        "kiro" => auth::cookie_web::prepare_kiro(
            model_id,
            base_url,
            api_key,
            provider_specific_data,
            oai_body,
            stream,
            has_custom_override,
        ),
        "grok-web" => auth::cookie_web::prepare_grok_web(
            model_id,
            base_url,
            api_key,
            oai_body,
            has_custom_override,
        )?,
        "perplexity-web" => auth::cookie_web::prepare_perplexity_web(
            model_id,
            base_url,
            api_key,
            oai_body,
            has_custom_override,
        )?,
        "antigravity" => families::gemini::prepare_antigravity(
            model_id,
            base_url,
            api_key,
            project_id,
            oai_body,
            stream,
            has_custom_override,
        ),
        "azure" => families::openai_compatible::prepare_azure(
            model_id,
            base_url,
            api_key,
            provider_specific_data,
            oai_body,
            stream,
        ),
        "commandcode" => auth::oauth_flows::prepare_commandcode(base_url, api_key, oai_body, stream),
        "gemini-cli" => families::gemini::prepare_gemini_cli(
            model_id,
            base_url,
            api_key,
            project_id,
            oai_body,
            stream,
        ),
        "opencode-go" => {
            families::anthropic::prepare_opencode_go(model_id, api_key, oai_body, stream)
        }
        "xiaomi-tokenplan" => families::anthropic::prepare_xiaomi_tokenplan(
            model_id, base_url, api_key, oai_body, stream,
        ),
        "qwen" => auth::oauth_flows::prepare_qwen(api_key, provider_specific_data, oai_body, stream),
        "iflow" => auth::oauth_flows::prepare_iflow(base_url, api_key, oai_body, stream),
        "github" => {
            auth::oauth_flows::prepare_github(base_url, api_key, provider_specific_data, oai_body, stream)
        }
        "codex" => {
            auth::oauth_flows::prepare_codex(base_url, api_key, provider_specific_data, oai_body, stream)
        }
        "anthropic" | "claude" => {
            families::anthropic::prepare_anthropic(base_url, api_key, oai_body, stream)
        }
        "gemini" | "google" => {
            families::gemini::prepare_gemini(model_id, base_url, api_key, oai_body, stream)
        }
        "ollama-local" => {
            families::openai_compatible::prepare_ollama_local(base_url, api_key, oai_body, stream)
        }
        _ if is_anthropic_compatible_provider(provider_id)
            || (auth_header.eq_ignore_ascii_case("x-api-key")
                && base_url.trim_end_matches('/').ends_with("/messages")) =>
        {
            families::anthropic::prepare_anthropic(base_url, api_key, oai_body, stream)
        }
        _ => families::openai_compatible::prepare_openai_generic(
            base_url,
            auth_header,
            api_key,
            oai_body,
            stream,
            endpoint_suffix,
        ),
    };

    Ok(req)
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

    ParsedUpstreamError {
        message: crate::safety::redact_secrets(&message),
        retry_after,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn family_classifier_groups_registry_and_custom_nodes() {
        assert_eq!(
            classify_provider_family("openai", "authorization", "https://api.openai.com/v1"),
            ProviderFamily::OpenAiCompatible
        );
        assert_eq!(
            classify_provider_family("anthropic-compatible-1", "x-api-key", "https://x.test/v1"),
            ProviderFamily::Anthropic
        );
        assert_eq!(
            classify_provider_family("gemini", "x-goog-api-key", "https://generativelanguage.googleapis.com"),
            ProviderFamily::Gemini
        );
        assert_eq!(
            classify_provider_family("qoder", "authorization", ""),
            ProviderFamily::CustomProtocol
        );
    }

    #[test]
    fn anthropic_compatible_custom_node_routes_to_messages() {
        let req = prepare_request(
            "anthropic-compatible-custom-1",
            "claude-3-7-sonnet",
            "https://custom-claude.example/v1",
            "authorization",
            Some("sk-ant-test"),
            None,
            None,
            &json!({ "model": "claude-3-7-sonnet", "messages": [{ "role": "user", "content": "hi" }] }),
            false,
            "/chat/completions",
        )
        .unwrap();
        assert_eq!(req.wire_format, WireFormat::Anthropic);
        assert_eq!(req.url, "https://custom-claude.example/v1/messages");
        assert!(req.headers.iter().any(|(k, v)| k == "x-api-key" && v == "sk-ant-test"));
    }
}
