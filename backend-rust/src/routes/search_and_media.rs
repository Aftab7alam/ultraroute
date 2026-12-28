//! Native Rust handlers for:
//! - POST /v1/search (10 dedicated search providers, SSRF-guarded, unified normalization)
//! - GET/HEAD /api/media-proxy (domain-allowlisted CDN proxy with Range forwarding)
//! - GET /api/media-providers/tts/voices (real HTTP voice listing for ElevenLabs & catalog)
//! - GET /api/usage/{connectionId}
//! - POST /api/models/metadata/refresh
//! - POST /api/providers/{id}/test-models

use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MEDIA_ALLOWED_DOMAINS: &[&str] = &[
    "storage.googleapis.com",
    "storage.cloud.google.com",
    "cdn.weavy.ai",
    "media.weavy.ai",
    "weavy.ai",
    "fal.media",
    "v3b.fal.media",
    "v2.fal.media",
    "fal-cdn.co",
    "replicate.delivery",
    "pbxt.replicate.delivery",
    "replicate.com",
    "cloudflare-ipfs.com",
    "runway.ml",
    "runwayml.com",
    "kling.kuaishou.com",
    "api.kling.ai",
    "klingai.com",
    "hailuoai.com",
    "minimaxi.com",
    "oaidalleapiprodscus.blob.core.windows.net",
    "cdn.openai.com",
    "images.openai.com",
];

fn is_allowed_media_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else { return false };
    if !matches!(parsed.scheme(), "https" | "http") {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    MEDIA_ALLOWED_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// GET / HEAD /api/media-proxy?url=<encoded_url>
pub async fn media_proxy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(raw) = q.get("url").map(String::as_str).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing url param" })),
        )
            .into_response();
    };
    if !is_allowed_media_url(raw) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Domain not allowed" })),
        )
            .into_response();
    }
    if validate_external_url(raw, state.config.allow_private_upstreams).is_err() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Blocked URL" })),
        )
            .into_response();
    }

    let mut req = state.stream_client.get(raw);
    if let Some(range) = headers.get(header::RANGE) {
        req = req.header(header::RANGE, range);
    }
    match req.send().await {
        Ok(up) => {
            let st = StatusCode::from_u16(up.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            if !st.is_success() && st != StatusCode::PARTIAL_CONTENT {
                return st.into_response();
            }
            let ct = up
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("video/mp4"));
            let cl = up.headers().get(header::CONTENT_LENGTH).cloned();
            let cr = up.headers().get(header::CONTENT_RANGE).cloned();
            let ar = up
                .headers()
                .get(header::ACCEPT_RANGES)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("bytes"));
            let body = Body::from_stream(
                up.bytes_stream()
                    .map(|c| c.map_err(|e| std::io::Error::other(e.to_string()))),
            );
            let mut resp = Response::new(body);
            *resp.status_mut() = st;
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
            resp.headers_mut().insert(header::ACCEPT_RANGES, ar);
            resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
            if let Some(v) = cl {
                resp.headers_mut().insert(header::CONTENT_LENGTH, v);
            }
            if let Some(v) = cr {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            resp
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "Upstream fetch failed" })),
        )
            .into_response(),
    }
}

// ============================================================================
// SEARCH (/v1/search)
// ============================================================================

fn sanitize_query(raw: &str) -> Result<String, &'static str> {
    if raw.chars().any(|c| matches!(c as u32, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F)) {
        return Err("Query contains invalid control characters");
    }
    let clean = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return Err("Query is empty after normalization");
    }
    Ok(clean)
}

fn make_search_result(provider: &str, title: &str, url: &str, snippet: &str, idx: usize, published_at: Option<&str>, score: Option<f64>) -> Value {
    let display_url = if url.is_empty() {
        Value::Null
    } else {
        let stripped = url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_start_matches("www.");
        Value::String(stripped.split('?').next().unwrap_or(stripped).to_string())
    };
    json!({
        "title": title,
        "url": url,
        "display_url": display_url,
        "snippet": snippet,
        "position": idx + 1,
        "score": score.map(|s| s.clamp(0.0, 1.0)),
        "published_at": published_at,
        "favicon_url": null,
        "content": null,
        "metadata": { "author": null, "language": null, "source_type": null, "image_url": null },
        "citation": { "provider": provider, "retrieved_at": chrono::Utc::now().to_rfc3339(), "rank": idx + 1 },
        "provider_raw": null,
    })
}

