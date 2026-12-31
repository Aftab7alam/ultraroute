pub use crate::providers::{
    is_vertex_sa_credential, parse_upstream_error, prepare_request, requires_node_fallback,
    ParsedUpstreamError, PreparedUpstreamRequest, WireFormat,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
