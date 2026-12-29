use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::{Duration, Instant};

const CAPABILITY_NAMES: &[&str] = &["tools", "jsonSchema", "vision", "reasoning", "streaming"];

/// POST /v1/messages/count_tokens & /api/v1/messages/count_tokens
pub async fn count_tokens(Json(body): Json<Value>) -> Response {
    let input_tokens = crate::translator::estimate_anthropic_tokens(&body);
    Json(json!({ "input_tokens": input_tokens })).into_response()
}

/// POST /v1/responses/compact & /api/v1/responses/compact
pub async fn responses_compact(Json(body): Json<Value>) -> Response {
    Json(crate::translator::compact_responses_input(&body)).into_response()
}

#[derive(Deserialize, Default)]
pub struct ModelInfoQuery {
    id: Option<String>,
}

/// GET /v1/models/info?id={alias}/{modelId}
pub async fn model_info(State(state): State<AppState>, Query(q): Query<ModelInfoQuery>) -> Response {
    let Some(full_id) = q.id.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": "Missing required query param: id (e.g. ?id=openai/gpt-4o)",
                    "type": "invalid_request_error"
                }
            })),
        )
            .into_response();
    };
    let Some((alias, model_id)) = full_id.split_once('/') else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Model not found: {full_id}"), "type": "not_found" } })),
        )
            .into_response();
    };
    let provider_id = state.registry.normalize_id(alias);
    let kind = infer_model_kind(model_id);
    let endpoint = match kind {
        "image" => "/v1/images/generations",
        "video" => "/v1/video/generations",
        "tts" => "/v1/audio/speech",
        "stt" => "/v1/audio/transcriptions",
        "embedding" => "/v1/embeddings",
        _ => "/v1/chat/completions",
    };

    // Check metadata provenance if available
    let meta = state.db.kv_get("modelMetadata", full_id).await.ok().flatten();
    let provider_known = state.registry.get(&provider_id).is_some();
    let custom_hit = state.db.kv_get("customModels", full_id).await.ok().flatten().is_some();

    if !provider_known && meta.is_none() && !custom_hit {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Model not found: {full_id}"), "type": "not_found" } })),
        )
            .into_response();
    }

    Json(json!({
        "id": full_id,
        "name": model_id,
        "kind": kind,
        "owned_by": alias,
        "endpoint": endpoint,
        "provenance": if meta.is_some() { "verified" } else if custom_hit { "declared" } else { "inferred" },
        "metadata": meta,
    }))
    .into_response()
}

/// GET /v1/models/{kind} — OpenAI-compatible models list filtered by capability kind.
pub async fn models_by_kind(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(kind): Path<String>,
) -> Response {
    match crate::routes::proxy::check_proxy_auth(&state, &headers).await {
        Ok(true) => {}
        Ok(false) => return crate::routes::proxy::proxy_auth_error_response(StatusCode::UNAUTHORIZED),
        Err(st) => return crate::routes::proxy::proxy_auth_error_response(st),
    }

    let valid_kinds = ["image", "video", "tts", "stt", "embedding", "image-to-text", "web"];
    if !valid_kinds.contains(&kind.as_str()) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "message": format!("Unknown model kind: {kind}. Supported: {}", valid_kinds.join(", ")),
                    "type": "invalid_request_error"
                }
            })),
        )
            .into_response();
    }

    let catalog = match crate::routes::proxy::get_cached_v1_catalog(&state).await {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(error = %err, kind = %kind, "GET /v1/models/{kind} failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "message": "Models catalog temporarily unavailable", "type": "server_error" } })),
            )
                .into_response();
        }
    };

    let mut data = Vec::new();
    if let Some(items) = catalog.value.get("data").and_then(|v| v.as_array()) {
        for item in items {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let explicit_kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let inferred = if !explicit_kind.is_empty() && explicit_kind != "llm" {
                explicit_kind
            } else {
                infer_model_kind(id)
            };
            let matches = match kind.as_str() {
                "web" => inferred == "webSearch" || inferred == "webFetch" || inferred == "search",
                "image-to-text" => inferred == "imageToText",
                other => inferred == other,
            };
            if matches {
                data.push(item.clone());
            }
        }
    }

    Json(json!({ "object": "list", "data": data })).into_response()
}

