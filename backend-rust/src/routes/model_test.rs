use crate::safety::redact_secrets;
use crate::state::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn normalize_kind(kind: Option<&str>) -> String {
    match kind.unwrap_or("llm").trim().to_lowercase().as_str() {
        "" | "chat" | "llm" => "llm".to_string(),
        "embeddings" | "embedding" => "embedding".to_string(),
        "image" | "images" => "image".to_string(),
        "video" | "videos" => "video".to_string(),
        "tts" | "speech" | "audio" => "tts".to_string(),
        "stt" | "transcription" => "stt".to_string(),
        "search" | "websearch" => "search".to_string(),
        "imagetotext" | "vision" => "imagetotext".to_string(),
        other => other.to_string(),
    }
}

fn looks_like_html(raw_text: &str, content_type: &str) -> bool {
    if content_type.to_ascii_lowercase().contains("text/html") {
        return true;
    }
    let trimmed = raw_text.trim_start();
    let lower: String = trimmed.chars().take(32).collect::<String>().to_ascii_lowercase();
    lower.starts_with("<!doctype html") || lower.starts_with("<html")
}

fn has_provider_error_status(body: &Value) -> Option<String> {
    let st = body.get("status")?;
    if st.is_null() {
        return None;
    }
    let s = if let Some(v) = st.as_str() {
        v.to_string()
    } else if let Some(n) = st.as_i64() {
        n.to_string()
    } else {
        return None;
    };
    let lower = s.to_ascii_lowercase();
    if matches!(lower.as_str(), "failed" | "error" | "cancelled" | "canceled" | "rejected") {
        return Some(s);
    }
    if lower != "200" && lower != "0" {
        if let Ok(code) = lower.parse::<u16>() {
            if code >= 400 {
                return Some(s);
            }
        }
    }
    None
}

