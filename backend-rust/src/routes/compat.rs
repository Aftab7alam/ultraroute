use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Duration;

/// POST /v1/messages & /api/v1/messages — full Anthropic Messages API adapter
/// with tool_use/tool_result, images, thinking, and chunk-boundary-safe SSE translation.
pub async fn anthropic_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "model is required" } })),
        )
            .into_response();
    }

    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let oai = crate::translator::anthropic_req_to_openai(&body);

    let internal_url = format!("http://127.0.0.1:{}/v1/chat/completions", state.config.port);
    let mut req = state
        .stream_client
        .post(&internal_url)
        .header("x-9r-cli-token", &state.cli_token)
        .json(&oai);
    if let Some(auth) = headers.get(header::AUTHORIZATION) {
        req = req.header(header::AUTHORIZATION, auth);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "type": "error", "error": { "type": "api_error", "message": redact_secrets(&e.to_string()) } })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let err_val: Value = resp
            .json()
            .await
            .unwrap_or_else(|_| json!({ "error": { "message": "Upstream error" } }));
        let msg = err_val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|v| v.as_str())
            .unwrap_or("Upstream error");
        return (
            status,
            Json(json!({ "type": "error", "error": { "type": "api_error", "message": redact_secrets(msg) } })),
        )
            .into_response();
    }

    if stream {
        let translated = crate::translator::openai_sse_to_anthropic_sse(resp.bytes_stream(), model);
        let mut out = Response::new(Body::from_stream(translated));
        out.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
        out.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        out.headers_mut()
            .insert("x-ultraroute-backend", HeaderValue::from_static("rust"));
        return out;
    }

    let oai_resp: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    Json(crate::translator::openai_resp_to_anthropic(&oai_resp, &model)).into_response()
}

/// POST /v1/responses & /api/v1/responses — OpenAI Responses API adapter
/// supporting both non-streaming JSON and SSE streaming events.
pub async fn openai_responses(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "model is required" } })),
        )
            .into_response();
    }
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let oai = crate::translator::responses_req_to_openai(&body);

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
        let translated = crate::translator::openai_sse_to_responses_sse(resp.bytes_stream(), model);
        let mut out = Response::new(Body::from_stream(translated));
        out.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
        out.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        out.headers_mut()
            .insert("x-ultraroute-backend", HeaderValue::from_static("rust"));
        return out;
    }

    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    Json(crate::translator::openai_resp_to_responses(&data, &model)).into_response()
}

/// POST /api/dashboard/chat/completions — playground endpoint backed by internal router.
pub async fn dashboard_chat(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", state.config.port);
    let is_stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let resp = match state
        .stream_client
        .post(&url)
        .header("x-9r-cli-token", &state.cli_token)
        .json(&body)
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
    if is_stream {
        let s = resp.bytes_stream().map(|c| c.map_err(|e| std::io::Error::other(e.to_string())));
        let mut out = Response::new(Body::from_stream(s));
        *out.status_mut() = status;
        out.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
        out.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return out;
    }
    let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    (status, Json(val)).into_response()
}

#[derive(Deserialize, Default)]
pub struct ChartQuery {
    period: Option<String>,
}

/// GET /api/usage/chart?period=today|24h|7d|30d|60d
pub async fn usage_chart(State(state): State<AppState>, Query(q): Query<ChartQuery>) -> Response {
    let period = q.period.as_deref().unwrap_or("7d");
    let hours: i64 = match period {
        "today" | "24h" => 24,
        "7d" => 24 * 7,
        "30d" => 24 * 30,
        "60d" => 24 * 60,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid period" })),
            )
                .into_response();
        }
    };
    let cutoff = chrono::Utc::now() - chrono::Duration::hours(hours);
    let cutoff_iso = cutoff.to_rfc3339();
    let by_hour = hours <= 24;
    let rows = state
        .db
        .list_usage_since(Some(&cutoff_iso), 5000)
        .await
        .unwrap_or_default();
    let mut buckets: BTreeMap<String, (u64, u64, u64, f64)> = BTreeMap::new();
    for r in rows {
        let ts_str = r.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) else {
            continue;
        };
        let utc = dt.with_timezone(&chrono::Utc);
        if utc < cutoff {
            continue;
        }
        let bucket = if by_hour {
            utc.format("%Y-%m-%dT%H:00").to_string()
        } else {
            utc.format("%Y-%m-%d").to_string()
        };
        let entry = buckets.entry(bucket).or_insert((0, 0, 0, 0.0));
        entry.0 += 1;
        entry.1 += r.get("promptTokens").and_then(|v| v.as_u64()).unwrap_or(0);
        entry.2 += r.get("completionTokens").and_then(|v| v.as_u64()).unwrap_or(0);
        entry.3 += r.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
    }

    let points: Vec<Value> = buckets
        .into_iter()
        .map(|(label, (requests, prompt_tokens, completion_tokens, cost))| {
            json!({
                "label": label,
                "requests": requests,
                "promptTokens": prompt_tokens,
                "completionTokens": completion_tokens,
                "totalTokens": prompt_tokens + completion_tokens,
                "cost": cost,
            })
        })
        .collect();
    Json(json!({ "period": period, "points": points })).into_response()
}

/// GET /api/usage/stream — live SSE usage event stream.
pub async fn usage_stream(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let initial = stream::once(async {
        Ok::<Event, Infallible>(Event::default().event("ready").data("{}"))
    });
    let rx = state.usage_events_tx.subscribe();
    let live = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    return Some((Ok::<Event, Infallible>(Event::default().data(ev.to_string())), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(initial.chain(live)).keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping"))
}

/// POST /api/settings/proxy-test — SSRF-guarded outbound proxy URL probe.
pub async fn proxy_test(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let proxy_url = body.get("proxyUrl").and_then(|v| v.as_str()).unwrap_or("").trim();
    if proxy_url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "proxyUrl is required" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_external_url(proxy_url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": msg }))).into_response();
    }
    let proxy = match reqwest::Proxy::all(proxy_url) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "Invalid proxy URL format" })),
            )
                .into_response();
        }
    };
    let client = match reqwest::Client::builder()
        .proxy(proxy)
        .timeout(Duration::from_secs(8))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "Could not build proxy client" })),
            )
                .into_response();
        }
    };
    match client.get("https://api.ipify.org?format=json").send().await {
        Ok(r) if r.status().is_success() => {
            let data: Value = r.json().await.unwrap_or_else(|_| json!({}));
            Json(json!({ "ok": true, "ip": data.get("ip").cloned().unwrap_or(Value::Null) })).into_response()
        }
        Ok(r) => Json(json!({ "ok": false, "error": format!("HTTP {}", r.status().as_u16()) })).into_response(),
        Err(e) => Json(json!({ "ok": false, "error": redact_secrets(&e.to_string()) })).into_response(),
    }
}

/// GET /api/translator/console-logs
pub async fn console_logs(State(state): State<AppState>) -> Response {
    let logs: Vec<Value> = state
        .console_logs
        .lock()
        .map(|q| q.iter().cloned().collect())
        .unwrap_or_default();
    Json(json!({ "logs": logs })).into_response()
}

/// GET /api/tunnel/status — honest status when running Rust without tunnel CLI sidecar.
pub async fn tunnel_status() -> Response {
    Json(json!({
        "enabled": false,
        "running": false,
        "url": null,
        "supported": false,
        "backend": "rust",
    }))
    .into_response()
}
