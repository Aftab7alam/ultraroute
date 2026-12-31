use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Deserialize, Default)]
pub struct MetadataQuery {
    ids: Option<String>,
    id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct CompatibilityQuery {
    #[serde(rename = "fullModel")]
    full_model: Option<String>,
    kind: Option<String>,
    hidden: Option<String>,
}

fn extract_metadata_sources(rec: &Value) -> serde_json::Map<String, Value> {
    let mut src_map = serde_json::Map::new();
    let Some(obj) = rec.as_object() else {
        return src_map;
    };
    for map_key in ["sources", "_sources"] {
        if let Some(m) = obj.get(map_key).and_then(|v| v.as_object()) {
            for (k, v) in m {
                src_map.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in obj {
        if k == "capabilities" {
            if let Some(caps) = v.as_object() {
                for (ck, cv) in caps {
                    if let Some(s) = cv.get("source").filter(|x| !x.is_null()) {
                        src_map.insert(format!("capabilities.{ck}"), s.clone());
                    }
                }
            }
        } else if let Some(s) = v.get("source").filter(|x| !x.is_null()) {
            src_map.insert(k.clone(), s.clone());
        }
    }
    src_map
}

/// GET /api/models/metadata?ids=alias/model,alias/model
pub async fn get_metadata(State(state): State<AppState>, Query(q): Query<MetadataQuery>) -> Response {
    let raw = q.ids.or(q.id).unwrap_or_default();
    let ids: Vec<String> = raw
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .take(200)
        .map(|s| s.to_string())
        .collect();
    if ids.is_empty() {
        return Json(json!({ "metadata": {}, "sources": {} })).into_response();
    }
    let map = match state.cache.get_metadata_by_ids(&state.db, &ids).await {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/metadata failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to fetch model metadata" })),
            )
                .into_response();
        }
    };
    let mut metadata = serde_json::Map::new();
    let mut sources = serde_json::Map::new();
    for id in ids {
        let rec = map.get(&id).cloned().unwrap_or(Value::Null);
        let src_map = extract_metadata_sources(&rec);
        metadata.insert(id.clone(), rec);
        sources.insert(id, Value::Object(src_map));
    }
    Json(json!({ "metadata": metadata, "sources": sources })).into_response()
}

pub(crate) fn mask_secret(secret: &str) -> Option<String> {
    let value = secret.trim();
    if value.is_empty() {
        return None;
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 12 {
        return Some("••••••••".to_string());
    }
    let head: String = chars.iter().take(6).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    Some(format!("{head}…{tail}"))
}

pub(crate) fn active_model_locks(conn: &Value, model_id: &str) -> Vec<Value> {
    let Some(obj) = conn.as_object() else {
        return Vec::new();
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut out = Vec::new();
    for (k, v) in obj {
        let Some(locked_model) = k.strip_prefix("modelLock_") else {
            continue;
        };
        if locked_model != model_id && locked_model != "__all" {
            continue;
        }
        let Some(until_str) = v.as_str() else {
            continue;
        };
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(until_str) {
            if dt.timestamp_millis() > now_ms {
                out.push(json!({ "model": locked_model, "until": until_str }));
            }
        }
    }
    out
}

pub(crate) fn is_model_in_kv_scope(
    rows: &[(String, Value)],
    alias: &str,
    provider_id: &str,
    model_id: &str,
) -> bool {
    let full_alias = format!("{alias}/{model_id}");
    let full_prov = format!("{provider_id}/{model_id}");
    for (k, v) in rows {
        if k == &full_alias || k == &full_prov {
            if v.as_bool() == Some(true) || v.is_object() {
                return true;
            }
        }
        if k == alias || k == provider_id {
            if let Some(arr) = v.as_array() {
                if arr.iter().any(|item| {
                    item.as_str() == Some(model_id)
                        || item.as_str() == Some(&full_alias)
                        || item.as_str() == Some(&full_prov)
                }) {
                    return true;
                }
            }
        }
    }
    false
}

fn connection_failure_kind(conn: &Value) -> Option<&'static str> {
    if conn.get("testStatus").and_then(|v| v.as_str()) != Some("unavailable") {
        return None;
    }
    let status = conn
        .get("lastErrorStatus")
        .and_then(|v| v.as_u64())
        .map(|n| n as u16);
    let err = conn
        .get("lastError")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let (code, _) = crate::routes::model_test::classify_http_status(status, err);
    match code {
        "auth" => Some("auth"),
        "billing" => Some("billing"),
        _ => Some("unavailable"),
    }
}

fn build_readiness(
    hidden: bool,
    blocked: bool,
    disabled: bool,
    connections: &[&Value],
    model_id: &str,
    provider_name: &str,
    no_auth: bool,
) -> Value {
    let mut checks = Vec::new();
    let mut add = |name: &str, ok: bool, detail: String| {
        checks.push(json!({ "name": name, "ok": ok, "detail": detail }));
    };

    add(
        "Not blocked",
        !blocked,
        if blocked {
            "This model is blocked and rejected at request time.".to_string()
        } else {
            "Not blocked.".to_string()
        },
    );
    add(
        "Not disabled",
        !disabled,
        if disabled {
            "This model is disabled in settings.".to_string()
        } else {
            "Not disabled.".to_string()
        },
    );
    if blocked {
        return json!({
            "status": "blocked",
            "reason": "This model is blocked: requests to it are rejected.",
            "checks": checks,
        });
    }
    if disabled {
        return json!({
            "status": "disabled",
            "reason": "This model is disabled: it is excluded from selectors and tests.",
            "checks": checks,
        });
    }

    let failures: Vec<&'static str> = connections
        .iter()
        .filter_map(|c| connection_failure_kind(c))
        .collect();
    let usable = connections.len().saturating_sub(failures.len());
    add(
        "Connection usable",
        connections.is_empty() || usable > 0,
        if connections.is_empty() {
            "No connection is configured.".to_string()
        } else if usable > 0 {
            format!("{usable} connection(s) can serve requests.")
        } else {
            format!("{} connection(s) are unavailable.", failures.len())
        },
    );
    if !connections.is_empty() && usable == 0 {
        let has_billing = failures.contains(&"billing");
        let has_auth = failures.contains(&"auth");
        let reason = if has_billing {
            "Every connection for this provider is out of credit or on an unsupported plan; reconnect or upgrade it."
        } else if has_auth {
            "Every connection for this provider failed authentication; reconnect an account."
        } else {
            "Every connection for this provider is currently unavailable; reconnect it."
        };
        return json!({
            "status": "needs_connection",
            "reason": reason,
            "checks": checks,
        });
    }

    let mut first_lock_until: Option<String> = None;
    for c in connections {
        let locks = active_model_locks(c, model_id);
        if let Some(until) = locks.first().and_then(|l| l.get("until")).and_then(|v| v.as_str()) {
            first_lock_until = Some(until.to_string());
            break;
        }
    }
    add(
        "No active cooldown",
        first_lock_until.is_none(),
        match &first_lock_until {
            None => "No cooldown is active.".to_string(),
            Some(u) => format!("Cooldown active until {u}."),
        },
    );
    if let Some(u) = first_lock_until {
        return json!({
            "status": "cooldown",
            "reason": format!("This model is cooling down after repeated provider errors (until {u})."),
            "checks": checks,
        });
    }

    let has_connections = !connections.is_empty();
    add(
        "Connection available",
        no_auth || has_connections,
        if no_auth {
            "This provider works without a connection.".to_string()
        } else if has_connections {
            "A connection is configured.".to_string()
        } else {
            "No connection is configured.".to_string()
        },
    );
    if !no_auth && !has_connections {
        return json!({
            "status": "needs_connection",
            "reason": format!("No connection is configured for {provider_name}; add one to use this model."),
            "checks": checks,
        });
    }

    add(
        "Visible",
        !hidden,
        if hidden {
            "This model is hidden in your local view.".to_string()
        } else {
            "Visible in the model list.".to_string()
        },
    );
    if hidden {
        return json!({
            "status": "hidden",
            "reason": "This model is hidden locally; unhide it to use it in selectors.",
            "checks": checks,
        });
    }
    json!({
        "status": "ready",
        "reason": "This model is connected and ready to use.",
        "checks": checks,
    })
}

fn build_probe_curl(base_url: &str, kind: &str, full_model: &str, masked_secret: Option<&str>) -> String {
    let origin = base_url.trim_end_matches('/');
    let auth = match masked_secret {
        Some(m) => format!("Bearer {m}"),
        None => "Bearer $ULTRAROUTE_API_KEY".to_string(),
    };
    let headers = format!("-H 'Content-Type: application/json' -H 'Authorization: {auth}'");
    match kind {
        "image" => format!(
            "curl -s {origin}/api/v1/images/generations {headers} -d '{}'",
            json!({ "model": full_model, "prompt": "a solid red square", "n": 1, "response_format": "url" })
        ),
        "tts" => format!(
            "curl -s {origin}/api/v1/audio/speech {headers} -d '{}' --output speech.mp3",
            json!({ "model": full_model, "input": "Hello, this is a test.", "voice": "alloy", "response_format": "mp3" })
        ),
        "stt" => format!(
            "curl -s {origin}/api/v1/audio/transcriptions -H 'Authorization: {auth}' -F 'file=@tone.wav' -F 'model={full_model}' -F 'language=en' -F 'response_format=json'"
        ),
        "embedding" => format!(
            "curl -s {origin}/api/v1/embeddings {headers} -d '{}'",
            json!({ "model": full_model, "input": "hello" })
        ),
        "video" => format!(
            "curl -s {origin}/api/v1/video/generations {headers} -d '{}'",
            json!({ "model": full_model, "prompt": "a red dot", "size": "512x512" })
        ),
        "search" | "webSearch" => format!(
            "curl -s {origin}/api/v1/search {headers} -d '{}'",
            json!({ "model": full_model, "query": "test", "max_results": 3 })
        ),
        _ => format!(
            "curl -s {origin}/api/v1/chat/completions {headers} -d '{}'",
            json!({ "model": full_model, "messages": [{ "role": "user", "content": "Reply with exactly: ok" }], "max_tokens": 32, "temperature": 0 })
        ),
    }
}

fn infer_compat_kind(model_id: &str) -> &'static str {
    let lower = model_id.to_ascii_lowercase();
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

/// GET /api/models/compatibility?fullModel=alias/model&kind=&hidden=
pub async fn get_compatibility(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<CompatibilityQuery>,
) -> Response {
    let full_model = q.full_model.unwrap_or_default().trim().to_string();
    let Some((alias, model_id)) = full_model.split_once('/').filter(|(a, m)| !a.is_empty() && !m.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "fullModel is required as alias/model" })),
        )
            .into_response();
    };

    let provider_id = state.registry.normalize_id(alias);
    let kind = q
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| infer_compat_kind(model_id).to_string());
    let hidden = matches!(q.hidden.as_deref(), Some("1") | Some("true"));

    const SCOPES: [&str; 3] = ["disabledModels", "modelBlocks", "modelTestResults"];
    let meta_ids = [full_model.clone()];
    let db_for_scopes = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    let (conn_res, nodes_res, scopes_res, meta_res) = tokio::join!(
        state.db.list_connections(),
        state.cache.get_or_load(
            &state.db,
            "providers:nodes",
            "providers",
            ttl,
            {
                let db = state.db.clone();
                move || async move {
                    let nodes = db
                        .list_provider_nodes()
                        .await
                        .map_err(|e| format!("Failed to fetch provider nodes: {e}"))?;
                    let safe_nodes: Vec<Value> = nodes
                        .into_iter()
                        .map(crate::safety::sanitize_connection_json)
                        .collect();
                    Ok(json!({ "nodes": safe_nodes }))
                }
            },
        ),
        state.cache.get_or_load(
            &state.db,
            "models:compat-scopes",
            "models",
            ttl,
            move || async move {
                let mut scopes = db_for_scopes
                    .kv_get_scopes(&SCOPES)
                    .await
                    .map_err(|e| format!("Failed to fetch compat scopes: {e}"))?;
                let to_obj = |m: Vec<(String, Value)>| -> Value {
                    Value::Object(m.into_iter().collect())
                };
                Ok(json!({
                    "disabledModels": to_obj(scopes.remove("disabledModels").unwrap_or_default()),
                    "modelBlocks": to_obj(scopes.remove("modelBlocks").unwrap_or_default()),
                    "modelTestResults": to_obj(scopes.remove("modelTestResults").unwrap_or_default()),
                }))
            },
        ),
        state.cache.get_metadata_by_ids(&state.db, &meta_ids),
    );

    let all_connections = match conn_res {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/compatibility failed to load connections");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Compatibility lookup failed" })),
            )
                .into_response();
        }
    };
    let nodes = match nodes_res {
        Ok(item) => item
            .value
            .get("nodes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/compatibility failed to load nodes");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Compatibility lookup failed" })),
            )
                .into_response();
        }
    };
    let scopes_item = match scopes_res {
        Ok(item) => item,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/compatibility failed to load kv scopes");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Compatibility lookup failed" })),
            )
                .into_response();
        }
    };
    let meta_map = match meta_res {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/compatibility failed to load metadata");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Compatibility lookup failed" })),
            )
                .into_response();
        }
    };

    let scope_map = |name: &str| -> Vec<(String, Value)> {
        scopes_item
            .value
            .get(name)
            .and_then(|v| v.as_object())
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    };
    let disabled_rows = scope_map("disabledModels");
    let blocked_rows = scope_map("modelBlocks");
    let test_rows = scope_map("modelTestResults");

    let matching_conns: Vec<&Value> = all_connections
        .iter()
        .filter(|c| {
            let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
            let active = c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true);
            active && (p == provider_id || p == alias || state.registry.normalize_id(p) == provider_id)
        })
        .collect();

    let meta_entry = state.registry.get(&provider_id);
    let node_match = nodes
        .iter()
        .find(|n| n.get("id").and_then(|v| v.as_str()) == Some(&provider_id));
    let provider_name = meta_entry
        .map(|m| m.name.as_str())
        .or_else(|| node_match.and_then(|n| n.get("name").and_then(|v| v.as_str())))
        .unwrap_or(&provider_id);
    let no_auth = meta_entry.map(|m| m.no_auth).unwrap_or(false);

    let blocked = is_model_in_kv_scope(&blocked_rows, alias, &provider_id, model_id);
    let disabled = is_model_in_kv_scope(&disabled_rows, alias, &provider_id, model_id);
    let readiness = build_readiness(
        hidden,
        blocked,
        disabled,
        &matching_conns,
        model_id,
        provider_name,
        no_auth,
    );

    let prefix_colon = format!("{full_model}::");
    let mut results_map: HashMap<String, Value> = HashMap::new();
    let mut history: Vec<Value> = Vec::new();
    for (k, v) in test_rows {
        if k == full_model || k.starts_with(&prefix_colon) {
            if let Some(mut obj) = v.as_object().cloned() {
                obj.insert("key".to_string(), Value::String(k.clone()));
                history.push(Value::Object(obj));
            }
        }
        results_map.insert(k, v);
    }
    history.sort_by(|a, b| {
        let ta = a.get("testedAt").and_then(|v| v.as_str()).unwrap_or("");
        let tb = b.get("testedAt").and_then(|v| v.as_str()).unwrap_or("");
        tb.cmp(ta)
    });
    history.truncate(5);

    let kind_key = format!("{full_model}::{kind}");
    let llm_key = format!("{full_model}::llm");
    let last_probe = results_map
        .get(&kind_key)
        .or_else(|| results_map.get(&llm_key))
        .or_else(|| results_map.get(&full_model))
        .or_else(|| history.first())
        .cloned()
        .unwrap_or(Value::Null);

    let mut locks_flat = Vec::new();
    let mut safe_connections = Vec::with_capacity(matching_conns.len());
    for conn in &matching_conns {
        let cid = conn.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let cname = conn
            .get("name")
            .or_else(|| conn.get("email"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(cid);
        let conn_locks = active_model_locks(conn, model_id);
        for l in &conn_locks {
            locks_flat.push(json!({
                "model": l.get("model").cloned().unwrap_or(Value::Null),
                "until": l.get("until").cloned().unwrap_or(Value::Null),
                "connectionId": cid,
                "connectionName": cname,
            }));
        }
        let secret = conn
            .get("apiKey")
            .or_else(|| conn.get("accessToken"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        safe_connections.push(json!({
            "id": conn.get("id").cloned().unwrap_or(Value::Null),
            "name": cname,
            "authType": conn.get("authType").cloned().unwrap_or(Value::Null),
            "isActive": conn.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true),
            "testStatus": conn.get("testStatus").cloned().unwrap_or(Value::Null),
            "lastError": conn.get("lastError").cloned().unwrap_or(Value::Null),
            "lastTested": conn.get("lastTested").cloned().unwrap_or(Value::Null),
            "maskedKey": mask_secret(secret),
            "usage": {
                "lastBalance": conn.get("last_balance").cloned().unwrap_or(Value::Null),
                "rateLimitedUntil": conn.get("rateLimitedUntil").cloned().unwrap_or(Value::Null),
                "coolingUntil": conn.get("cooling_until").cloned().unwrap_or(Value::Null),
                "consecutiveUseCount": conn.get("consecutiveUseCount").cloned().unwrap_or(Value::Null),
            },
            "locks": conn_locks,
        }));
    }

    let primary = matching_conns.first().copied();
    let masked_primary = primary
        .and_then(|c| c.get("apiKey").or_else(|| c.get("accessToken")).and_then(|v| v.as_str()))
        .and_then(mask_secret);
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| format!("127.0.0.1:{}", state.config.port));
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let origin = format!("{proto}://{host}");

    let metadata_rec = meta_map.get(&full_model).cloned().unwrap_or(Value::Null);
    let metadata_sources = Value::Object(extract_metadata_sources(&metadata_rec));

    let provider_obj = json!({
        "id": provider_id,
        "alias": meta_entry.map(|m| m.alias.as_str()).unwrap_or(alias),
        "name": provider_name,
        "noAuth": no_auth,
        "website": Value::Null,
        "notice": Value::Null,
    });

    let usage_summary = primary.map(|p| {
        json!({
            "connections": matching_conns.len(),
            "lastBalance": p.get("last_balance").cloned().unwrap_or(Value::Null),
            "rateLimitedUntil": p.get("rateLimitedUntil").cloned().unwrap_or(Value::Null),
        })
    });

    Json(json!({
        "model": {
            "fullModel": full_model,
            "providerAlias": alias,
            "providerId": provider_id,
            "id": model_id,
            "name": model_id,
            "kind": kind,
        },
        "metadata": metadata_rec,
        "metadataSources": metadata_sources,
        "provider": provider_obj,
        "readiness": readiness,
        "lastProbe": last_probe,
        "probeHistory": history,
        "connections": safe_connections,
        "locks": locks_flat,
        "usage": usage_summary,
        "probe": {
            "kind": kind,
            "curl": build_probe_curl(&origin, &kind, &full_model, masked_primary.as_deref()),
        },
    }))
    .into_response()
}

const BOOTSTRAP_CAPABILITY_NAMES: &[&str] =
    &["tools", "vision", "jsonSchema", "reasoning", "streaming"];

pub(crate) fn normalize_synced_entry(raw: &Value, fallback_alias: &str) -> Option<Value> {
    let obj = raw.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;
    if obj.get("stale").and_then(|v| v.as_bool()).unwrap_or(false) {
        return None;
    }
    let storage_alias = obj
        .get("storageAlias")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("providerAlias")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| Some(fallback_alias).filter(|s| !s.is_empty()))
        .or_else(|| {
            obj.get("provider")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let m_type = obj
        .get("type")
        .or_else(|| obj.get("kind"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("llm");
    let full_model = obj
        .get("fullModel")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{storage_alias}/{id}"));
    let is_free = obj.get("isFree").and_then(|v| v.as_bool()).unwrap_or(false);
    let context_length = obj
        .get("contextLength")
        .or_else(|| obj.get("context_length"))
        .cloned()
        .unwrap_or(Value::Null);
    let manual = obj.get("manual").and_then(|v| v.as_bool()).unwrap_or(false);
    let source = obj
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("synced");

    Some(json!({
        "id": id,
        "name": name,
        "type": m_type,
        "storageAlias": storage_alias,
        "providerAlias": storage_alias,
        "fullModel": full_model,
        "isFree": is_free,
        "contextLength": context_length,
        "manual": manual,
        "source": source,
    }))
}

pub(crate) fn normalize_custom_entry(key: &str, raw: Value) -> Option<Value> {
    let mut obj = match raw {
        Value::Object(m) => m,
        _ => return None,
    };
    let mut key_parts = key.splitn(3, '|');
    let k_alias = key_parts.next().map(str::trim).filter(|s| !s.is_empty());
    let k_id = key_parts.next().map(str::trim).filter(|s| !s.is_empty());
    let k_type = key_parts.next().map(str::trim).filter(|s| !s.is_empty());

    let raw_id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| k_id.map(str::to_string))?;

    let existing_alias = obj
        .get("providerAlias")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (provider_alias, model_id) = if let Some(alias) = existing_alias {
        (alias, raw_id)
    } else if let Some(alias) = k_alias.filter(|_| key.contains('|')) {
        (alias.to_string(), raw_id)
    } else if let Some((alias, id_part)) = raw_id.split_once('/') {
        (alias.to_string(), id_part.to_string())
    } else {
        return None;
    };

    obj.insert("providerAlias".to_string(), Value::String(provider_alias));
    obj.insert("id".to_string(), Value::String(model_id.clone()));
    if obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        obj.insert("name".to_string(), Value::String(model_id));
    }
    if obj
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        obj.insert(
            "type".to_string(),
            Value::String(k_type.unwrap_or("llm").to_string()),
        );
    }
    Some(Value::Object(obj))
}

fn lean_test_result_rank(kind: &str) -> i32 {
    match kind.trim().to_ascii_lowercase().as_str() {
        "llm" => 2,
        "chat" => 1,
        _ => 0,
    }
}

fn build_lean_test_results(rows: Vec<(String, Value)>) -> serde_json::Map<String, Value> {
    let mut bare: HashMap<String, (i32, Value)> = HashMap::new();
    for (key, value) in rows {
        if !value.is_object() {
            continue;
        }
        if let Some((full_model, raw_kind)) = key.split_once("::") {
            if full_model.is_empty() {
                continue;
            }
            let raw_kind_lower = raw_kind.trim().to_ascii_lowercase();
            let norm_kind = match raw_kind_lower.as_str() {
                "chat" => "llm",
                "websearch" => "search",
                other => other,
            };
            let rank = lean_test_result_rank(norm_kind);
            let should_replace = bare
                .get(full_model)
                .map(|(prev_rank, _)| rank > *prev_rank)
                .unwrap_or(true);
            if should_replace {
                bare.insert(full_model.to_string(), (rank, value));
            }
        } else {
            bare.entry(key).or_insert((-1, value));
        }
    }

    let mut out = serde_json::Map::new();
    for (full_model, (_, val)) in bare {
        let status_norm = match val.get("status").and_then(|v| v.as_str()) {
            Some("ok") => Value::String("passed".to_string()),
            Some(s) => Value::String(s.to_string()),
            None => Value::Null,
        };
        out.insert(
            full_model,
            json!({
                "kind": val.get("kind").cloned().unwrap_or(Value::Null),
                "status": status_norm,
                "latencyMs": val.get("latencyMs").cloned().unwrap_or(Value::Null),
                "statusCode": val.get("statusCode").cloned().unwrap_or(Value::Null),
                "errorCode": val.get("errorCode").cloned().unwrap_or(Value::Null),
                "errorMessage": val.get("errorMessage").cloned().unwrap_or(Value::Null),
                "verdictNote": val.get("verdictNote").cloned().unwrap_or(Value::Null),
                "skipReason": val.get("skipReason").cloned().unwrap_or(Value::Null),
                "connectionId": val.get("connectionId").cloned().unwrap_or(Value::Null),
                "connectionName": val.get("connectionName").cloned().unwrap_or(Value::Null),
                "upstreamModel": val.get("upstreamModel").cloned().unwrap_or(Value::Null),
                "attemptCount": val.get("attemptCount").cloned().unwrap_or_else(|| json!(1)),
                "testedAt": val.get("testedAt").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    out
}

fn build_capabilities_summary(rows: Vec<(String, Value)>) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (id, record) in rows {
        let Some(src) = record.get("capabilities").and_then(|v| v.as_object()) else {
            continue;
        };
        let mut view = serde_json::Map::new();
        for name in BOOTSTRAP_CAPABILITY_NAMES {
            let Some(entry) = src.get(*name) else {
                continue;
            };
            if let Some(supported) = entry
                .get("supported")
                .and_then(|v| v.as_bool())
                .or_else(|| entry.as_bool())
            {
                view.insert(
                    (*name).to_string(),
                    json!({
                        "supported": supported,
                        "source": entry.get("source").cloned().unwrap_or(Value::Null),
                        "fetchedAt": entry.get("fetchedAt").cloned().unwrap_or(Value::Null),
                        "note": entry.get("note").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
        }
        if !view.is_empty() {
            out.insert(id, Value::Object(view));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn build_bootstrap_payload(
    connections: Vec<Value>,
    nodes: Vec<Value>,
    custom_rows: Vec<(String, Value)>,
    synced_rows: Vec<(String, Value)>,
    alias_rows: Vec<(String, Value)>,
    disabled_rows: Vec<(String, Value)>,
    blocked_rows: Vec<(String, Value)>,
    test_result_rows: Vec<(String, Value)>,
    metadata_rows: Vec<(String, Value)>,
) -> Value {
    let safe_nodes: Vec<Value> = nodes
        .into_iter()
        .map(crate::safety::sanitize_connection_json)
        .collect();
    let safe_connections = crate::routes::providers::serialize_safe_connections(connections, &safe_nodes);

    let custom_models: Vec<Value> = custom_rows
        .into_iter()
        .filter_map(|(k, v)| normalize_custom_entry(&k, v))
        .collect();

    let mut synced_models: Vec<Value> = Vec::new();
    let mut synced_index_by_full: HashMap<String, usize> = HashMap::new();
    for (kv_key, kv_val) in synced_rows {
        let mut push_entry = |item: &Value, alias: &str| {
            let Some(mut entry) = normalize_synced_entry(item, alias) else {
                return;
            };
            let full = entry
                .get("fullModel")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if full.is_empty() {
                return;
            }
            if let Some(&idx) = synced_index_by_full.get(&full) {
                let manual = entry.get("manual").and_then(|v| v.as_bool()).unwrap_or(false)
                    || synced_models[idx]
                        .get("manual")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                if let Some(m) = entry.as_object_mut() {
                    m.insert("manual".into(), Value::Bool(manual));
                }
                synced_models[idx] = entry;
            } else {
                synced_index_by_full.insert(full, synced_models.len());
                synced_models.push(entry);
            }
        };

        match &kv_val {
            Value::Array(arr) => {
                for item in arr {
                    push_entry(item, &kv_key);
                }
            }
            Value::Object(map) => {
                if map.get("id").and_then(|v| v.as_str()).is_some() {
                    let alias = kv_key.split_once('|').map(|(a, _)| a).unwrap_or(&kv_key);
                    push_entry(&kv_val, alias);
                } else if let Some(Value::Array(arr)) = map.get("models") {
                    for item in arr {
                        push_entry(item, &kv_key);
                    }
                } else {
                    for item in map.values() {
                        push_entry(item, &kv_key);
                    }
                }
            }
            _ => {}
        }
    }

    let aliases: serde_json::Map<String, Value> = alias_rows.into_iter().collect();
    let disabled: serde_json::Map<String, Value> = disabled_rows.into_iter().collect();
    let blocked: serde_json::Map<String, Value> = blocked_rows.into_iter().collect();
    let test_results = build_lean_test_results(test_result_rows);
    let capabilities = build_capabilities_summary(metadata_rows);

    json!({
        "connections": safe_connections,
        "nodes": safe_nodes,
        "customModels": custom_models,
        "syncedModels": synced_models,
        "aliases": aliases,
        "disabled": disabled,
        "disabledDetails": json!({}),
        "blocked": blocked,
        "testResults": test_results,
        "capabilities": capabilities,
    })
}

/// GET /api/models/bootstrap — Single cached catalog payload matching Node's contract.
pub async fn get_bootstrap(State(state): State<AppState>) -> Response {
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    match state
        .cache
        .get_or_load(&state.db, "models:bootstrap", "models", ttl, || async move {
            const SCOPES: [&str; 8] = [
                "customModels",
                "syncedModels",
                "modelAliases",
                "disabledModels",
                "modelBlocks",
                "modelTestResults",
                "modelMetadata",
                "disabledModelDetails",
            ];
            let (connections, nodes, mut scopes_map) = db
                .load_bootstrap_snapshot(&SCOPES)
                .await
                .map_err(|e| format!("Failed to load bootstrap snapshot: {e}"))?;

            let disabled_details = crate::routes::models::build_disabled_details_map(
                scopes_map.remove("disabledModelDetails").unwrap_or_default(),
            );
            let mut payload = build_bootstrap_payload(
                connections,
                nodes,
                scopes_map.remove("customModels").unwrap_or_default(),
                scopes_map.remove("syncedModels").unwrap_or_default(),
                scopes_map.remove("modelAliases").unwrap_or_default(),
                scopes_map.remove("disabledModels").unwrap_or_default(),
                scopes_map.remove("modelBlocks").unwrap_or_default(),
                scopes_map.remove("modelTestResults").unwrap_or_default(),
                scopes_map.remove("modelMetadata").unwrap_or_default(),
            );
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "disabledDetails".to_string(),
                    Value::Object(disabled_details),
                );
            }
            Ok(payload)
        })
        .await
    {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /api/models/bootstrap failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Failed to load models catalog" })),
            )
                .into_response()
        }
    }
}

/// POST /api/models/bootstrap
pub async fn bootstrap(State(state): State<AppState>) -> Response {
    let synced = state.db.kv_get_all("syncedModels").await.unwrap_or_default();
    let catalog = state.db.kv_get_all("modelCatalog").await.unwrap_or_default();
    Json(json!({
        "ok": true,
        "syncedProviders": synced.len(),
        "catalogEntries": catalog.len(),
    }))
    .into_response()
}

fn provider_auth_group(provider_id: &str, conn: &Value) -> String {
    const FREE_SET: &[&str] = &[
        "kiro",
        "gemini-cli",
        "gitlab",
        "codebuddy",
        "qoder",
        "iflow",
        "opencode",
    ];
    if let Some(auth_type) = conn.get("authType").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if auth_type == "oauth" && FREE_SET.contains(&provider_id) {
            return "free".to_string();
        }
        return auth_type.to_string();
    }
    if FREE_SET.contains(&provider_id) {
        return "free".to_string();
    }
    if crate::registry::is_custom_node_provider(provider_id) {
        return "compatible".to_string();
    }
    "apikey".to_string()
}

/// POST /api/providers/test-batch — tests saved connections concurrently in-process
/// supporting both `{ mode, providerId }` (UI) and `{ connectionIds }` / `{ ids }`.
pub async fn providers_test_batch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let mode_opt = body
        .get("mode")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let provider_id_opt = body
        .get("providerId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let explicit_ids: Vec<String> = body
        .get("connectionIds")
        .or_else(|| body.get("ids"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let target_ids: Vec<String> = if let Some(ref mode) = mode_opt {
        let all_conns = match state.db.list_connections().await {
            Ok(cs) => cs,
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": "Failed to load connections" })),
                )
                    .into_response();
            }
        };
        let active_conns: Vec<Value> = all_conns
            .into_iter()
            .filter(|c| c.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true))
            .collect();

        let filtered: Vec<Value> = match mode.as_str() {
            "provider" => {
                let Some(ref target_pid) = provider_id_opt else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "providerId is required when mode is 'provider'" })),
                    )
                        .into_response();
                };
                let norm_target = state.registry.normalize_id(target_pid);
                active_conns
                    .into_iter()
                    .filter(|c| {
                        let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                        p == target_pid || state.registry.normalize_id(p) == norm_target
                    })
                    .collect()
            }
            "oauth" => active_conns
                .into_iter()
                .filter(|c| {
                    let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                    provider_auth_group(p, c) == "oauth"
                })
                .collect(),
            "free" => active_conns
                .into_iter()
                .filter(|c| {
                    let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                    provider_auth_group(p, c) == "free"
                })
                .collect(),
            "apikey" => active_conns
                .into_iter()
                .filter(|c| {
                    let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                    provider_auth_group(p, c) == "apikey"
                })
                .collect(),
            "compatible" => active_conns
                .into_iter()
                .filter(|c| {
                    let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                    crate::registry::is_openai_compatible_provider(p)
                        || crate::registry::is_anthropic_compatible_provider(p)
                })
                .collect(),
            "all" => active_conns,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "Invalid mode. Use: provider, oauth, free, apikey, compatible, all"
                    })),
                )
                    .into_response();
            }
        };
        filtered
            .into_iter()
            .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect()
    } else if !explicit_ids.is_empty() {
        explicit_ids
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "mode or connectionIds[] is required" })),
        )
            .into_response();
    };

    let tested_at = chrono::Utc::now().to_rfc3339();
    if target_ids.is_empty() {
        return Json(json!({
            "mode": mode_opt,
            "providerId": provider_id_opt,
            "results": [],
            "summary": {
                "total": 0,
                "passed": 0,
                "failed": 0,
                "authIssues": 0,
                "inconclusive": 0,
            },
            "testedAt": tested_at,
        }))
        .into_response();
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(5));
    let mut handles = Vec::new();
    for (idx, id) in target_ids.into_iter().take(200).enumerate() {
        let permit = sem.clone().acquire_owned().await.ok();
        let st = state.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let (_status, data) = crate::routes::providers_extra::test_connection_inner(&st, &id).await;
            (idx, data)
        }));
    }

    let mut ordered = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(item) = h.await {
            ordered.push(item);
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let results: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    let total = results.len();
    let passed = results
        .iter()
        .filter(|r| r.get("valid").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let auth_issues = results
        .iter()
        .filter(|r| {
            !r.get("valid").and_then(|v| v.as_bool()).unwrap_or(false)
                && matches!(
                    r.get("diagnosis").and_then(|d| d.get("type")).and_then(|v| v.as_str()),
                    Some("auth_error" | "billing_quota" | "rate_limited")
                )
        })
        .count();
    let inconclusive = results
        .iter()
        .filter(|r| {
            !r.get("valid").and_then(|v| v.as_bool()).unwrap_or(false)
                && matches!(
                    r.get("diagnosis").and_then(|d| d.get("type")).and_then(|v| v.as_str()),
                    Some("timeout" | "network_error")
                )
        })
        .count();
    let failed = total.saturating_sub(passed);

    Json(json!({
        "mode": mode_opt,
        "providerId": provider_id_opt,
        "results": results,
        "summary": {
            "total": total,
            "passed": passed,
            "failed": failed,
            "authIssues": auth_issues,
            "inconclusive": inconclusive,
        },
        "testedAt": chrono::Utc::now().to_rfc3339(),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_payload_sanitizes_secrets_and_unifies_node_and_rust_layouts() {
        let connections = vec![json!({
            "id": "conn-1",
            "provider": "openai-compatible-abc",
            "name": "CustomConn",
            "isActive": true,
            "apiKey": "sk-top-secret-1",
            "accessToken": "at-top-secret-2",
            "refreshToken": "rt-top-secret-3",
            "providerSpecificData": {
                "baseUrl": "https://api.example.com/v1",
                "nodeName": "MyNode",
                "chatgptAccountId": "acct-9",
                "idToken": "jwt-secret-id",
                "clientSecret": "cs-nested-secret",
                "oauth": {
                    "refresh_token": "nested-rt-secret",
                    "scope": "read"
                }
            }
        })];
        let nodes = vec![json!({
            "id": "openai-compatible-abc",
            "name": "MyCustomNode",
            "prefix": "mc",
            "type": "openai-compatible",
            "apiKey": "node-secret-must-strip"
        })];
        let custom_rows = vec![
            (
                "openai|my-custom|llm".to_string(),
                json!({ "id": "my-custom", "name": "My Custom", "type": "llm" }),
            ),
            (
                "anthropic/claude-custom".to_string(),
                json!({ "id": "anthropic/claude-custom", "name": "Claude Custom" }),
            ),
        ];
        let synced_rows = vec![
            (
                "openai|gpt-4o".to_string(),
                json!({
                    "id": "gpt-4o",
                    "name": "GPT-4o",
                    "storageAlias": "openai",
                    "type": "llm",
                    "manual": false,
                    "stale": false
                }),
            ),
            (
                "openai|stale-model".to_string(),
                json!({
                    "id": "stale-model",
                    "storageAlias": "openai",
                    "stale": true
                }),
            ),
            (
                "mc".to_string(),
                json!([
                    { "id": "manual-1", "name": "Manual 1", "manual": true },
                    { "id": "synced-2", "name": "Synced 2", "manual": false }
                ]),
            ),
        ];
        let alias_rows = vec![("fast".to_string(), json!("openai/gpt-4o"))];
        let disabled_rows = vec![("openai".to_string(), json!(["gpt-3.5-turbo"]))];
        let blocked_rows = vec![("mc".to_string(), json!(["bad-model"]))];
        let test_result_rows = vec![
            (
                "openai/gpt-4o::image".to_string(),
                json!({ "kind": "image", "status": "failed", "statusCode": 400 }),
            ),
            (
                "openai/gpt-4o::llm".to_string(),
                json!({ "kind": "llm", "status": "ok", "latencyMs": 120, "extraHugeDebugBlob": "omit" }),
            ),
        ];
        let metadata_rows = vec![
            (
                "openai/gpt-4o".to_string(),
                json!({
                    "capabilities": {
                        "tools": { "supported": true, "source": "probe", "fetchedAt": "2026-01-01T00:00:00Z" },
                        "vision": { "supported": null, "source": "unknown" },
                        "reasoning": { "supported": false, "source": "probe" }
                    }
                }),
            ),
            (
                "openai/no-caps".to_string(),
                json!({ "capabilities": {} }),
            ),
        ];

        let payload = build_bootstrap_payload(
            connections,
            nodes,
            custom_rows,
            synced_rows,
            alias_rows,
            disabled_rows,
            blocked_rows,
            test_result_rows,
            metadata_rows,
        );

        let dumped = serde_json::to_string(&payload).unwrap();
        for secret in [
            "sk-top-secret-1",
            "at-top-secret-2",
            "rt-top-secret-3",
            "jwt-secret-id",
            "cs-nested-secret",
            "nested-rt-secret",
            "node-secret-must-strip",
        ] {
            assert!(!dumped.contains(secret), "secret leaked: {secret}");
        }

        let conn0 = &payload["connections"][0];
        assert_eq!(conn0["providerName"], "MyCustomNode");
        assert_eq!(conn0["providerSpecificData"]["baseUrl"], "https://api.example.com/v1");
        assert_eq!(conn0["providerSpecificData"]["chatgptAccountId"], "acct-9");
        assert_eq!(conn0["providerSpecificData"]["oauth"]["scope"], "read");

        let synced = payload["syncedModels"].as_array().unwrap();
        assert_eq!(synced.len(), 3);
        assert!(synced.iter().any(|m| m["fullModel"] == "openai/gpt-4o"));
        assert!(synced.iter().any(|m| m["fullModel"] == "mc/manual-1" && m["manual"] == true));
        assert!(!synced.iter().any(|m| m["id"] == "stale-model"));

        let custom = payload["customModels"].as_array().unwrap();
        assert_eq!(custom[0]["providerAlias"], "openai");
        assert_eq!(custom[0]["id"], "my-custom");
        assert_eq!(custom[1]["providerAlias"], "anthropic");
        assert_eq!(custom[1]["id"], "claude-custom");

        assert_eq!(payload["aliases"]["fast"], "openai/gpt-4o");
        assert_eq!(payload["disabled"]["openai"][0], "gpt-3.5-turbo");
        assert_eq!(payload["blocked"]["mc"][0], "bad-model");

        let tr = &payload["testResults"]["openai/gpt-4o"];
        assert_eq!(tr["kind"], "llm");
        assert_eq!(tr["status"], "passed");
        assert!(tr.get("extraHugeDebugBlob").is_none());

        assert_eq!(payload["capabilities"]["openai/gpt-4o"]["tools"]["supported"], true);
        assert_eq!(payload["capabilities"]["openai/gpt-4o"]["reasoning"]["supported"], false);
        assert!(payload["capabilities"]["openai/gpt-4o"].get("vision").is_none());
        assert!(payload["capabilities"].get("openai/no-caps").is_none());
    }
}
