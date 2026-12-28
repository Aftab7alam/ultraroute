use crate::auth::extract_api_key;
use crate::registry::is_custom_node_provider;
use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Instant;

struct ResolvedTarget {
    provider_id: String,
    model_id: String,
    base_url: String,
    api_key: Option<String>,
    connection_id: Option<String>,
    auth_header: String,
    provider_specific_data: Option<Value>,
    project_id: Option<String>,
}

async fn check_proxy_auth(state: &AppState, headers: &HeaderMap) -> bool {
    // Allow internal probe traffic authenticated with the machine CLI token
    if let Some(cli) = headers.get("x-9r-cli-token").and_then(|v| v.to_str().ok()) {
        if crate::auth::constant_time_eq_str(cli, &state.cli_token) {
            return true;
        }
    }
    let require_key = std::env::var("REQUIRE_API_KEY")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    if !require_key {
        let settings = state.db.get_settings().await.unwrap_or_else(|_| json!({}));
        let settings_require = settings
            .get("requireApiKey")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !settings_require {
            return true;
        }
    }
    if let Some(key) = extract_api_key(headers) {
        return matches!(state.db.validate_api_key(&key).await, Ok(true));
    }
    false
}

/// Normalize a provider baseUrl down to an OpenAI-style root (`.../v1`) without
/// duplicating `/chat/completions`, `/embeddings`, etc.
fn endpoint_url(base_url: &str, suffix: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    for known_tail in [
        "/chat/completions",
        "/messages",
        "/responses",
        "/embeddings",
        "/images/generations",
        "/audio/speech",
        "/audio/transcriptions",
    ] {
        if let Some(root) = trimmed.strip_suffix(known_tail) {
            return format!("{root}{suffix}");
        }
    }
    format!("{trimmed}{suffix}")
}