fn normalize_search(provider: &str, data: &Value, search_type: &str) -> Vec<Value> {
    let mut out = Vec::new();
    match provider {
        "serper" => {
            let key = if search_type == "news" { "news" } else { "organic" };
            if let Some(items) = data.get(key).and_then(|v| v.as_array()) {
                for (i, item) in items.iter().enumerate() {
                    out.push(make_search_result(
                        provider,
                        item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("link").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("snippet").or_else(|| item.get("description")).and_then(|v| v.as_str()).unwrap_or(""),
                        i,
                        item.get("date").and_then(|v| v.as_str()),
                        None,
                    ));
                }
            }
        }
        "brave-search" => {
            let c = if search_type == "news" { data.get("news").unwrap_or(data) } else { data.get("web").unwrap_or(data) };
            if let Some(items) = c.get("results").and_then(|v| v.as_array()) {
                for (i, item) in items.iter().enumerate() {
                    out.push(make_search_result(
                        provider,
                        item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                        i,
                        item.get("page_age").or_else(|| item.get("age")).and_then(|v| v.as_str()),
                        None,
                    ));
                }
            }
        }
        "google-pse" => {
            if let Some(items) = data.get("items").and_then(|v| v.as_array()) {
                for (i, item) in items.iter().enumerate() {
                    out.push(make_search_result(
                        provider,
                        item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("link").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("snippet").and_then(|v| v.as_str()).unwrap_or(""),
                        i,
                        None,
                        None,
                    ));
                }
            }
        }
        "searchapi" => {
            let items = data
                .get("organic_results")
                .or_else(|| data.get("top_stories"))
                .and_then(|v| v.as_array());
            if let Some(arr) = items {
                for (i, item) in arr.iter().enumerate() {
                    out.push(make_search_result(
                        provider,
                        item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("link").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("snippet").and_then(|v| v.as_str()).unwrap_or(""),
                        i,
                        item.get("date").and_then(|v| v.as_str()),
                        None,
                    ));
                }
            }
        }
        "youcom" => {
            let key = if search_type == "news" { "news" } else { "web" };
            if let Some(items) = data.get("results").and_then(|r| r.get(key)).and_then(|v| v.as_array()) {
                for (i, item) in items.iter().enumerate() {
                    let snip = item
                        .get("snippets")
                        .and_then(|s| s.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("description").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    out.push(make_search_result(
                        provider,
                        item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                        snip,
                        i,
                        item.get("page_age").and_then(|v| v.as_str()),
                        None,
                    ));
                }
            }
        }
        _ => {
            // exa, tavily, perplexity, linkup, searxng all use `results` array
            if let Some(items) = data.get("results").and_then(|v| v.as_array()) {
                for (i, item) in items.iter().enumerate() {
                    let snippet = item
                        .get("snippet")
                        .or_else(|| item.get("content"))
                        .and_then(|v| v.as_str())
                        .or_else(|| {
                            item.get("highlights")
                                .and_then(|h| h.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_str())
                        })
                        .or_else(|| item.get("text").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    out.push(make_search_result(
                        provider,
                        item.get("title").or_else(|| item.get("name")).and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                        snippet,
                        i,
                        item.get("published_date")
                            .or_else(|| item.get("publishedDate"))
                            .or_else(|| item.get("date"))
                            .and_then(|v| v.as_str()),
                        item.get("score").and_then(|v| v.as_f64()),
                    ));
                }
            }
        }
    }
    out
}

fn search_provider_default_url(provider: &str) -> Option<&'static str> {
    match provider {
        "serper" => Some("https://google.serper.dev"),
        "brave-search" => Some("https://api.search.brave.com/res/v1"),
        "perplexity" => Some("https://api.perplexity.ai/search"),
        "exa" => Some("https://api.exa.ai/search"),
        "tavily" => Some("https://api.tavily.com/search"),
        "google-pse" => Some("https://www.googleapis.com/customsearch/v1"),
        "linkup" => Some("https://api.linkup.so/v1/search"),
        "searchapi" => Some("https://www.searchapi.io/api/v1/search"),
        "youcom" => Some("https://api.ydc-index.io/v1/search"),
        "searxng" => Some("http://localhost:8080/search"),
        _ => None,
    }
}

/// POST /v1/search — native Rust web search across all 10 dedicated providers.
pub async fn web_search(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let provider_raw = body
        .get("provider")
        .or_else(|| body.get("model"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if provider_raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "Missing required field: provider (or model)", "code": 400 } })),
        )
            .into_response();
    }
    let query_raw = body.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let query = match sanitize_query(query_raw) {
        Ok(q) => q,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "message": msg, "code": 400 } })),
            )
                .into_response();
        }
    };
    let provider_id = state.registry.normalize_id(provider_raw);
    let Some(default_url) = search_provider_default_url(&provider_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": format!("Provider {provider_id} does not support web search"), "code": 400 } })),
        )
            .into_response();
    };

    let search_type = body.get("search_type").and_then(|v| v.as_str()).unwrap_or("web");
    let max_results = body.get("max_results").and_then(|v| v.as_u64()).unwrap_or(5).clamp(1, 50) as usize;
    let is_no_auth = provider_id == "searxng";

    let (token, psd) = if is_no_auth {
        (None, Value::Null)
    } else {
        let conns = state.db.list_connections().await.unwrap_or_default();
        let active = conns
            .into_iter()
            .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some(provider_id.as_str()))
            .find(|c| c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true));
        let Some(conn) = active else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "message": format!("No credentials for provider: {provider_id}"), "code": 400 } })),
            )
                .into_response();
        };
        let key = conn
            .get("apiKey")
            .or_else(|| conn.get("accessToken"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let p = conn.get("providerSpecificData").cloned().unwrap_or(Value::Null);
        (key, p)
    };

    let override_base = body
        .get("provider_options")
        .and_then(|p| p.get("baseUrl"))
        .or_else(|| psd.get("baseUrl"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let base_url = override_base.unwrap_or(default_url).trim_end_matches('/');

    if let Err(msg) = validate_external_url(base_url, state.config.allow_private_upstreams) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": msg, "code": 400 } })),
        )
            .into_response();
    }

    let tok = token.as_deref().unwrap_or("");
    let start = Instant::now();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap_or_else(|_| state.http_client.clone());

    let req = match provider_id.as_str() {
        "serper" => {
            let ep = if search_type == "news" { "/news" } else { "/search" };
            client
                .post(format!("{base_url}{ep}"))
                .header("x-api-key", tok)
                .json(&json!({ "q": query, "num": max_results }))
        }
        "brave-search" => {
            let ep = if search_type == "news" { "/news/search" } else { "/web/search" };
            client
                .get(format!("{base_url}{ep}"))
                .query(&[("q", query.as_str()), ("count", &max_results.to_string())])
                .header("x-subscription-token", tok)
                .header("accept", "application/json")
        }
        "perplexity" => client
            .post(base_url)
            .bearer_auth(tok)
            .json(&json!({ "query": query, "max_results": max_results })),
        "exa" => client
            .post(base_url)
            .header("x-api-key", tok)
            .json(&json!({ "query": query, "numResults": max_results, "type": "auto", "text": true, "highlights": true })),
        "tavily" => client
            .post(base_url)
            .bearer_auth(tok)
            .json(&json!({ "query": query, "max_results": max_results, "topic": if search_type == "news" { "news" } else { "general" } })),
        "linkup" => client
            .post(base_url)
            .bearer_auth(tok)
            .json(&json!({ "q": query, "depth": "standard", "outputType": "searchResults", "maxResults": max_results })),
        "google-pse" => {
            let cx = body
                .get("provider_options")
                .and_then(|p| p.get("cx"))
                .or_else(|| psd.get("cx"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if cx.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "message": "Google Programmable Search requires both apiKey and cx", "code": 400 } })),
                )
                    .into_response();
            }
            client
                .get(base_url)
                .query(&[("key", tok), ("cx", cx), ("q", query.as_str()), ("num", &max_results.min(10).to_string())])
        }
        "searchapi" => client
            .get(base_url)
            .query(&[("engine", if search_type == "news" { "google_news" } else { "google" }), ("q", query.as_str()), ("api_key", tok)]),
        "youcom" => client
            .get(base_url)
            .query(&[("query", query.as_str()), ("count", &max_results.to_string())])
            .header("x-api-key", tok),
        "searxng" => {
            let url = if base_url.ends_with("/search") {
                base_url.to_string()
            } else {
                format!("{base_url}/search")
            };
            client
                .get(url)
                .query(&[("q", query.as_str()), ("format", "json"), ("categories", if search_type == "news" { "news" } else { "general" })])
        }
        _ => unreachable!(),
    };

    match req.send().await {
        Ok(resp) => {
            let st = resp.status().as_u16();
            if !(200..300).contains(&st) {
                let err_txt = resp.text().await.unwrap_or_default();
                let safe_err = redact_secrets(&err_txt.chars().take(240).collect::<String>());
                return (
                    StatusCode::from_u16(st).unwrap_or(StatusCode::BAD_GATEWAY),
                    Json(json!({ "error": { "message": format!("{provider_id} returned {st}: {safe_err}"), "code": st } })),
                )
                    .into_response();
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            let mut results = normalize_search(&provider_id, &data, search_type);
            let total_avail = results.len();
            results.truncate(max_results);
            let duration_ms = start.elapsed().as_millis() as u64;
            Json(json!({
                "provider": provider_id,
                "query": query,
                "results": results,
                "answer": null,
                "usage": { "queries_used": 1, "search_cost_usd": 0 },
                "metrics": { "response_time_ms": duration_ms, "upstream_latency_ms": duration_ms, "total_results_available": total_avail },
                "errors": []
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": { "message": format!("{provider_id} error: {}", redact_secrets(&e.to_string())), "code": 502 } })),
        )
            .into_response(),
    }
}

// ============================================================================
// TTS VOICES (/api/media-providers/tts/voices)
// ============================================================================

pub async fn tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = q.get("provider").map(String::as_str).unwrap_or("edge-tts");
    let lang_filter = q.get("lang").map(String::as_str);

    let voices: Vec<Value> = match provider {
        "elevenlabs" => {
            let api_key = match q.get("apiKey").filter(|s| !s.is_empty()).cloned() {
                Some(k) => Some(k),
                None => state
                    .db
                    .list_connections()
                    .await
                    .ok()
                    .and_then(|cs| {
                        cs.into_iter()
                            .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some("elevenlabs"))
                            .find_map(|c| c.get("apiKey").and_then(|v| v.as_str()).map(String::from))
                    }),
            };
            let Some(key) = api_key else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "ElevenLabs API key required" })),
                )
                    .into_response();
            };
            let resp = state
                .http_client
                .get("https://api.elevenlabs.io/v1/voices")
                .header("xi-api-key", key)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
                    body.get("voices")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|v| {
                                    let locale = v.get("labels").and_then(|l| l.get("language")).and_then(|x| x.as_str()).unwrap_or("en");
                                    let lang = locale.split('-').next().unwrap_or("en");
                                    json!({
                                        "id": v.get("voice_id").and_then(|x| x.as_str()).unwrap_or(""),
                                        "name": v.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                                        "locale": locale,
                                        "lang": lang,
                                        "country": "",
                                        "countryName": "",
                                        "langName": lang,
                                        "gender": v.get("labels").and_then(|l| l.get("gender")).and_then(|x| x.as_str()).unwrap_or(""),
                                        "category": v.get("category").cloned().unwrap_or(Value::Null),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                }
                _ => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": "Failed to fetch ElevenLabs voices" })),
                    )
                        .into_response();
                }
            }
        }
        "edge-tts" => {
            vec![
                json!({ "id": "en-US-AriaNeural", "name": "Aria (en-US)", "locale": "en-US", "lang": "en", "country": "US", "countryName": "United States", "langName": "English", "gender": "Female" }),
                json!({ "id": "en-US-GuyNeural", "name": "Guy (en-US)", "locale": "en-US", "lang": "en", "country": "US", "countryName": "United States", "langName": "English", "gender": "Male" }),
                json!({ "id": "en-GB-SoniaNeural", "name": "Sonia (en-GB)", "locale": "en-GB", "lang": "en", "country": "GB", "countryName": "United Kingdom", "langName": "English", "gender": "Female" }),
                json!({ "id": "fr-FR-DeniseNeural", "name": "Denise (fr-FR)", "locale": "fr-FR", "lang": "fr", "country": "FR", "countryName": "France", "langName": "French", "gender": "Female" }),
                json!({ "id": "de-DE-KatjaNeural", "name": "Katja (de-DE)", "locale": "de-DE", "lang": "de", "country": "DE", "countryName": "Germany", "langName": "German", "gender": "Female" }),
                json!({ "id": "es-ES-ElviraNeural", "name": "Elvira (es-ES)", "locale": "es-ES", "lang": "es", "country": "ES", "countryName": "Spain", "langName": "Spanish", "gender": "Female" }),
                json!({ "id": "ja-JP-NanamiNeural", "name": "Nanami (ja-JP)", "locale": "ja-JP", "lang": "ja", "country": "JP", "countryName": "Japan", "langName": "Japanese", "gender": "Female" }),
                json!({ "id": "zh-CN-XiaoxiaoNeural", "name": "Xiaoxiao (zh-CN)", "locale": "zh-CN", "lang": "zh", "country": "CN", "countryName": "China", "langName": "Chinese", "gender": "Female" }),
            ]
        }
        "openai" => {
            vec!["alloy", "ash", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer"]
                .into_iter()
                .map(|id| json!({ "id": id, "name": id, "locale": "en-US", "lang": "en", "country": "US", "countryName": "United States", "langName": "English", "gender": "" }))
                .collect()
        }
        "deepgram" | "minimax" | "inworld" | "gemini" => {
            vec![]
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Provider '{provider}' does not support voice listing") })),
            )
                .into_response();
        }
    };

    let filtered: Vec<Value> = voices
        .into_iter()
        .filter(|v| {
            lang_filter
                .map(|lf| v.get("lang").and_then(|x| x.as_str()) == Some(lf))
                .unwrap_or(true)
        })
        .collect();

    let mut by_lang: serde_json::Map<String, Value> = serde_json::Map::new();
    for v in &filtered {
        let code = v.get("lang").and_then(|x| x.as_str()).unwrap_or("en").to_string();
        let name = v.get("langName").and_then(|x| x.as_str()).unwrap_or(&code).to_string();
        let entry = by_lang
            .entry(code.clone())
            .or_insert_with(|| json!({ "code": code, "name": name, "voices": [] }));
        if let Some(arr) = entry.get_mut("voices").and_then(|x| x.as_array_mut()) {
            arr.push(v.clone());
        }
    }
    let languages: Vec<Value> = by_lang.values().cloned().collect();
    Json(json!({ "voices": filtered, "languages": languages, "byLang": by_lang })).into_response()
}