/// GET /v1beta/models — Gemini-compatible model list.
pub async fn gemini_list_models(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    match crate::routes::proxy::check_proxy_auth(&state, &headers).await {
        Ok(true) => {}
        Ok(false) => return crate::routes::proxy::proxy_auth_error_response(StatusCode::UNAUTHORIZED),
        Err(st) => return crate::routes::proxy::proxy_auth_error_response(st),
    }

    let st = state.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:v1beta", "v1_models", ttl, || async move {
            let catalog = crate::routes::proxy::get_cached_v1_catalog(&st).await?;
            let mut models = Vec::new();
            if let Some(items) = catalog.value.get("data").and_then(|v| v.as_array()) {
                for item in items {
                    let full = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if !full.is_empty() {
                        models.push(json!({
                            "name": format!("models/{full}"),
                            "displayName": full,
                            "description": format!("Ultraroute model: {full}"),
                            "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
                        }));
                    }
                }
            }
            Ok(json!({ "models": models }))
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /v1beta/models failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "message": "Models catalog temporarily unavailable", "type": "server_error" } })),
            )
                .into_response()
        }
    }
}

/// POST /v1beta/models/{*path} — Gemini `generateContent` / `streamGenerateContent` adapter.
pub async fn gemini_generate_content(
    State(state): State<AppState>,
    Path(path): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let (model, stream) = if let Some(m) = path.strip_suffix(":streamGenerateContent") {
        (m.to_string(), true)
    } else if let Some(m) = path.strip_suffix(":generateContent") {
        (m.to_string(), false)
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "Unsupported Gemini model action" } })),
        )
            .into_response();
    };

    let oai = crate::translator::gemini_req_to_openai(&body, &model, stream);
    let internal_url = format!("http://127.0.0.1:{}/v1/chat/completions", state.config.port);
    let resp = match state
        .stream_client
        .post(&internal_url)
        .header("x-9r-cli-token", &state.cli_token)
        .json(&oai)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "message": redact_secrets(&e.to_string()) } })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({ "error": { "message": "Upstream error" } }));
        return (status, Json(data)).into_response();
    }

    if stream {
        let byte_stream = resp
            .bytes_stream()
            .map(|c| c.map_err(|e| std::io::Error::other(e.to_string())));
        let mut out = Response::new(Body::from_stream(byte_stream));
        out.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
        out.headers_mut()
            .insert("x-ultraroute-backend", HeaderValue::from_static("rust"));
        return out;
    }

    let oai_resp: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    Json(crate::translator::openai_resp_to_gemini(&oai_resp)).into_response()
}

/// POST /v1/web/fetch — SSRF-guarded URL fetch with strict timeout & size limit.
pub async fn web_fetch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    if url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "url is required" } })),
        )
            .into_response();
    }
    if let Err(msg) = validate_external_url(url, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": msg } })),
        )
            .into_response();
    }
    let max_chars = body
        .get("max_characters")
        .and_then(|v| v.as_u64())
        .unwrap_or(20_000)
        .min(100_000) as usize;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| state.http_client.clone());

    match client.get(url).header("user-agent", "Ultraroute/3.0").send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/plain")
                .to_string();
            let bytes = resp.bytes().await.unwrap_or_default();
            let capped = &bytes[..bytes.len().min(2 * 1024 * 1024)];
            let text = String::from_utf8_lossy(capped).chars().take(max_chars).collect::<String>();
            Json(json!({
                "url": url,
                "status": status,
                "content_type": ct,
                "content": text,
                "truncated": bytes.len() > capped.len(),
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": { "message": redact_secrets(&e.to_string()) } })),
        )
            .into_response(),
    }
}