/// Resolve a model string (either a combo name or `provider/model`) into an
/// ordered list of failover targets across combos and active connections.
async fn resolve_targets(
    state: &AppState,
    raw_model: &str,
    preferred_conn_id: Option<&str>,
    suffix: &str,
) -> Result<(Vec<ResolvedTarget>, Option<String>), (StatusCode, String)> {
    let mut visited = HashSet::new();
    let combos = state.db.list_combos().await.unwrap_or_default();
    let connections = state.db.list_connections().await.unwrap_or_default();
    let nodes = state.db.list_provider_nodes().await.unwrap_or_default();

    let mut targets = Vec::new();
    let mut matched_combo_name = None;

    fn expand_combo(
        state: &AppState,
        model_ref: &str,
        combos: &[Value],
        visited: &mut HashSet<String>,
        out_refs: &mut Vec<String>,
        combo_hit: &mut Option<String>,
    ) {
        if !model_ref.contains('/') {
            if let Some(combo) = combos
                .iter()
                .find(|c| c.get("name").and_then(|v| v.as_str()) == Some(model_ref))
            {
                if visited.insert(model_ref.to_string()) {
                    if combo_hit.is_none() {
                        *combo_hit = Some(model_ref.to_string());
                    }
                    let strategy = combo
                        .get("strategy")
                        .and_then(|v| v.as_str())
                        .unwrap_or("priority");
                    let mut members: Vec<String> = combo
                        .get("models")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    if strategy == "round-robin" && members.len() > 1 {
                        let start = state.next_rr_index(model_ref, members.len());
                        members.rotate_left(start);
                    } else if strategy == "random" && members.len() > 1 {
                        use rand::seq::SliceRandom;
                        members.shuffle(&mut rand::thread_rng());
                    }
                    for m in members {
                        expand_combo(state, &m, combos, visited, out_refs, combo_hit);
                    }
                    return;
                }
            }
        }
        out_refs.push(model_ref.to_string());
    }

    let mut refs = Vec::new();
    expand_combo(state, raw_model, &combos, &mut visited, &mut refs, &mut matched_combo_name);

    // Resolve aliases from kv
    let aliases: std::collections::HashMap<String, String> = state
        .db
        .kv_get_all("modelAliases")
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
        .collect();

    for r in refs {
        let resolved_ref = aliases.get(&r).cloned().unwrap_or(r);
        let Some((alias, model_id)) = resolved_ref.split_once('/') else {
            continue;
        };
        let provider_id = state.registry.normalize_id(alias);
        let is_custom = is_custom_node_provider(&provider_id);

        let mut matching_conns: Vec<&Value> = connections
            .iter()
            .filter(|c| {
                let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                let active = c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true);
                active && (p == provider_id || state.registry.normalize_id(p) == provider_id)
            })
            .collect();

        if let Some(pin) = preferred_conn_id {
            matching_conns.retain(|c| c.get("id").and_then(|v| v.as_str()) == Some(pin));
        }

        let node_base = if is_custom {
            nodes
                .iter()
                .find(|n| n.get("id").and_then(|v| v.as_str()) == Some(&provider_id))
                .and_then(|n| n.get("baseUrl").and_then(|v| v.as_str()))
                .map(|s| s.to_string())
        } else {
            None
        };

        let meta = state.registry.get(&provider_id);
        let default_base = node_base.or_else(|| meta.and_then(|m| m.base_url.clone()));
        let auth_header = meta
            .and_then(|m| m.auth_header.clone())
            .unwrap_or_else(|| "authorization".to_string());

        if matching_conns.is_empty() {
            // Allow keyless/noAuth providers (e.g., local Ollama)
            if meta.map(|m| m.no_auth).unwrap_or(false) {
                if let Some(base) = default_base {
                    if validate_external_url(&base, state.config.allow_private_upstreams).is_ok() {
                        targets.push(ResolvedTarget {
                            provider_id: provider_id.clone(),
                            model_id: model_id.to_string(),
                            base_url: endpoint_url(&base, suffix),
                            api_key: None,
                            connection_id: None,
                            auth_header,
                            provider_specific_data: None,
                            project_id: None,
                        });
                    }
                }
            }
            continue;
        }

        for conn in matching_conns {
            let conn_base = conn
                .get("providerSpecificData")
                .and_then(|p| p.get("baseUrl"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| default_base.clone());
            let Some(base) = conn_base else {
                continue;
            };
            if validate_external_url(&base, state.config.allow_private_upstreams).is_err() {
                continue;
            }
            let api_key = conn
                .get("apiKey")
                .or_else(|| conn.get("accessToken"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let conn_id = conn
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let psd = conn.get("providerSpecificData").cloned();
            let project_id = conn
                .get("projectId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            targets.push(ResolvedTarget {
                provider_id: provider_id.clone(),
                model_id: model_id.to_string(),
                base_url: endpoint_url(&base, suffix),
                api_key,
                connection_id: conn_id,
                auth_header: auth_header.clone(),
                provider_specific_data: psd,
                project_id,
            });
        }
    }

    if targets.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("No active connection or allowed upstream found for model '{raw_model}'"),
        ));
    }
    Ok((targets, matched_combo_name))
}

fn apply_auth(
    mut req: reqwest::RequestBuilder,
    target: &ResolvedTarget,
) -> reqwest::RequestBuilder {
    if let Some(ref key) = target.api_key {
        if target.auth_header.eq_ignore_ascii_case("x-api-key") {
            req = req.header("x-api-key", key);
        } else {
            req = req.header("authorization", format!("Bearer {key}"));
        }
    }
    req
}

/// GET /v1/models
pub async fn list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !check_proxy_auth(&state, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key", "type": "authentication_error" } })),
        )
            .into_response();
    }

    let combos = state.db.list_combos().await.unwrap_or_default();
    let custom = state.db.kv_get_all("customModels").await.unwrap_or_default();
    let aliases = state.db.kv_get_all("modelAliases").await.unwrap_or_default();
    let synced = state.db.kv_get_all("syncedModels").await.unwrap_or_default();

    let mut seen = HashSet::new();
    let mut data = Vec::new();
    let created = chrono::Utc::now().timestamp();

    let mut push_model = |id: String, owned_by: String| {
        if !id.is_empty() && seen.insert(id.clone()) {
            data.push(json!({
                "id": id,
                "object": "model",
                "created": created,
                "owned_by": owned_by,
            }));
        }
    };

    for c in combos {
        if let Some(name) = c.get("name").and_then(|v| v.as_str()) {
            push_model(name.to_string(), "ultraroute-combo".to_string());
        }
    }
    for (alias, _) in aliases {
        push_model(alias, "ultraroute-alias".to_string());
    }
    for (key, val) in custom {
        let id = val.get("id").and_then(|v| v.as_str()).unwrap_or(&key);
        push_model(id.to_string(), "custom".to_string());
    }
    for (provider, val) in synced {
        if let Some(arr) = val.as_array() {
            for m in arr {
                if let Some(id) = m.get("id").and_then(|v| v.as_str()).or_else(|| m.as_str()) {
                    let full = if id.contains('/') {
                        id.to_string()
                    } else {
                        format!("{provider}/{id}")
                    };
                    push_model(full, provider.clone());
                }
            }
        }
    }

    Json(json!({ "object": "list", "data": data })).into_response()
}