fn text_of(value: Option<&Value>) -> String {
    let Some(v) = value else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut out = String::new();
        for part in arr {
            if let Some(s) = part.as_str() {
                out.push_str(s);
            } else if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

fn is_parameter_word(lower: &str) -> bool {
    const WORDS: &[&str] = &[
        "size",
        "voice",
        "duration",
        "prompt",
        "input",
        "unsupported parameter",
        "invalid parameter",
        "required field",
        "response_format",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "aspect",
        "dimension",
    ];
    WORDS.iter().any(|w| lower.contains(w))
}

fn is_size_mismatch_error(status: u16, detail: &str) -> bool {
    if status != 400 && status != 422 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("size") || lower.contains("dimension") || lower.contains("aspect")
}

/// Ordered error classification matching backend/src/lib/models/testBatch.js::classifyTestError.
pub fn classify_http_status(status: Option<u16>, err_text: &str) -> (&'static str, &'static str) {
    let msg = err_text.to_ascii_lowercase();

    // 1. timeout
    if msg.contains("timeout")
        || msg.contains("timed out")
        || msg.contains("aborted")
        || msg.contains("timeouterror")
        || matches!(status, Some(408 | 504))
    {
        return ("timeout", "Provider timed out — this is not proof the model is broken.");
    }

    // 2. network / transport
    if msg.contains("econnrefused")
        || msg.contains("econnreset")
        || msg.contains("etimedout")
        || msg.contains("enotfound")
        || msg.contains("econn")
        || msg.contains("socket")
        || msg.contains("fetch failed")
        || msg.contains("network")
        || msg.contains("dns")
        || msg.contains("connection refused")
    {
        return ("network", "Network or DNS error contacting the provider.");
    }

    // 3. billing / plan / free-tier quota (checked before 403 auth)
    if status == Some(402)
        || msg.contains("insufficient")
        || msg.contains("no credits")
        || msg.contains("credit")
        || msg.contains("quota exceeded")
        || msg.contains("billing")
        || msg.contains("payment required")
        || msg.contains("paid_models_require")
        || msg.contains("paid model")
        || msg.contains("free tier")
        || msg.contains("freetier")
        || msg.contains("plan required")
        || msg.contains("subscription required")
        || msg.contains("upgrade")
    {
        return ("billing", "Insufficient quota or billing balance — this is not a model failure.");
    }

    // 4. missing configuration / no connection (checked BEFORE 404/403!)
    if msg.contains("no active connection")
        || msg.contains("no active credentials")
        || msg.contains("no credentials")
        || msg.contains("missing api key")
        || msg.contains("api key not set")
        || msg.contains("not configured")
        || msg.contains("no connection")
        || msg.contains("credentials not found")
    {
        return ("not_configured", "No active connection is configured for this provider.");
    }

    // 5. authentication
    if status == Some(401)
        || msg.contains("invalid api key")
        || msg.contains("unauthenticated")
        || msg.contains("bad-credentials")
        || msg.contains("authentication")
        || msg.contains("unauthorized")
        || (status == Some(403) && !msg.contains("disabled") && !msg.contains("model"))
    {
        return ("auth", "Check the provider API key or OAuth connection — this is not a model failure.");
    }

    // 6. rate limiting
    if status == Some(429) || msg.contains("rate limit") || msg.contains("too many requests") {
        return ("rate_limited", "Provider rate-limited this request — retry later.");
    }

    // 7. 404 naming "model" -> deprecated
    if status == Some(404) && msg.contains("model") {
        return ("deprecated", "Provider reported this model does not exist or is deprecated.");
    }

    // 8. other 404 / not found
    if status == Some(404)
        || msg.contains("not found")
        || msg.contains("no such model")
        || msg.contains("unknown model")
    {
        return ("not_found", "Model or endpoint was not found on the provider.");
    }

    // 9. 400/422 naming a request parameter -> probe_mismatch
    if matches!(status, Some(400 | 422)) && is_parameter_word(&msg) {
        return ("probe_mismatch", "Probe payload shape was rejected by the upstream.");
    }

    // 10. provider does not offer this kind/route or STT rejects tone as silence
    if msg.contains("does not support")
        || msg.contains("not supported")
        || msg.contains("unsupported model")
        || msg.contains("unsupported type")
        || msg.contains("unsupported route")
        || msg.contains("not_applicable")
        || msg.contains("no speech")
        || msg.contains("empty audio")
        || msg.contains("silence")
        || msg.contains("unsupported audio")
        || msg.contains("invalid audio")
    {
        return ("not_applicable", "Probe is not applicable for this model/provider combination.");
    }

    // 11. 5xx upstream vs 4xx provider errors
    if let Some(st) = status {
        if st >= 500 {
            return ("upstream_error", "Upstream server error.");
        }
        if st >= 400 {
            return ("provider", "Provider rejected the probe request.");
        }
    }

    ("unknown", "Probe request failed.")
}

/// Build a real 440 Hz tone WAV (0.6 s, 16 kHz mono 16-bit PCM) with 200 ms of leading silence
/// (exact parity with backend/src/lib/models/kindProbes.js::createToneWavFile).
pub fn build_tone_wav_bytes() -> Vec<u8> {
    let sample_rate: u32 = 16_000;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let duration_ms: u32 = 600;
    let sample_count = (sample_rate * duration_ms) / 1000; // 9600
    let data_size = sample_count * (channels as u32) * ((bits_per_sample as u32) / 8); // 19200
    let mut buf = Vec::with_capacity(44 + data_size as usize);

    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_size).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * (channels as u32) * ((bits_per_sample as u32) / 8);
    let block_align = channels * (bits_per_sample / 8);
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());

    let silence_samples = (sample_rate as f64 * 0.2) as u32; // 3200 (200ms)
    let amplitude = 0.25f64;
    for i in 0..sample_count {
        if i < silence_samples {
            buf.extend_from_slice(&0i16.to_le_bytes());
        } else {
            let t = (i - silence_samples) as f64 / (sample_rate as f64);
            let sample = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * amplitude;
            let pcm = (sample * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            buf.extend_from_slice(&pcm.to_le_bytes());
        }
    }
    buf
}

fn pick_tts_voice(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.contains("elevenlabs") {
        "21m00Tcm4TlvDq8ikWAM"
    } else if lower.contains("gemini") || lower.contains("vertex") || lower.contains("google") {
        "Kore"
    } else {
        "alloy"
    }
}

fn initial_image_size(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.contains("dall-e") || lower.contains("dalle") {
        "256x256"
    } else {
        "512x512"
    }
}

/// Endpoint-specific output validation matching kindProbes.js: model discovery NEVER proves a model works.
pub fn validate_probe_response(
    kind: &str,
    body: &Value,
    raw_text: &str,
    raw_len: usize,
    content_type: &str,
) -> Result<String, (&'static str, String)> {
    if looks_like_html(raw_text, content_type) {
        return Err((
            "invalid_response",
            format!("Provider returned HTML instead of a {kind} payload"),
        ));
    }

    if let Some(err_val) = body.get("error").filter(|v| !v.is_null()) {
        let msg = err_val
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| err_val.as_str())
            .unwrap_or("Provider returned an error");
        return Err(("invalid_response", msg.chars().take(240).collect()));
    }

    if let Some(st) = has_provider_error_status(body) {
        return Err((
            "invalid_response",
            format!("Provider returned error status: {}", st.chars().take(60).collect::<String>()),
        ));
    }

    match kind {
        "llm" | "imagetotext" => {
            if !body.is_object() {
                return Err(("invalid_response", "Provider returned no completion choices for this model".into()));
            }
            if let Some(choices) = body.get("choices").and_then(|c| c.as_array()) {
                let Some(choice) = choices.first() else {
                    return Err(("invalid_response", "Provider returned no completion choices for this model".into()));
                };
                let message = choice
                    .get("message")
                    .or_else(|| choice.get("delta"))
                    .unwrap_or(&Value::Null);
                let content = text_of(message.get("content"));
                if !content.trim().is_empty() {
                    return Ok(format!("Answered: {}", content.trim().chars().take(60).collect::<String>()));
                }
                let reasoning = [
                    text_of(message.get("reasoning_content")),
                    text_of(message.get("reasoning")),
                    text_of(choice.get("reasoning_content")),
                    text_of(choice.get("reasoning")),
                ]
                .concat();
                if !reasoning.trim().is_empty() {
                    return Ok("Returned reasoning content (model is reasoning-capable)".into());
                }
                if message
                    .get("tool_calls")
                    .and_then(|t| t.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
                {
                    return Ok("Returned tool call response".into());
                }
                if choice.get("finish_reason").and_then(|v| v.as_str()) == Some("length") {
                    return Ok("Hit the token budget before emitting text (finish_reason: length)".into());
                }
                return Err((
                    "invalid_response",
                    "Provider answered with no content, no reasoning and no length finish_reason".into(),
                ));
            }

            // Fallback support for raw Anthropic or Gemini shapes
            if let Some(blocks) = body.get("content").and_then(|c| c.as_array()) {
                let text = text_of(body.get("content"));
                if !text.trim().is_empty() {
                    return Ok(format!("Answered: {}", text.trim().chars().take(60).collect::<String>()));
                }
                let has_thinking = blocks.iter().any(|b| {
                    b.get("type").and_then(|t| t.as_str()) == Some("thinking")
                        && !b.get("thinking").and_then(|x| x.as_str()).unwrap_or("").trim().is_empty()
                });
                if has_thinking {
                    return Ok("Returned reasoning content (model is reasoning-capable)".into());
                }
                if body.get("stop_reason").and_then(|v| v.as_str()) == Some("max_tokens") {
                    return Ok("Hit the token budget before emitting text (finish_reason: length)".into());
                }
            }
            if let Some(parts) = body
                .get("candidates")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                let gem_text: String = parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect();
                if !gem_text.trim().is_empty() {
                    return Ok(format!("Answered: {}", gem_text.trim().chars().take(60).collect::<String>()));
                }
            }

            Err(("invalid_response", "Provider returned no completion choices for this model".into()))
        }
        "embedding" => {
            let dims = body
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.get("embedding"))
                .and_then(|e| e.as_array())
                .map(|v| v.len())
                .unwrap_or(0);
            if dims > 0 {
                Ok(format!("Confirmed {dims}-dimensional embedding vector"))
            } else {
                Err(("invalid_response", "Provider returned no embedding data".into()))
            }
        }
        "image" => {
            if body.get("choices").and_then(|c| c.as_array()).is_some() {
                return Err(("invalid_response", "Provider returned a chat completion instead of an image payload".into()));
            }
            let first = body.get("data").and_then(|d| d.as_array()).and_then(|a| a.first());
            let has_url = first
                .and_then(|x| x.get("url"))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let has_b64 = first
                .and_then(|x| x.get("b64_json"))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if has_url || has_b64 {
                Ok("Confirmed image payload".into())
            } else {
                Err(("invalid_response", "Provider returned no image URL or base64 data for this model".into()))
            }
        }
        "tts" => {
            if body.is_object() {
                let has_json_audio = ["audio", "audio_url", "url", "b64_json"].iter().any(|k| {
                    body.get(*k)
                        .and_then(|v| v.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                });
                if has_json_audio {
                    return Ok(format!("Confirmed audio output ({raw_len} bytes)"));
                }
                return Err(("invalid_response", "Provider returned JSON with no audio data for this model".into()));
            }
            if raw_len == 0 {
                return Err(("invalid_response", "Provider returned no audio data for this model".into()));
            }
            if content_type.to_ascii_lowercase().contains("text/plain") {
                return Err(("invalid_response", "Provider returned plain text instead of audio data".into()));
            }
            Ok(format!("Confirmed audio output ({raw_len} bytes)"))
        }
        "stt" => {
            if body.is_object() {
                if body.get("text").and_then(|v| v.as_str()).is_some()
                    || body.get("transcript").and_then(|v| v.as_str()).is_some()
                    || body.get("segments").and_then(|v| v.as_array()).is_some()
                {
                    return Ok("Confirmed transcription payload".into());
                }
                return Err(("invalid_response", "Provider returned no transcription text field for this model".into()));
            }
            if content_type.to_ascii_lowercase().contains("text/plain") {
                return Ok("Confirmed text/plain transcription payload".into());
            }
            Err(("invalid_response", "Provider returned an invalid transcription response".into()))
        }
        "video" => {
            const KEYS: &[&str] = &["id", "jobId", "job_id", "taskId", "task_id", "url", "video_url", "videoUrl", "status"];
            let candidates = [
                Some(body),
                body.get("data"),
                body.get("output"),
                body.get("data").and_then(|d| d.as_array()).and_then(|a| a.first()),
            ];
            let has_handle = candidates.into_iter().flatten().any(|obj| {
                obj.is_object()
                    && KEYS.iter().any(|k| {
                        obj.get(*k)
                            .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
                            .unwrap_or(false)
                    })
            });
            if has_handle {
                Ok("Confirmed video job or output URL".into())
            } else {
                Err(("invalid_response", "Provider returned no video job id or URL".into()))
            }
        }
        "search" => {
            if let Some(arr) = body.get("results").and_then(|r| r.as_array()) {
                return Ok(format!("Confirmed search response ({} results)", arr.len()));
            }
            if body.get("answer").and_then(|v| v.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false) {
                return Ok("Answered with an answer text".into());
            }
            if body.get("text").and_then(|v| v.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false) {
                return Ok("Answered with a text payload".into());
            }
            Err(("invalid_response", "Provider returned no search results or answer payload".into()))
        }
        _ => Err(("not_applicable", format!("No probe registered for kind '{kind}'"))),
    }
}