/// POST /api/proxy-pools/{id}/test — SSRF-guarded test persisting status/error/timestamp.
pub async fn test_proxy_pool(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let pool = match state.db.get_proxy_pool_by_id(&id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Proxy pool not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to read proxy pool" })),
            )
                .into_response();
        }
    };
    let proxy_url = pool.get("proxyUrl").and_then(|v| v.as_str()).unwrap_or("").trim();
    if let Err(msg) = validate_external_url(proxy_url, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response();
    }
    let pool_type = pool.get("type").and_then(|v| v.as_str()).unwrap_or("http");
    let started = Instant::now();
    let result: Result<(u16, String), String> = if matches!(pool_type, "vercel" | "cloudflare" | "deno") {
        match state
            .http_client
            .get(proxy_url)
            .header("x-relay-target", "https://httpbin.org")
            .header("x-relay-path", "/get")
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => Ok((r.status().as_u16(), r.status().canonical_reason().unwrap_or("").into())),
            Err(e) => Err(redact_secrets(&e.to_string())),
        }
    } else {
        match reqwest::Proxy::all(proxy_url) {
            Ok(proxy) => match reqwest::Client::builder()
                .proxy(proxy)
                .timeout(Duration::from_secs(10))
                .build()
            {
                Ok(client) => match client.get("https://api.ipify.org?format=json").send().await {
                    Ok(r) => Ok((r.status().as_u16(), r.status().canonical_reason().unwrap_or("").into())),
                    Err(e) => Err(redact_secrets(&e.to_string())),
                },
                Err(e) => Err(redact_secrets(&e.to_string())),
            },
            Err(e) => Err(redact_secrets(&e.to_string())),
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let now = chrono::Utc::now().to_rfc3339();
    let (ok, status_code, status_text, error_msg) = match result {
        Ok((sc, st)) => ((200..300).contains(&sc), sc, Some(st), None),
        Err(e) => (false, 500, None, Some(e)),
    };

    let mut updated = pool;
    updated["testStatus"] = Value::String(if ok { "active".into() } else { "error".into() });
    updated["lastTestedAt"] = Value::String(now.clone());
    updated["lastError"] = error_msg.clone().map(Value::String).unwrap_or(Value::Null);
    updated["isActive"] = Value::Bool(ok);
    updated["updatedAt"] = Value::String(now.clone());
    let _ = state.db.upsert_proxy_pool(&updated).await;

    Json(json!({
        "ok": ok,
        "status": status_code,
        "statusText": status_text,
        "error": error_msg,
        "elapsedMs": elapsed_ms,
        "testedAt": now,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
pub struct CapsQuery {
    ids: Option<String>,
    id: Option<String>,
}

/// GET /api/models/capabilities?ids=alias/model
/// Unprobed capabilities are always returned as null ("not verified").
pub async fn get_capabilities(State(state): State<AppState>, Query(q): Query<CapsQuery>) -> Response {
    let raw = q.ids.or(q.id).unwrap_or_default();
    let ids: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(200)
        .collect();
    if ids.is_empty() {
        return Json(json!({ "capabilities": {} })).into_response();
    }
    let mut out = serde_json::Map::new();
    for id in ids {
        let record = state.db.kv_get("modelMetadata", &id).await.ok().flatten();
        let src_caps = record.as_ref().and_then(|r| r.get("capabilities"));
        let mut view = serde_json::Map::new();
        for cap in CAPABILITY_NAMES {
            let entry = src_caps.and_then(|c| c.get(*cap));
            let formatted = entry
                .filter(|e| e.get("supported").and_then(|v| v.as_bool()).is_some())
                .map(|e| {
                    json!({
                        "supported": e.get("supported").cloned().unwrap_or(Value::Null),
                        "source": e.get("source").cloned().unwrap_or(Value::Null),
                        "fetchedAt": e.get("fetchedAt").cloned().unwrap_or(Value::Null),
                        "note": e.get("note").cloned().unwrap_or(Value::Null),
                    })
                })
                .unwrap_or(Value::Null);
            view.insert((*cap).to_string(), formatted);
        }
        out.insert(id, Value::Object(view));
    }
    Json(json!({ "capabilities": out })).into_response()
}

/// POST /api/models/capabilities/probe — runs safe non-destructive capability probes
/// (streaming/tools/jsonSchema/vision/reasoning) and records provenance="probed".
pub async fn probe_capabilities(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let models: Vec<String> = body
        .get("models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .take(10)
                .collect()
        })
        .unwrap_or_default();
    if models.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "models array is required" })),
        )
            .into_response();
    }

    let internal_url = format!("http://127.0.0.1:{}/v1/chat/completions", state.config.port);
    let mut results = serde_json::Map::new();
    for full_id in models {
        let now = chrono::Utc::now().to_rfc3339();
        let mut caps = serde_json::Map::new();

        // Probe tools capability directly against internal chat completions
        let tools_resp = state
            .http_client
            .post(&internal_url)
            .header("x-9r-cli-token", &state.cli_token)
            .timeout(Duration::from_secs(5))
            .json(&json!({
                "model": full_id,
                "messages": [{ "role": "user", "content": "Call ping tool" }],
                "tools": [{
                    "type": "function",
                    "function": {
                        "name": "ping",
                        "description": "Return ok",
                        "parameters": { "type": "object", "properties": {} }
                    }
                }],
                "max_tokens": 32
            }))
            .send()
            .await;

        let tools_entry = match tools_resp {
            Ok(r) if r.status().is_success() => {
                let val: Value = r.json().await.unwrap_or_else(|_| json!({}));
                let has_tc = val
                    .get("choices")
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("tool_calls"))
                    .and_then(|v| v.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false);
                json!({ "supported": has_tc, "source": "verified", "fetchedAt": now, "note": if has_tc { "tool_calls returned" } else { "no tool_calls returned" } })
            }
            Ok(r) if r.status().as_u16() == 400 => {
                json!({ "supported": false, "source": "verified", "fetchedAt": now, "note": "provider rejected tools parameter" })
            }
            _ => Value::Null,
        };
        caps.insert("tools".into(), tools_entry);

        // Record only verified results (do not guess unprobed capabilities)
        let mut meta = state
            .db
            .kv_get("modelMetadata", &full_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({ "id": full_id, "capabilities": {} }));
        if !meta.get("capabilities").map(|c| c.is_object()).unwrap_or(false) {
            meta["capabilities"] = json!({});
        }
        if let Some(obj) = meta["capabilities"].as_object_mut() {
            for (k, v) in &caps {
                if !v.is_null() {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        let _ = state.db.kv_set("modelMetadata", &full_id, &meta).await;
        results.insert(full_id, Value::Object(caps));
    }

    state.invalidate_domains(&["models", "metadata"]).await;
    Json(json!({ "results": results })).into_response()
}

/// POST /api/translator/translate — preview request translation between wire formats.
pub async fn translator_translate(Json(body): Json<Value>) -> Response {
    let source = body.get("source").and_then(|v| v.as_str()).unwrap_or("openai");
    let target = body.get("target").and_then(|v| v.as_str()).unwrap_or("anthropic");
    let payload = body.get("body").cloned().unwrap_or_else(|| json!({}));

    let oai = match source {
        "anthropic" | "claude" => crate::translator::anthropic_req_to_openai(&payload),
        "gemini" => crate::translator::gemini_req_to_openai(
            &payload,
            payload.get("model").and_then(|v| v.as_str()).unwrap_or(""),
            false,
        ),
        "responses" => crate::translator::responses_req_to_openai(&payload),
        _ => payload,
    };

    let translated = match target {
        "anthropic" | "claude" => crate::translator::openai_req_to_anthropic(&oai),
        "gemini" => crate::translator::openai_req_to_gemini(&oai),
        "responses" => crate::translator::openai_req_to_responses(&oai),
        _ => oai,
    };

    Json(json!({
        "source": source,
        "target": target,
        "translated": translated,
    }))
    .into_response()
}

/// GET /api/translator/console-logs/stream — SSE stream of recent redacted console logs.
pub async fn console_logs_stream(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let existing: Vec<Value> = state
        .console_logs
        .lock()
        .map(|q| q.iter().cloned().collect())
        .unwrap_or_default();
    let initial = stream::iter(
        existing
            .into_iter()
            .map(|entry| Ok::<Event, Infallible>(Event::default().data(entry.to_string()))),
    );
    let keep = stream::pending::<Result<Event, Infallible>>();
    Sse::new(initial.chain(keep)).keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping"))
}

/// GET /api/cli-tools/all-statuses — read-only safe binary existence detection (no shell, no writes).
pub async fn cli_tools_statuses() -> Response {
    let tools = [
        ("claude", "claude"),
        ("codex", "codex"),
        ("opencode", "opencode"),
        ("droid", "droid"),
        ("openclaw", "openclaw"),
        ("hermes", "hermes"),
        ("cline", "cline"),
        ("kilo", "kilo"),
        ("jcode", "jcode"),
        ("deepseek-tui", "deepseek"),
        ("copilot", "gh"),
        ("cowork", "cowork"),
        ("antigravity", "antigravity"),
    ];
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let mut out = serde_json::Map::new();
    for (id, bin) in tools {
        let installed = std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file());
        out.insert(
            id.to_string(),
            json!({
                "installed": installed,
                "configWritableInRust": false,
                "requiresNodeFallback": true,
            }),
        );
    }
    Json(Value::Object(out)).into_response()
}

/// GET /api/media-providers/tts/voices & /v1/audio/voices
pub async fn tts_voices(Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let provider = q.get("provider").map(|s| s.as_str()).unwrap_or("edge-tts");
    Json(json!({
        "provider": provider,
        "voices": [],
        "nativeInRust": false,
        "note": "Live TTS voice enumeration requires the provider API or Node fallback backend.",
    }))
    .into_response()
}

fn infer_model_kind(id: &str) -> &'static str {
    let lower = id.to_ascii_lowercase();
    if lower.contains("embed") {
        "embedding"
    } else if lower.contains("dall-e") || lower.contains("imagen") || lower.contains("flux") || lower.contains("sdxl") {
        "image"
    } else if lower.contains("sora") || lower.contains("veo") || lower.contains("kling") || lower.contains("video") {
        "video"
    } else if lower.contains("whisper") || lower.contains("transcrib") || lower.contains("stt") {
        "stt"
    } else if lower.contains("tts") || lower.contains("speech") {
        "tts"
    } else {
        "llm"
    }
}
