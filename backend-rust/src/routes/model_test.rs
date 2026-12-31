use crate::safety::redact_secrets;
use crate::state::AppState;
use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tower::ServiceExt;

pub const MIN_PROBE_TIMEOUT_MS: u64 = 5_000;
pub const MAX_PROBE_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 15_000;

pub fn normalize_kind(kind: Option<&str>) -> String {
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

pub fn get_kind_timeout_ms(kind: &str) -> u64 {
    match normalize_kind(Some(kind)).as_str() {
        "llm" | "imagetotext" | "image" | "embedding" => 15_000,
        "search" => 20_000,
        "tts" | "stt" => 30_000,
        "video" => 120_000,
        _ => DEFAULT_PROBE_TIMEOUT_MS,
    }
}

pub fn resolve_probe_timeout_ms(kind: &str, timeout_override_ms: Option<u64>) -> u64 {
    if let Some(ms) = timeout_override_ms {
        if ms > 0 {
            return ms.clamp(MIN_PROBE_TIMEOUT_MS, MAX_PROBE_TIMEOUT_MS);
        }
    }
    get_kind_timeout_ms(kind)
}

pub fn is_retriable_code(code: &str) -> bool {
    matches!(
        code,
        "timeout" | "network" | "provider" | "upstream_error" | "unknown"
    )
}

/// Errors that indicate transport, account, quota, or probe-shape issues rather
/// than proof that a model itself is broken/deprecated.
pub fn is_inconclusive_code(code: &str) -> bool {
    matches!(
        code,
        "auth"
            | "auth_error"
            | "billing"
            | "billing_quota"
            | "rate_limited"
            | "rate_limit"
            | "network"
            | "network_error"
            | "timeout"
            | "not_configured"
            | "not_applicable"
            | "probe_mismatch"
            | "upstream_error"
            | "unknown"
            | "cancelled"
    )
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

enum DispatchError {
    Timeout(String),
    Transport(String),
}

impl DispatchError {
    fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }

    fn message(&self) -> &str {
        match self {
            Self::Timeout(s) | Self::Transport(s) => s.as_str(),
        }
    }
}

fn build_stt_multipart_body(model: &str) -> (String, Vec<u8>) {
    let boundary = "----9rSttProbeBoundary7e9a3c";
    let wav = build_tone_wav_bytes();
    let mut body = Vec::with_capacity(wav.len() + 1024);

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"test.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(&wav);
    body.extend_from_slice(b"\r\n");

    for (name, val) in [
        ("model", model),
        ("language", "en"),
        ("response_format", "json"),
    ] {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

struct ProbeAttribution {
    connection_id: Option<String>,
    connection_name: Option<String>,
    upstream_model: Option<String>,
}

async fn send_probe_once(
    state: &AppState,
    kind: &str,
    model: &str,
    connection_id: Option<&str>,
    variant: usize,
    attempt: usize,
    effective_timeout_ms: u64,
) -> Result<(u16, String, ProbeAttribution, bytes::Bytes), DispatchError> {
    let (path, content_type, body_bytes): (&str, String, Vec<u8>) = if kind == "stt" {
        let (ct, raw) = build_stt_multipart_body(model);
        ("/v1/audio/transcriptions", ct, raw)
    } else {
        let (p, payload): (&str, Value) = match kind {
            "llm" | "imagetotext" => {
                let prompt = if attempt > 0 { "ok" } else { "Reply with exactly: ok" };
                let max_tok = if attempt > 0 { 256 } else { 32 };
                let payload = if variant > 0 {
                    json!({
                        "model": model,
                        "max_completion_tokens": max_tok,
                        "stream": false,
                        "messages": [{ "role": "user", "content": prompt }]
                    })
                } else {
                    json!({
                        "model": model,
                        "max_tokens": max_tok,
                        "temperature": 0,
                        "stream": false,
                        "messages": [{ "role": "user", "content": prompt }]
                    })
                };
                ("/v1/chat/completions", payload)
            }
            "embedding" => ("/v1/embeddings", json!({ "model": model, "input": "test" })),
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
                ("/v1/images/generations", body)
            }
            "tts" => (
                "/v1/audio/speech",
                json!({
                    "model": model,
                    "input": "Hello, this is a test.",
                    "voice": pick_tts_voice(model),
                    "response_format": "mp3"
                }),
            ),
            "video" => (
                "/v1/video/generations",
                json!({ "model": model, "prompt": "a red dot", "size": "512x512" }),
            ),
            "search" => {
                let alias = model.split_once('/').map(|(a, _)| a).unwrap_or(model);
                (
                    "/v1/search",
                    json!({ "model": alias, "query": "test", "max_results": 3 }),
                )
            }
            _ => unreachable!(),
        };
        (
            p,
            "application/json".to_string(),
            serde_json::to_vec(&payload).unwrap_or_default(),
        )
    };

    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", content_type)
        .header("x-9r-cli-token", &state.cli_token)
        .header("x-9r-internal-probe", "1")
        .header("x-9r-probe-timeout-ms", effective_timeout_ms.to_string());
    if let Some(cid) = connection_id {
        builder = builder.header("x-9r-preferred-connection", cid);
    }
    let req = builder
        .body(Body::from(body_bytes))
        .map_err(|e| DispatchError::Transport(redact_secrets(&e.to_string())))?;

    let v1_router = crate::routes::build_v1_router().with_state(state.clone());
    let deadline = Duration::from_millis(effective_timeout_ms.saturating_add(500));
    let resp = match tokio::time::timeout(deadline, v1_router.oneshot(req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(infallible)) => match infallible {},
        Err(_) => {
            return Err(DispatchError::Timeout(format!(
                "Probe timed out after {}ms",
                effective_timeout_ms
            )));
        }
    };

    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let attr = ProbeAttribution {
        connection_id: resp
            .headers()
            .get("x-9r-connection-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from),
        connection_name: resp
            .headers()
            .get("x-9r-connection-name")
            .and_then(|v| v.to_str().ok())
            .map(String::from),
        upstream_model: resp
            .headers()
            .get("x-9r-upstream-model")
            .and_then(|v| v.to_str().ok())
            .map(String::from),
    };
    let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .map_err(|e| DispatchError::Transport(redact_secrets(&e.to_string())))?;
    Ok((status, ct, attr, bytes))
}

#[derive(Clone, Debug)]
pub struct ProbeRequest {
    pub model: String,
    pub kind: String,
    pub connection_id: Option<String>,
    pub timeout_ms: Option<u64>,
    pub attempt: usize,
    pub include_preview: bool,
    pub save_to_db: bool,
}

#[derive(Clone, Debug)]
pub struct ProbeOutcome {
    pub ok: bool,
    pub status_label: String,
    pub latency_ms: u64,
    pub status_code: Option<u16>,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub inconclusive: bool,
    pub verdict_note: Option<String>,
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub upstream_model: Option<String>,
    pub attempt: usize,
    pub preview: Option<Value>,
}

impl ProbeOutcome {
    pub fn to_api_json(&self) -> Value {
        let mut out = json!({
            "ok": self.ok,
            "statusLabel": self.status_label,
            "latencyMs": self.latency_ms,
            "error": self.error,
            "errorCode": self.error_code,
            "inconclusive": self.inconclusive,
            "status": self.status_code,
            "attempt": self.attempt,
            "verdictNote": self.verdict_note,
            "connectionId": self.connection_id,
            "connectionName": self.connection_name,
            "upstreamModel": self.upstream_model,
        });
        if let Some(ref preview) = self.preview {
            out["preview"] = preview.clone();
        }
        out
    }
}

pub fn build_test_result_kv_for_kind(
    model: &str,
    kind: &str,
    outcome: &ProbeOutcome,
) -> (String, Value) {
    let key = format!("{model}::{kind}");
    let provider_alias = model.split_once('/').map(|(a, _)| a);
    let record = json!({
        "kind": kind,
        "status": outcome.status_label,
        "latencyMs": outcome.latency_ms,
        "statusCode": outcome.status_code,
        "errorCode": outcome.error_code,
        "errorMessage": outcome.error,
        "inconclusive": outcome.inconclusive,
        "verdictNote": outcome.verdict_note,
        "providerAlias": provider_alias,
        "connectionId": outcome.connection_id,
        "connectionName": outcome.connection_name,
        "upstreamModel": outcome.upstream_model,
        "attemptCount": outcome.attempt.max(1),
        "testedAt": chrono::Utc::now().to_rfc3339(),
    });
    (key, record)
}

pub async fn execute_probe(state: &AppState, req: ProbeRequest) -> ProbeOutcome {
    let kind = normalize_kind(Some(&req.kind));
    let model = req.model.trim();
    if !matches!(
        kind.as_str(),
        "llm" | "imagetotext" | "embedding" | "image" | "tts" | "stt" | "video" | "search"
    ) {
        return ProbeOutcome {
            ok: false,
            status_label: "not_applicable".to_string(),
            latency_ms: 0,
            status_code: None,
            error_code: Some("not_applicable".to_string()),
            error: Some(format!(
                "probe unsupported for {}: no probe registered for this kind",
                req.kind
            )),
            inconclusive: true,
            verdict_note: None,
            connection_id: None,
            connection_name: None,
            upstream_model: None,
            attempt: req.attempt,
            preview: None,
        };
    }

    let timeout_ms = resolve_probe_timeout_ms(&kind, req.timeout_ms);
    let start = Instant::now();
    let max_variants: usize = match kind.as_str() {
        "llm" | "imagetotext" => 2,
        "image" => 3,
        _ => 1,
    };

    let mut variant = 0usize;
    let mut final_tuple: Option<(u16, String, ProbeAttribution, bytes::Bytes)> = None;

    while variant < max_variants {
        if kind == "image" && variant == 1 && initial_image_size(model) == "512x512" {
            variant += 1;
            continue;
        }
        match send_probe_once(
            state,
            &kind,
            model,
            req.connection_id.as_deref(),
            variant,
            req.attempt,
            timeout_ms,
        )
        .await
        {
            Ok((status, ct, attr, raw_bytes)) => {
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
                final_tuple = Some((status, ct, attr, raw_bytes));
                break;
            }
            Err(err) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let code = if err.is_timeout() { "timeout" } else { "network" };
                let msg = redact_secrets(err.message());
                let outcome = ProbeOutcome {
                    ok: false,
                    status_label: if code == "timeout" { "timeout" } else { "failed" }.to_string(),
                    latency_ms,
                    status_code: None,
                    error_code: Some(code.to_string()),
                    error: Some(msg),
                    inconclusive: true,
                    verdict_note: Some(
                        if code == "timeout" {
                            "Provider timed out — this is not proof the model is broken."
                        } else {
                            "Network or DNS error contacting the provider."
                        }
                        .to_string(),
                    ),
                    connection_id: req.connection_id.clone(),
                    connection_name: None,
                    upstream_model: None,
                    attempt: req.attempt.saturating_add(variant + 1),
                    preview: None,
                };
                if req.save_to_db {
                    let (k, rec) = build_test_result_kv_for_kind(model, &kind, &outcome);
                    let _ = state.db.kv_set("modelTestResults", &k, &rec).await;
                    state.invalidate_domains(&["models"]).await;
                }
                return outcome;
            }
        }
    }

    let (status, ct, attr, raw_bytes) = final_tuple.unwrap();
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
        let outcome = ProbeOutcome {
            ok: false,
            status_label: status_label.to_string(),
            latency_ms,
            status_code: Some(status),
            error_code: Some(code.to_string()),
            error: Some(err_msg),
            inconclusive: is_inconclusive_code(code),
            verdict_note: Some(note.to_string()),
            connection_id: attr.connection_id,
            connection_name: attr.connection_name,
            upstream_model: attr.upstream_model,
            attempt: req.attempt.saturating_add(variant + 1),
            preview: None,
        };
        if req.save_to_db {
            let (k, rec) = build_test_result_kv_for_kind(model, &kind, &outcome);
            let _ = state.db.kv_set("modelTestResults", &k, &rec).await;
            state.invalidate_domains(&["models"]).await;
        }
        return outcome;
    }

    match validate_probe_response(&kind, &parsed, &raw_text, raw_len, &ct) {
        Ok(note) => {
            let preview = if req.include_preview {
                if kind == "llm" || kind == "imagetotext" {
                    let text = parsed
                        .get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|a| a.first())
                        .and_then(|x| x.get("message"))
                        .map(|m| text_of(m.get("content")))
                        .unwrap_or_default();
                    Some(json!({ "kind": kind, "text": text.chars().take(500).collect::<String>() }))
                } else if kind == "embedding" {
                    let dims = parsed
                        .get("data")
                        .and_then(|d| d.as_array())
                        .and_then(|a| a.first())
                        .and_then(|x| x.get("embedding"))
                        .and_then(|e| e.as_array())
                        .map(|v| v.len())
                        .unwrap_or(0);
                    Some(json!({ "kind": "embedding", "dimensions": dims }))
                } else {
                    None
                }
            } else {
                None
            };
            let outcome = ProbeOutcome {
                ok: true,
                status_label: "passed".to_string(),
                latency_ms,
                status_code: Some(status),
                error_code: None,
                error: None,
                inconclusive: false,
                verdict_note: Some(note),
                connection_id: attr.connection_id,
                connection_name: attr.connection_name,
                upstream_model: attr.upstream_model,
                attempt: req.attempt.saturating_add(variant + 1),
                preview,
            };
            if req.save_to_db {
                let (k, rec) = build_test_result_kv_for_kind(model, &kind, &outcome);
                let _ = state.db.kv_set("modelTestResults", &k, &rec).await;
                state.invalidate_domains(&["models"]).await;
            }
            outcome
        }
        Err((code, msg)) => {
            // If 200 OK payload actually embedded an upstream rate limit / auth / billing error,
            // classify it honestly rather than marking the model itself defective.
            let refined_code = if let Some(err_val) = parsed.get("error").filter(|v| !v.is_null()) {
                let detail = err_val
                    .get("message")
                    .and_then(|v| v.as_str())
                    .or_else(|| err_val.as_str())
                    .unwrap_or(&msg);
                let (c, _) = classify_http_status(None, detail);
                if matches!(c, "auth" | "billing" | "rate_limited" | "timeout" | "network" | "not_configured" | "not_applicable") {
                    c
                } else {
                    code
                }
            } else {
                code
            };
            let status_label = match refined_code {
                "timeout" => "timeout",
                "not_configured" | "billing" => "not_configured",
                "not_applicable" | "probe_mismatch" => "not_applicable",
                _ => "failed",
            };
            let outcome = ProbeOutcome {
                ok: false,
                status_label: status_label.to_string(),
                latency_ms,
                status_code: Some(status),
                error_code: Some(refined_code.to_string()),
                error: Some(msg.clone()),
                inconclusive: is_inconclusive_code(refined_code),
                verdict_note: Some(msg),
                connection_id: attr.connection_id,
                connection_name: attr.connection_name,
                upstream_model: attr.upstream_model,
                attempt: req.attempt.saturating_add(variant + 1),
                preview: None,
            };
            if req.save_to_db {
                let (k, rec) = build_test_result_kv_for_kind(model, &kind, &outcome);
                let _ = state.db.kv_set("modelTestResults", &k, &rec).await;
                state.invalidate_domains(&["models"]).await;
            }
            outcome
        }
    }
}