async fn find_active_tts_conn(state: &AppState, provider: &str) -> Option<(String, Option<String>)> {
    let conns = state.db.list_connections().await.ok()?;
    conns
        .into_iter()
        .filter(|c| c.get("provider").and_then(|v| v.as_str()) == Some(provider))
        .filter(|c| c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true))
        .find_map(|c| {
            let key = c
                .get("apiKey")
                .or_else(|| c.get("accessToken"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)?;
            let base = c
                .get("providerSpecificData")
                .and_then(|p| p.get("baseUrl"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            Some((key, base))
        })
}

fn finalize_voice_groups(by_lang: &serde_json::Map<String, Value>, lang_filter: Option<&str>) -> Response {
    if let Some(lf) = lang_filter {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return Json(json!({ "voices": voices })).into_response();
    }
    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let ac = a.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let bc = b.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if ac == "Custom" {
            std::cmp::Ordering::Greater
        } else if bc == "Custom" {
            std::cmp::Ordering::Less
        } else {
            let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            an.cmp(bn)
        }
    });
    Json(json!({ "languages": languages, "byLang": by_lang })).into_response()
}

fn push_voice_to_group(by_lang: &mut serde_json::Map<String, Value>, code: &str, voice: Value) {
    let vid = voice.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let entry = by_lang
        .entry(code.to_string())
        .or_insert_with(|| json!({ "code": code, "name": code, "voices": [] }));
    if let Some(arr) = entry.get_mut("voices").and_then(|v| v.as_array_mut()) {
        if !arr.iter().any(|x| x.get("id").and_then(|v| v.as_str()) == Some(vid.as_str())) {
            arr.push(voice);
        }
    }
}