/// POST /v1/chat/completions — supports true SSE streaming, cancellation,
/// combo strategies (priority/round-robin/random), connection failover, and async usage logging.
pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_proxy_auth(&state, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key", "type": "authentication_error" } })),
        )
            .into_response();
    }

    let raw_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if raw_model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "model is required", "type": "invalid_request_error" } })),
        )
            .into_response();
    }
    let is_stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let pin_conn = headers
        .get("x-9r-preferred-connection")
        .and_then(|v| v.to_str().ok());
    let caller_key = extract_api_key(&headers);

    let (targets, combo_used) = match resolve_targets(&state, &raw_model, pin_conn, "/chat/completions").await {
        Ok(res) => res,
        Err((status, msg)) => {
            return (
                status,
                Json(json!({ "error": { "message": msg, "type": "invalid_request_error" } })),
            )
                .into_response();
        }
    };

    let start = Instant::now();
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_err = "All upstream targets failed".to_string();

    for target in targets {
        let mut upstream_body = body.clone();
        if let Some(m) = upstream_body.as_object_mut() {
            m.insert("model".into(), Value::String(target.model_id.clone()));
        }

        // If Vertex credential is a Service Account JSON, mint/cache an RS256 OAuth2 Bearer token natively in Rust.
        let mut target_api_key = target.api_key.clone();
        let mut target_project_id = target.project_id.clone();
        let mut used_vertex_oauth = false;
        if crate::executors::is_vertex_sa_credential(&target.provider_id, target_api_key.as_deref()) {
            match crate::provider_translators::exchange_vertex_sa_token(
                &state.http_client,
                target_api_key.as_deref().unwrap_or(""),
            )
            .await
            {
                Ok((tok, sa_proj)) => {
                    target_api_key = Some(tok);
                    if target_project_id.is_none() {
                        target_project_id = sa_proj;
                    }
                    used_vertex_oauth = true;
                }
                Err(e) => {
                    last_status = StatusCode::UNAUTHORIZED;
                    last_err = e;
                    continue;
                }
            }
        }

        // For live Qoder COSY connections, fetch & cache /algo/api/v2/model/list (1h TTL).
        let mut psd_with_cfg = target.provider_specific_data.clone();
        if target.provider_id == "qoder" && !used_vertex_oauth {
            let has_override = psd_with_cfg
                .as_ref()
                .and_then(|p| p.get("baseUrl"))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let uid = psd_with_cfg
                .as_ref()
                .and_then(|p| p.get("userId").or_else(|| p.get("uid")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let tok = target_api_key.as_deref().unwrap_or("");
            if !has_override && !uid.is_empty() && !tok.is_empty() {
                let creds = crate::qoder_and_cursor::QoderCreds {
                    user_id: uid,
                    auth_token: tok,
                    name: "",
                    email: "",
                    machine_id: psd_with_cfg.as_ref().and_then(|p| p.get("machineId")).and_then(|v| v.as_str()),
                };
                if let Some(cfg) = crate::qoder_and_cursor::fetch_qoder_model_config(&state.http_client, &creds, None).await {
                    if let Some(obj) = psd_with_cfg.as_mut().and_then(|v| v.as_object_mut()) {
                        obj.insert("_qoderModelConfig".into(), cfg);
                    }
                }
            }
        }

        let mut prepared = match crate::executors::prepare_request(
            &target.provider_id,
            &target.model_id,
            &target.base_url,
            &target.auth_header,
            if used_vertex_oauth { None } else { target_api_key.as_deref() },
            psd_with_cfg.as_ref(),
            target_project_id.as_deref(),
            &upstream_body,
            is_stream,
            "/chat/completions",
        ) {
            Ok(p) => p,
            Err(msg) => {
                // Proprietary binary/cookie provider without custom baseUrl override:
                // forward directly to Node fallback if configured, otherwise surface 501 honestly.
                if let Some(ref fb) = state.config.node_fallback_url {
                    let fb_url = format!("{fb}/v1/chat/completions");
                    let mut fb_req = state
                        .stream_client
                        .post(&fb_url)
                        .header("x-ultraroute-proxy-hop", "1")
                        .json(&body);
                    if let Some(auth) = headers.get(header::AUTHORIZATION) {
                        fb_req = fb_req.header(header::AUTHORIZATION, auth);
                    }
                    if let Some(pin) = headers.get("x-9r-preferred-connection") {
                        fb_req = fb_req.header("x-9r-preferred-connection", pin);
                    }
                    if let Ok(fb_resp) = fb_req.send().await {
                        let st = StatusCode::from_u16(fb_resp.status().as_u16())
                            .unwrap_or(StatusCode::BAD_GATEWAY);
                        let ct = fb_resp
                            .headers()
                            .get(header::CONTENT_TYPE)
                            .cloned()
                            .unwrap_or_else(|| HeaderValue::from_static("application/json"));
                        let stream = fb_resp
                            .bytes_stream()
                            .map(|c| c.map_err(|e| std::io::Error::other(e.to_string())));
                        let mut out = Response::new(Body::from_stream(stream));
                        *out.status_mut() = st;
                        out.headers_mut().insert(header::CONTENT_TYPE, ct);
                        out.headers_mut().insert(
                            "x-ultraroute-backend",
                            HeaderValue::from_static("node-fallback"),
                        );
                        return out;
                    }
                }
                last_status = StatusCode::NOT_IMPLEMENTED;
                last_err = msg;
                continue;
            }
        };

        if used_vertex_oauth {
            if let Some(ref tok) = target_api_key {
                prepared.headers.push(("authorization".into(), format!("Bearer {tok}")));
            }
        }

        if let Err(ssrf_err) = validate_external_url(&prepared.url, state.config.allow_private_upstreams) {
            last_status = StatusCode::BAD_REQUEST;
            last_err = ssrf_err;
            continue;
        }

        let client = if is_stream {
            &state.stream_client
        } else {
            &state.http_client
        };

        let mut req = if let Some(raw_bytes) = prepared.raw_body.take() {
            let ct = prepared
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.as_str())
                .unwrap_or("application/octet-stream");
            client.post(&prepared.url).header("content-type", ct).body(raw_bytes)
        } else {
            client.post(&prepared.url).json(&prepared.body)
        };
        for (k, v) in &prepared.headers {
            if !k.eq_ignore_ascii_case("content-type") {
                req = req.header(k.as_str(), v.as_str());
            }
        }
        let upstream_resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                last_status = StatusCode::BAD_GATEWAY;
                last_err = redact_secrets(&err.to_string());
                state.push_console_log(
                    "warn",
                    &format!("Upstream error for {}/{}: {}", target.provider_id, target.model_id, last_err),
                );
                continue;
            }
        };

        let status_u16 = upstream_resp.status().as_u16();
        let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::BAD_GATEWAY);

        if !(200..300).contains(&status_u16) {
            let err_bytes = upstream_resp.bytes().await.unwrap_or_default();
            let err_text = String::from_utf8_lossy(&err_bytes);
            let parsed_err = crate::executors::parse_upstream_error(status_u16, &err_text);
            last_status = status;
            last_err = parsed_err.message.clone();
            state.push_console_log(
                "warn",
                &format!("HTTP {status_u16} from {}/{}: {}", target.provider_id, target.model_id, last_err),
            );
            // Fail over on upstream errors / rate limits / server failures when more targets exist
            if status_u16 == 429 || status_u16 >= 500 || status_u16 == 401 || status_u16 == 403 || status_u16 == 404 {
                continue;
            }
            let json_err: Value = serde_json::from_slice(&err_bytes)
                .unwrap_or_else(|_| json!({ "error": { "message": last_err } }));
            return (status, Json(json_err)).into_response();
        }

        if is_stream {
            // Stream bytes straight through (translating wire format if needed).
            // When the client disconnects, axum drops this Body stream which drops
            // the reqwest byte stream and cancels the upstream TCP request automatically.
            let state_clone = state.clone();
            let prov = target.provider_id.clone();
            let mdl = target.model_id.clone();
            let conn_id = target.connection_id.clone();
            let key_clone = caller_key.clone();
            let combo_name = combo_used.clone();

            tokio::spawn(async move {
                let ts = chrono::Utc::now().to_rfc3339();
                let meta = json!({
                    "stream": true,
                    "combo": combo_name,
                    "runtime": "rust",
                })
                .to_string();
                let _ = state_clone
                    .db
                    .record_usage(
                        &ts,
                        &prov,
                        &mdl,
                        conn_id.as_deref(),
                        key_clone.as_deref(),
                        "/v1/chat/completions",
                        0,
                        0,
                        0.0,
                        "ok",
                        "{}",
                        &meta,
                    )
                    .await;
                state_clone.emit_usage_event(json!({
                    "timestamp": ts,
                    "provider": prov,
                    "model": mdl,
                    "stream": true,
                    "status": "ok",
                }));
            });

            let wire = prepared.wire_format;
            let raw_bytes_stream = upstream_resp.bytes_stream();
            let body = match wire {
                crate::executors::WireFormat::Anthropic => Body::from_stream(
                    crate::translator::anthropic_sse_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                crate::executors::WireFormat::Gemini
                | crate::executors::WireFormat::GeminiCliEnvelope => Body::from_stream(
                    crate::translator::gemini_sse_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                crate::executors::WireFormat::CommandCodeNdjson => Body::from_stream(
                    crate::translator::commandcode_ndjson_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                crate::executors::WireFormat::QoderEnvelope => Body::from_stream(
                    crate::translator::qoder_sse_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                crate::executors::WireFormat::KiroEventStream => Body::from_stream(
                    crate::translator::kiro_eventstream_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                crate::executors::WireFormat::GrokNdjson => Body::from_stream(
                    crate::provider_translators::grok_ndjson_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                crate::executors::WireFormat::PerplexitySse => Body::from_stream(
                    crate::provider_translators::pplx_sse_to_openai_sse(raw_bytes_stream, target.model_id.clone(), Vec::new(), String::new()),
                ),
                crate::executors::WireFormat::CursorConnectRpc => Body::from_stream(
                    crate::qoder_and_cursor::cursor_connect_rpc_to_openai_sse(raw_bytes_stream, target.model_id.clone()),
                ),
                _ => Body::from_stream(
                    raw_bytes_stream.map(|chunk| chunk.map_err(|e| std::io::Error::other(e.to_string()))),
                ),
            };
            let mut resp = Response::new(body);
            *resp.status_mut() = status;
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            );
            resp.headers_mut().insert(
                "x-accel-buffering",
                HeaderValue::from_static("no"),
            );
            resp.headers_mut().insert(
                "x-ultraroute-backend",
                HeaderValue::from_static("rust"),
            );
            if let Some(cid) = target.connection_id.as_deref() {
                if let Ok(v) = HeaderValue::from_str(cid) {
                    resp.headers_mut().insert("x-9r-connection-id", v);
                }
            }
            return resp;
        }

        let bytes = match upstream_resp.bytes().await {
            Ok(b) => b,
            Err(err) => {
                last_status = StatusCode::BAD_GATEWAY;
                last_err = redact_secrets(&err.to_string());
                continue;
            }
        };
        let latency_ms = start.elapsed().as_millis() as u64;
        let raw_parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
        let (out_bytes, parsed) = match prepared.wire_format {
            crate::executors::WireFormat::Anthropic => {
                let norm = crate::translator::anthropic_resp_to_openai(&raw_parsed, &target.model_id);
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            crate::executors::WireFormat::Gemini
            | crate::executors::WireFormat::GeminiCliEnvelope => {
                let norm = crate::translator::gemini_resp_to_openai(&raw_parsed, &target.model_id);
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            crate::executors::WireFormat::Responses => {
                let norm = crate::translator::responses_resp_to_openai(&raw_parsed, &target.model_id);
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            crate::executors::WireFormat::KiroEventStream => {
                let norm = crate::translator::kiro_eventstream_to_openai_json(&bytes, &target.model_id);
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            crate::executors::WireFormat::GrokNdjson => {
                let norm = crate::provider_translators::grok_ndjson_to_openai_json(&bytes, &target.model_id);
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            crate::executors::WireFormat::PerplexitySse => {
                let norm = crate::provider_translators::pplx_sse_to_openai_json(&bytes, &target.model_id, Vec::new(), "");
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            crate::executors::WireFormat::CursorConnectRpc => {
                let norm = crate::qoder_and_cursor::cursor_connect_rpc_to_openai_json(&bytes, &target.model_id);
                (bytes::Bytes::from(norm.to_string()), norm)
            }
            _ => (bytes, raw_parsed),
        };
        let prompt_tokens = parsed
            .get("usage")
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let completion_tokens = parsed
            .get("usage")
            .and_then(|u| u.get("completion_tokens"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        let state_clone = state.clone();
        let prov = target.provider_id.clone();
        let mdl = target.model_id.clone();
        let conn_id = target.connection_id.clone();
        let key_clone = caller_key.clone();
        let combo_name = combo_used.clone();
        tokio::spawn(async move {
            let ts = chrono::Utc::now().to_rfc3339();
            let tokens = json!({
                "prompt": prompt_tokens,
                "completion": completion_tokens,
                "total": prompt_tokens + completion_tokens
            })
            .to_string();
            let meta = json!({
                "stream": false,
                "latencyMs": latency_ms,
                "combo": combo_name,
                "runtime": "rust",
            })
            .to_string();
            let _ = state_clone
                .db
                .record_usage(
                    &ts,
                    &prov,
                    &mdl,
                    conn_id.as_deref(),
                    key_clone.as_deref(),
                    "/v1/chat/completions",
                    prompt_tokens,
                    completion_tokens,
                    0.0,
                    "ok",
                    &tokens,
                    &meta,
                )
                .await;
            state_clone.emit_usage_event(json!({
                "timestamp": ts,
                "provider": prov,
                "model": mdl,
                "promptTokens": prompt_tokens,
                "completionTokens": completion_tokens,
                "latencyMs": latency_ms,
                "status": "ok",
            }));
        });

        let mut resp = Response::new(Body::from(out_bytes));
        *resp.status_mut() = status;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        resp.headers_mut().insert(
            "x-ultraroute-backend",
            HeaderValue::from_static("rust"),
        );
        if let Some(cid) = target.connection_id.as_deref() {
            if let Ok(v) = HeaderValue::from_str(cid) {
                resp.headers_mut().insert("x-9r-connection-id", v);
            }
        }
        return resp;
    }

    (
        last_status,
        Json(json!({ "error": { "message": last_err, "type": "upstream_error" } })),
    )
        .into_response()
}

/// Generic OpenAI-compatible JSON/binary pass-through proxy for embeddings, images, TTS, video.
async fn proxy_simple(
    state: AppState,
    headers: HeaderMap,
    body: Value,
    suffix: &str,
    endpoint_label: &str,
) -> Response {
    if !check_proxy_auth(&state, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key", "type": "authentication_error" } })),
        )
            .into_response();
    }
    let raw_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if raw_model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "model is required", "type": "invalid_request_error" } })),
        )
            .into_response();
    }
    let pin_conn = headers
        .get("x-9r-preferred-connection")
        .and_then(|v| v.to_str().ok());
    let (targets, _) = match resolve_targets(&state, &raw_model, pin_conn, suffix).await {
        Ok(res) => res,
        Err((status, msg)) => {
            return (
                status,
                Json(json!({ "error": { "message": msg, "type": "invalid_request_error" } })),
            )
                .into_response();
        }
    };

    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_err = "Upstream request failed".to_string();

    for target in targets {
        let mut upstream_body = body.clone();
        if let Some(m) = upstream_body.as_object_mut() {
            m.insert("model".into(), Value::String(target.model_id.clone()));
        }
        let req = apply_auth(state.http_client.post(&target.base_url).json(&upstream_body), &target);
        match req.send().await {
            Ok(resp) => {
                let status_u16 = resp.status().as_u16();
                let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::BAD_GATEWAY);
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/json")
                    .to_string();
                let bytes = resp.bytes().await.unwrap_or_default();
                if !(200..300).contains(&status_u16) {
                    last_status = status;
                    last_err = redact_secrets(&String::from_utf8_lossy(&bytes));
                    if status_u16 == 429 || status_u16 >= 500 {
                        continue;
                    }
                }
                let db_clone = state.db.clone();
                let prov = target.provider_id.clone();
                let mdl = target.model_id.clone();
                let conn_id = target.connection_id.clone();
                let ep = endpoint_label.to_string();
                tokio::spawn(async move {
                    let ts = chrono::Utc::now().to_rfc3339();
                    let ok_str = if (200..300).contains(&status_u16) { "ok" } else { "error" };
                    let _ = db_clone
                        .record_usage(&ts, &prov, &mdl, conn_id.as_deref(), None, &ep, 0, 0, 0.0, ok_str, "{}", "{\"runtime\":\"rust\"}")
                        .await;
                });

                let mut out = Response::new(Body::from(bytes));
                *out.status_mut() = status;
                if let Ok(v) = HeaderValue::from_str(&ct) {
                    out.headers_mut().insert(header::CONTENT_TYPE, v);
                }
                if let Some(cid) = target.connection_id.as_deref() {
                    if let Ok(v) = HeaderValue::from_str(cid) {
                        out.headers_mut().insert("x-9r-connection-id", v);
                    }
                }
                return out;
            }
            Err(err) => {
                last_err = redact_secrets(&err.to_string());
            }
        }
    }

    (
        last_status,
        Json(json!({ "error": { "message": last_err, "type": "upstream_error" } })),
    )
        .into_response()
}

pub async fn embeddings(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/embeddings", "/v1/embeddings").await
}

pub async fn image_generations(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/images/generations", "/v1/images/generations").await
}

pub async fn audio_speech(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/audio/speech", "/v1/audio/speech").await
}

pub async fn video_generations(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/video/generations", "/v1/video/generations").await
}

pub async fn audio_transcriptions(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> Response {
    if !check_proxy_auth(&state, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key", "type": "authentication_error" } })),
        )
            .into_response();
    }

    let mut model = String::new();
    let mut parts: Vec<(String, Option<String>, Option<String>, bytes::Bytes)> = Vec::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        let filename = field.file_name().map(|s| s.to_string());
        let ct = field.content_type().map(|s| s.to_string());
        let data = field.bytes().await.unwrap_or_default();
        if name == "model" {
            model = String::from_utf8_lossy(&data).trim().to_string();
        }
        parts.push((name, filename, ct, data));
    }

    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "model field is required", "type": "invalid_request_error" } })),
        )
            .into_response();
    }

    let pin_conn = headers
        .get("x-9r-preferred-connection")
        .and_then(|v| v.to_str().ok());

    let (targets, _) = match resolve_targets(&state, &model, pin_conn, "/audio/transcriptions").await {
        Ok(res) => res,
        Err((status, msg)) => {
            return (
                status,
                Json(json!({ "error": { "message": msg, "type": "invalid_request_error" } })),
            )
                .into_response();
        }
    };

    let target = &targets[0];
    let mut form = reqwest::multipart::Form::new();
    for (name, filename, ct, data) in parts {
        if name == "model" {
            form = form.text("model", target.model_id.clone());
            continue;
        }
        let mut part = reqwest::multipart::Part::bytes(data.to_vec());
        if let Some(ref fname) = filename {
            part = part.file_name(fname.clone());
        }
        if let Some(ref mime) = ct {
            let mut p2 = reqwest::multipart::Part::bytes(data.to_vec());
            if let Some(ref fname) = filename {
                p2 = p2.file_name(fname.clone());
            }
            if let Ok(with_mime) = p2.mime_str(mime) {
                part = with_mime;
            }
        }
        form = form.part(name, part);
    }

    match apply_auth(state.http_client.post(&target.base_url).multipart(form), target).send().await {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let bytes = resp.bytes().await.unwrap_or_default();
            let mut out = Response::new(Body::from(bytes));
            *out.status_mut() = status;
            if let Ok(v) = HeaderValue::from_str(&ct) {
                out.headers_mut().insert(header::CONTENT_TYPE, v);
            }
            if let Some(cid) = target.connection_id.as_deref() {
                if let Ok(v) = HeaderValue::from_str(cid) {
                    out.headers_mut().insert("x-9r-connection-id", v);
                }
            }
            out
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": { "message": redact_secrets(&err.to_string()) } })),
        )
            .into_response(),
    }
}