/// Retry-once helper used by the concurrent batch runner. Retries transient
/// failures (`timeout`, `network`, `provider`, `upstream_error`, `unknown`), giving
/// timed-out chat probes extra headroom (25s) when no explicit override was set.
/// Never retries `auth`, `billing`, `rate_limited`, `not_configured`, `not_applicable`,
/// `probe_mismatch`, `deprecated`, `not_found`, or `invalid_response`.
pub async fn execute_probe_with_retry(
    state: &AppState,
    model: &str,
    kind: &str,
    explicit_timeout_ms: Option<u64>,
    connection_id: Option<&str>,
) -> ProbeOutcome {
    let norm_kind = normalize_kind(Some(kind));
    let mut prev_code: Option<String> = None;

    for attempt in 0..2usize {
        let timeout_ms = if attempt == 1
            && prev_code.as_deref() == Some("timeout")
            && explicit_timeout_ms.is_none()
            && (norm_kind == "llm" || norm_kind == "imagetotext")
        {
            Some(25_000)
        } else {
            explicit_timeout_ms
        };

        let mut outcome = execute_probe(
            state,
            ProbeRequest {
                model: model.to_string(),
                kind: norm_kind.clone(),
                connection_id: connection_id.map(str::to_string),
                timeout_ms,
                attempt,
                include_preview: false,
                save_to_db: false,
            },
        )
        .await;
        outcome.attempt = attempt + 1;

        if outcome.ok {
            return outcome;
        }
        let code = outcome.error_code.clone().unwrap_or_else(|| "unknown".into());
        if attempt == 0 && is_retriable_code(&code) {
            prev_code = Some(code);
            continue;
        }
        return outcome;
    }

    unreachable!()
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
    let connection_id = body
        .get("connectionId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let timeout_ms = body.get("timeoutMs").and_then(|v| v.as_u64()).filter(|&n| n > 0);
    let include_preview = body
        .get("includePreview")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let outcome = execute_probe(
        &state,
        ProbeRequest {
            model: model.to_string(),
            kind,
            connection_id,
            timeout_ms,
            attempt: 0,
            include_preview,
            save_to_db: true,
        },
    )
    .await;

    Json(outcome.to_api_json()).into_response()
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