/// GET /api/media-providers/tts/deepgram/voices
pub async fn tts_deepgram_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some((api_key, base_override)) = find_active_tts_conn(&state, "deepgram").await else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "No Deepgram connection found" }))).into_response();
    };
    let url = base_override
        .map(|b| format!("{}/models", b.trim_end_matches('/')))
        .unwrap_or_else(|| "https://api.deepgram.com/v1/models".to_string());
    if let Err(msg) = validate_external_url(&url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let resp = state
        .http_client
        .get(&url)
        .header("authorization", format!("Token {api_key}"))
        .timeout(Duration::from_secs(12))
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => {
            let data: Value = r.json().await.unwrap_or_else(|_| json!({}));
            let mut by_lang = serde_json::Map::new();
            for m in data.get("tts").and_then(|v| v.as_array()).into_iter().flatten() {
                let canon = m.get("canonical_name").and_then(|v| v.as_str()).unwrap_or("");
                let name = m.get("name").and_then(|v| v.as_str()).unwrap_or(canon);
                let voice_id = if canon.is_empty() { name } else { canon };
                if voice_id.is_empty() {
                    continue;
                }
                let langs: Vec<String> = m
                    .get("languages")
                    .and_then(|v| v.as_array())
                    .filter(|a| !a.is_empty())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_else(|| vec![canon.rsplit('-').next().filter(|s| !s.is_empty()).unwrap_or("en").to_string()]);
                let gender = m
                    .get("metadata")
                    .and_then(|md| md.get("tags"))
                    .and_then(|t| t.as_array())
                    .and_then(|arr| arr.iter().filter_map(|v| v.as_str()).find(|s| *s == "masculine" || *s == "feminine"))
                    .unwrap_or("");
                for code in langs {
                    push_voice_to_group(
                        &mut by_lang,
                        &code,
                        json!({ "id": voice_id, "name": name, "gender": gender, "lang": code }),
                    );
                }
            }
            finalize_voice_groups(&by_lang, q.get("lang").map(String::as_str))
        }
        Ok(r) => {
            let st = r.status().as_u16();
            let txt = r.text().await.unwrap_or_default();
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("Deepgram API {st}: {}", redact_secrets(&txt)) }))).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    }
}

