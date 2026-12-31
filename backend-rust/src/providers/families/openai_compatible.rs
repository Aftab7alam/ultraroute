use crate::providers::{PreparedUpstreamRequest, WireFormat};
use serde_json::Value;

pub fn strip_known_tail(base_url: &str) -> &str {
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

pub fn prepare_openai_generic(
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

pub fn prepare_azure(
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

pub fn prepare_vertex_partner(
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

pub fn prepare_ollama_local(
    base_url: &str,
    api_key: Option<&str>,
    oai_body: &Value,
    stream: bool,
) -> PreparedUpstreamRequest {
    prepare_openai_generic(base_url, "authorization", api_key, oai_body, stream, "/chat/completions")
}