async fn send_probe_once(
    state: &AppState,
    kind: &str,
    model: &str,
    connection_id: Option<&str>,
    variant: usize,
) -> Result<(u16, String, Option<String>, bytes::Bytes), reqwest::Error> {
    let base_port = state.config.port;
    let client = &state.http_client;
    if kind == "stt" {
        let url = format!("http://127.0.0.1:{base_port}/v1/audio/transcriptions");
        let wav = build_tone_wav_bytes();
        let file_part = reqwest::multipart::Part::bytes(wav)
            .file_name("test.wav")
            .mime_str("audio/wav")
            .unwrap_or_else(|_| reqwest::multipart::Part::bytes(build_tone_wav_bytes()).file_name("test.wav"));
        let form = reqwest::multipart::Form::new()
            .part("file", file_part)
            .text("model", model.to_string())
            .text("language", "en".to_string())
            .text("response_format", "json".to_string());
        let mut req = client
            .post(&url)
            .header("x-9r-cli-token", &state.cli_token)
            .header("x-9r-internal-probe", "1")
            .timeout(Duration::from_secs(30))
            .multipart(form);
        if let Some(cid) = connection_id {
            req = req.header("x-9r-preferred-connection", cid);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let conn_hdr = resp.headers().get("x-9r-connection-id").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        let bytes = resp.bytes().await?;
        return Ok((status, ct, conn_hdr, bytes));
    }

    let (path, payload, timeout_secs): (&str, Value, u64) = match kind {
        "llm" | "imagetotext" => {
            let payload = if variant > 0 {
                json!({
                    "model": model,
                    "max_completion_tokens": 32,
                    "stream": false,
                    "messages": [{ "role": "user", "content": "Reply with exactly: ok" }]
                })
            } else {
                json!({
                    "model": model,
                    "max_tokens": 32,
                    "temperature": 0,
                    "stream": false,
                    "messages": [{ "role": "user", "content": "Reply with exactly: ok" }]
                })
            };
            ("/v1/chat/completions", payload, 20)
        }
        "embedding" => (
            "/v1/embeddings",
            json!({ "model": model, "input": "test" }),
            20,
        ),
        "image" => {
            let mut body = json!({
                "model": model,
                "prompt": "a solid red square",
                "n": 1,
                "response_format": "url"
            });
            if variant == 0 {
                body["size"] = Value::String(initial_image_size(model).to_string());
            } else if variant == 1 {
                body["size"] = Value::String("512x512".to_string());
            }
            ("/v1/images/generations", body, 20)
        }
        "tts" => (
            "/v1/audio/speech",
            json!({
                "model": model,
                "input": "Hello, this is a test.",
                "voice": pick_tts_voice(model),
                "response_format": "mp3"
            }),
            30,
        ),
        "video" => (
            "/v1/video/generations",
            json!({ "model": model, "prompt": "a red dot", "size": "512x512" }),
            60,
        ),
        "search" => {
            let alias = model.split_once('/').map(|(a, _)| a).unwrap_or(model);
            (
                "/v1/search",
                json!({ "model": alias, "query": "test", "max_results": 3 }),
                20,
            )
        }
        _ => unreachable!(),
    };

    let url = format!("http://127.0.0.1:{base_port}{path}");
    let mut req = client
        .post(&url)
        .header("x-9r-cli-token", &state.cli_token)
        .header("x-9r-internal-probe", "1")
        .timeout(Duration::from_secs(timeout_secs))
        .json(&payload);
    if let Some(cid) = connection_id {
        req = req.header("x-9r-preferred-connection", cid);
    }
    let resp = req.send().await?;
    let status = resp.status().as_u16();
    let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let conn_hdr = resp.headers().get("x-9r-connection-id").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let bytes = resp.bytes().await?;
    Ok((status, ct, conn_hdr, bytes))
}

/// POST /api/models/test — trustworthy endpoint-specific model probe.
/// IMPORTANT: Never disables or deletes models on failure.
pub async fn test_model(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("").trim();
    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Model required" })),
        )
            .into_response();
    }

    let kind = normalize_kind(body.get("kind").and_then(|v| v.as_str()));
    let connection_id = body.get("connectionId").and_then(|v| v.as_str());
    let include_preview = body.get("includePreview").and_then(|v| v.as_bool()).unwrap_or(false);

    if !matches!(
        kind.as_str(),
        "llm" | "imagetotext" | "embedding" | "image" | "tts" | "stt" | "video" | "search"
    ) {
        return Json(json!({
            "ok": false,
            "latencyMs": 0,
            "error": format!("probe unsupported for {kind}: no probe registered for this kind"),
            "errorCode": "not_applicable",
            "status": null,
            "attempt": 0
        }))
        .into_response();
    }

    let start = Instant::now();
    let max_variants: usize = match kind.as_str() {
        "llm" | "imagetotext" => 2,
        "image" => 3,
        _ => 1,
    };

    let mut variant = 0usize;
    let mut final_tuple: Option<(u16, String, Option<String>, bytes::Bytes)> = None;

    while variant < max_variants {
        if kind == "image" && variant == 1 && initial_image_size(model) == "512x512" {
            variant += 1;
            continue;
        }
        match send_probe_once(&state, &kind, model, connection_id, variant).await {
            Ok((status, ct, conn_hdr, raw_bytes)) => {
                let raw_text = String::from_utf8_lossy(&raw_bytes);
                let parsed: Value = serde_json::from_slice(&raw_bytes).unwrap_or(Value::Null);
                let detail = parsed
                    .get("error")
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&raw_text);

                let should_retry_variant = variant + 1 < max_variants
                    && matches!(status, 400 | 422)
                    && match kind.as_str() {
                        "llm" | "imagetotext" => is_parameter_word(&detail.to_ascii_lowercase()),
                        "image" => is_size_mismatch_error(status, detail),
                        _ => false,
                    };

                if should_retry_variant {
                    variant += 1;
                    continue;
                }
                final_tuple = Some((status, ct, conn_hdr, raw_bytes));
                break;
            }
            Err(err) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let code = if err.is_timeout() { "timeout" } else { "network" };
                let msg = redact_secrets(&err.to_string());
                save_result(
                    &state,
                    model,
                    &kind,
                    if code == "timeout" { "timeout" } else { "failed" },
                    latency_ms,
                    None,
                    Some(code),
                    Some(&msg),
                    None,
                    None,
                    variant + 1,
                )
                .await;
                return Json(json!({
                    "ok": false,
                    "latencyMs": latency_ms,
                    "error": msg,
                    "errorCode": code,
                    "status": null,
                    "attempt": variant
                }))
                .into_response();
            }
        }
    }

    let (status, ct, conn_id_hdr, raw_bytes) = final_tuple.unwrap();
    let latency_ms = start.elapsed().as_millis() as u64;
    let raw_len = raw_bytes.len();
    let raw_text = String::from_utf8_lossy(&raw_bytes);
    let parsed: Value = serde_json::from_slice(&raw_bytes).unwrap_or(Value::Null);

    if !(200..300).contains(&status) {
        let detail = parsed
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|v| v.as_str())
            .or_else(|| parsed.get("msg").and_then(|v| v.as_str()))
            .or_else(|| parsed.get("message").and_then(|v| v.as_str()))
            .unwrap_or(&raw_text);
        let err_msg = redact_secrets(&format!(
            "HTTP {status}: {}",
            &detail.chars().take(240).collect::<String>()
        ));
        let (code, note) = classify_http_status(Some(status), detail);
        let status_label = match code {
            "timeout" => "timeout",
            "not_configured" | "billing" => "not_configured",
            "not_applicable" | "probe_mismatch" => "not_applicable",
            "deprecated" => "deprecated",
            _ => "failed",
        };
        save_result(
            &state,
            model,
            &kind,
            status_label,
            latency_ms,
            Some(status),
            Some(code),
            Some(&err_msg),
            Some(note),
            conn_id_hdr.as_deref(),
            variant + 1,
        )
        .await;
        return Json(json!({
            "ok": false,
            "latencyMs": latency_ms,
            "error": err_msg,
            "errorCode": code,
            "status": status,
            "attempt": variant,
            "verdictNote": note,
            "connectionId": conn_id_hdr,
        }))
        .into_response();
    }

    match validate_probe_response(&kind, &parsed, &raw_text, raw_len, &ct) {
        Ok(note) => {
            save_result(
                &state,
                model,
                &kind,
                "passed",
                latency_ms,
                Some(status),
                None,
                None,
                Some(&note),
                conn_id_hdr.as_deref(),
                variant + 1,
            )
            .await;
            let mut out = json!({
                "ok": true,
                "latencyMs": latency_ms,
                "error": null,
                "status": status,
                "attempt": variant,
                "verdictNote": note,
                "connectionId": conn_id_hdr,
            });
            if include_preview {
                if kind == "llm" || kind == "imagetotext" {
                    let text = parsed
                        .get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|a| a.first())
                        .and_then(|x| x.get("message"))
                        .map(|m| text_of(m.get("content")))
                        .unwrap_or_default();
                    out["preview"] = json!({ "kind": kind, "text": text.chars().take(500).collect::<String>() });
                } else if kind == "embedding" {
                    let dims = parsed
                        .get("data")
                        .and_then(|d| d.as_array())
                        .and_then(|a| a.first())
                        .and_then(|x| x.get("embedding"))
                        .and_then(|e| e.as_array())
                        .map(|v| v.len())
                        .unwrap_or(0);
                    out["preview"] = json!({ "kind": "embedding", "dimensions": dims });
                }
            }
            Json(out).into_response()
        }
        Err((code, msg)) => {
            save_result(
                &state,
                model,
                &kind,
                "failed",
                latency_ms,
                Some(status),
                Some(code),
                Some(&msg),
                Some(&msg),
                conn_id_hdr.as_deref(),
                variant + 1,
            )
            .await;
            Json(json!({
                "ok": false,
                "latencyMs": latency_ms,
                "error": msg,
                "errorCode": code,
                "status": status,
                "attempt": variant,
                "connectionId": conn_id_hdr,
            }))
            .into_response()
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn save_result(
    state: &AppState,
    model: &str,
    kind: &str,
    status: &str,
    latency_ms: u64,
    status_code: Option<u16>,
    error_code: Option<&str>,
    error_message: Option<&str>,
    verdict_note: Option<&str>,
    connection_id: Option<&str>,
    attempt_count: usize,
) {
    let key = format!("{model}::{kind}");
    let provider_alias = model.split_once('/').map(|(a, _)| a);
    let record = json!({
        "kind": kind,
        "status": status,
        "latencyMs": latency_ms,
        "statusCode": status_code,
        "errorCode": error_code,
        "errorMessage": error_message,
        "verdictNote": verdict_note,
        "providerAlias": provider_alias,
        "connectionId": connection_id,
        "attemptCount": attempt_count,
        "testedAt": chrono::Utc::now().to_rfc3339(),
    });
    let _ = state.db.kv_set("modelTestResults", &key, &record).await;
    state.invalidate_domains(&["models"]).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_http_status_precedence() {
        assert_eq!(
            classify_http_status(Some(404), "No active connection or allowed upstream found for model 'foo/bar'").0,
            "not_configured"
        );
        assert_eq!(classify_http_status(Some(402), "Payment required").0, "billing");
        assert_eq!(classify_http_status(Some(403), "paid_models_require credits").0, "billing");
        assert_eq!(classify_http_status(Some(401), "Invalid API key").0, "auth");
        assert_eq!(classify_http_status(Some(403), "Forbidden").0, "auth");
        assert_eq!(classify_http_status(Some(429), "Too many requests").0, "rate_limited");
        assert_eq!(classify_http_status(Some(404), "Model 'gpt-old' not found").0, "deprecated");
        assert_eq!(classify_http_status(Some(404), "Endpoint missing").0, "not_found");
        assert_eq!(classify_http_status(Some(400), "Unsupported parameter: max_tokens").0, "probe_mismatch");
        assert_eq!(classify_http_status(Some(400), "No speech detected in audio").0, "not_applicable");
        assert_eq!(classify_http_status(Some(500), "Internal server error").0, "upstream_error");
        assert_eq!(classify_http_status(Some(400), "Malformed request").0, "provider");
    }

    #[test]
    fn test_tone_wav_bytes_header_and_silence() {
        let wav = build_tone_wav_bytes();
        assert_eq!(wav.len(), 19_244);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        // First 200ms (3200 samples * 2 bytes = 6400 bytes) are silent
        assert!(wav[44..44 + 6400].iter().all(|&b| b == 0));
        // Tone portion has non-zero samples
        assert!(wav[44 + 6400..].iter().any(|&b| b != 0));
    }

    #[test]
    fn test_validate_probe_responses() {
        let chat_len = json!({ "choices": [{ "message": { "role": "assistant", "content": "" }, "finish_reason": "length" }] });
        assert!(validate_probe_response("llm", &chat_len, "{}", 2, "application/json").is_ok());

        let chat_empty = json!({ "choices": [{ "message": { "role": "assistant", "content": "" }, "finish_reason": "stop" }] });
        assert_eq!(
            validate_probe_response("llm", &chat_empty, "{}", 2, "application/json").unwrap_err().0,
            "invalid_response"
        );

        let html_err = validate_probe_response("image", &Value::Null, "<!DOCTYPE html><html></html>", 28, "text/html");
        assert_eq!(html_err.unwrap_err().0, "invalid_response");

        let stt_empty_ok = json!({ "text": "" });
        assert!(validate_probe_response("stt", &stt_empty_ok, r#"{"text":""}"#, 11, "application/json").is_ok());
    }
}