/// GET /api/media-providers/tts/elevenlabs/voices
pub async fn tts_elevenlabs_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some((api_key, base_override)) = find_active_tts_conn(&state, "elevenlabs").await else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "No ElevenLabs connection found" }))).into_response();
    };
    let url = base_override
        .map(|b| format!("{}/voices", b.trim_end_matches('/')))
        .unwrap_or_else(|| "https://api.elevenlabs.io/v1/voices".to_string());
    if let Err(msg) = validate_external_url(&url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let resp = state
        .http_client
        .get(&url)
        .header("xi-api-key", api_key)
        .timeout(Duration::from_secs(12))
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => {
            let data: Value = r.json().await.unwrap_or_else(|_| json!({}));
            let mut by_lang = serde_json::Map::new();
            for v in data.get("voices").and_then(|v| v.as_array()).into_iter().flatten() {
                let id = v.get("voice_id").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    continue;
                }
                let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(id);
                let gender = v.get("labels").and_then(|l| l.get("gender")).and_then(|x| x.as_str()).unwrap_or("");
                let free = v.get("category").and_then(|c| c.as_str()) == Some("premade")
                    || v.get("is_owner").and_then(|b| b.as_bool()) == Some(true);
                let primary = v.get("labels").and_then(|l| l.get("language")).and_then(|x| x.as_str()).unwrap_or("en");
                let make_obj = |code: &str| {
                    json!({
                        "id": id,
                        "name": name,
                        "gender": gender,
                        "lang": code,
                        "free_users_allowed": free,
                    })
                };
                push_voice_to_group(&mut by_lang, primary, make_obj(primary));
                for vl in v.get("verified_languages").and_then(|a| a.as_array()).into_iter().flatten() {
                    if let Some(code) = vl.get("language").and_then(|x| x.as_str()).filter(|c| *c != primary) {
                        push_voice_to_group(&mut by_lang, code, make_obj(code));
                    }
                }
            }
            finalize_voice_groups(&by_lang, q.get("lang").map(String::as_str))
        }
        Ok(r) => {
            let st = r.status().as_u16();
            let txt = r.text().await.unwrap_or_default();
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("ElevenLabs API {st}: {}", redact_secrets(&txt)) }))).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    }
}

/// GET /api/media-providers/tts/inworld/voices
pub async fn tts_inworld_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some((api_key, base_override)) = find_active_tts_conn(&state, "inworld").await else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "No Inworld connection found" }))).into_response();
    };
    let url = base_override
        .map(|b| format!("{}/tts/v1/voices", b.trim_end_matches('/')))
        .unwrap_or_else(|| "https://api.inworld.ai/tts/v1/voices".to_string());
    if let Err(msg) = validate_external_url(&url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let resp = state
        .http_client
        .get(&url)
        .header("authorization", format!("Basic {api_key}"))
        .timeout(Duration::from_secs(12))
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => {
            let data: Value = r.json().await.unwrap_or_else(|_| json!({}));
            let mut by_lang = serde_json::Map::new();
            for v in data.get("voices").and_then(|v| v.as_array()).into_iter().flatten() {
                let id = v.get("voiceId").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    continue;
                }
                let name = v.get("displayName").and_then(|x| x.as_str()).unwrap_or(id);
                let gender = v.get("gender").and_then(|x| x.as_str()).unwrap_or("");
                let langs: Vec<String> = v
                    .get("languages")
                    .and_then(|a| a.as_array())
                    .filter(|a| !a.is_empty())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_else(|| vec!["en".to_string()]);
                for code in langs {
                    push_voice_to_group(
                        &mut by_lang,
                        &code,
                        json!({ "id": id, "name": name, "gender": gender, "lang": code }),
                    );
                }
            }
            finalize_voice_groups(&by_lang, q.get("lang").map(String::as_str))
        }
        Ok(r) => {
            let st = r.status().as_u16();
            let txt = r.text().await.unwrap_or_default();
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("Inworld API {st}: {}", redact_secrets(&txt)) }))).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    }
}

/// GET /api/media-providers/tts/minimax/voices
pub async fn tts_minimax_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = if q.get("provider").map(String::as_str) == Some("minimax-cn") {
        "minimax-cn"
    } else {
        "minimax"
    };
    let voice_type = q.get("voice_type").map(String::as_str).unwrap_or("all");
    let Some((api_key, base_override)) = find_active_tts_conn(&state, provider).await else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("No {provider} connection found") }))).into_response();
    };
    let url = base_override
        .map(|b| format!("{}/get_voice", b.trim_end_matches('/')))
        .unwrap_or_else(|| {
            if provider == "minimax-cn" {
                "https://api.minimaxi.com/v1/get_voice".to_string()
            } else {
                "https://api.minimax.io/v1/get_voice".to_string()
            }
        });
    if let Err(msg) = validate_external_url(&url, state.config.allow_private_upstreams) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }
    let resp = state
        .http_client
        .post(&url)
        .bearer_auth(api_key)
        .json(&json!({ "voice_type": voice_type }))
        .timeout(Duration::from_secs(12))
        .send()
        .await;
    match resp {
        Ok(r) => {
            let st = r.status().as_u16();
            let raw = r.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
            let base_resp = data.get("base_resp").or_else(|| data.get("baseResp")).cloned().unwrap_or_else(|| json!({}));
            let mm_code = base_resp
                .get("status_code")
                .or_else(|| base_resp.get("statusCode"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let mm_msg = base_resp
                .get("status_msg")
                .or_else(|| base_resp.get("statusMsg"))
                .or_else(|| data.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if st >= 400 {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("MiniMax API {st}: {}", redact_secrets(if mm_msg.is_empty() { &raw } else { mm_msg })) })),
                )
                    .into_response();
            }
            if mm_code != 0 {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": if mm_msg.is_empty() { "MiniMax voice API error" } else { mm_msg } })),
                )
                    .into_response();
            }
            let mut by_lang = serde_json::Map::new();
            for (group_key, label) in [
                ("system_voice", "System"),
                ("voice_cloning", "Cloned"),
                ("voice_generation", "Generated"),
                ("music_generation", "Music"),
            ] {
                for item in data.get(group_key).and_then(|v| v.as_array()).into_iter().flatten() {
                    let vid = item.get("voice_id").or_else(|| item.get("voiceId")).and_then(|v| v.as_str()).unwrap_or("");
                    if vid.is_empty() {
                        continue;
                    }
                    let vname = item.get("voice_name").or_else(|| item.get("voiceName")).and_then(|v| v.as_str()).unwrap_or(vid);
                    let lang = if group_key == "system_voice" && vid.contains('_') {
                        vid.split('_').next().filter(|s| !s.is_empty()).unwrap_or("Custom")
                    } else {
                        "Custom"
                    };
                    let display = if group_key == "system_voice" {
                        vname.to_string()
                    } else {
                        format!("{vname} · {label}")
                    };
                    push_voice_to_group(
                        &mut by_lang,
                        lang,
                        json!({ "id": vid, "name": display, "lang": lang, "category": group_key }),
                    );
                }
            }
            finalize_voice_groups(&by_lang, q.get("lang").map(String::as_str))
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": redact_secrets(&e.to_string()) }))).into_response(),
    }
}

// ============================================================================
// USAGE BY CONNECTION, METADATA REFRESH, TEST-MODELS
// ============================================================================

pub async fn usage_by_connection(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let conn = match state.db.get_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Connection not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to load connection" })),
            )
                .into_response();
        }
    };
    let provider = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("unknown");
    let auth_type = conn.get("authType").and_then(|v| v.as_str()).unwrap_or("apikey");
    Json(json!({
        "connectionId": connection_id,
        "provider": provider,
        "authType": auth_type,
        "message": "Usage quota polling is not enabled for this connection in standalone Rust mode."
    }))
    .into_response()
}

pub async fn metadata_refresh() -> Response {
    let mode = std::env::var("MODEL_CATALOG_ENRICH").unwrap_or_else(|_| "off".into());
    if mode.eq_ignore_ascii_case("off") || mode == "0" || mode.eq_ignore_ascii_case("false") {
        return Json(json!({
            "enabled": false,
            "enriched": 0,
            "fromProvider": 0,
            "fromCatalog": 0,
            "unknown": 0,
            "sources": [],
            "message": "Catalog enrichment is disabled (MODEL_CATALOG_ENRICH=off)"
        }))
        .into_response();
    }
    Json(json!({
        "enabled": true,
        "enriched": 0,
        "fromProvider": 0,
        "fromCatalog": 0,
        "unknown": 0,
        "sources": [],
        "message": "Live external catalog enrichment is pending migration; existing cached metadata preserved."
    }))
    .into_response()
}

/// POST /api/providers/{id}/test-models — sequentially warm up first model, then test rest.
pub async fn test_provider_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let conn = match state.db.get_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Connection not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Database error" })),
            )
                .into_response();
        }
    };
    let provider_id = conn.get("provider").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let alias = state.registry.normalize_id(&provider_id);
    let synced_raw = state.db.kv_get("syncedModels", &alias).await.ok().flatten();
    let mut models: Vec<(String, String)> = match synced_raw {
        Some(Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|m| {
                let mid = m.get("id").or_else(|| m.get("name")).and_then(|v| v.as_str()).map(String::from)?;
                let kind = m.get("type").and_then(|v| v.as_str()).unwrap_or("llm").to_string();
                Some((mid, kind))
            })
            .collect(),
        _ => Vec::new(),
    };
    if models.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "No models configured for this provider" })),
        )
            .into_response();
    }
    models.truncate(25);
    let base = format!("http://127.0.0.1:{}", state.config.port);
    let mut results = Vec::new();
    for (mid, kind) in models {
        let res = state
            .http_client
            .post(format!("{base}/api/models/test"))
            .header("x-9r-cli-token", &state.cli_token)
            .json(&json!({ "model": format!("{alias}/{mid}"), "kind": kind }))
            .send()
            .await;
        match res {
            Ok(r) => {
                let body: Value = r.json().await.unwrap_or_else(|_| json!({ "ok": false, "error": "Invalid response" }));
                results.push(json!({ "modelId": mid, "name": mid, "result": body }));
            }
            Err(e) => {
                results.push(json!({ "modelId": mid, "name": mid, "ok": false, "error": redact_secrets(&e.to_string()) }));
            }
        }
    }
    Json(json!({ "provider": provider_id, "connectionId": id, "results": results })).into_response()
}
