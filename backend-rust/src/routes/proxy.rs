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
    connection_name: Option<String>,
}

pub(crate) fn internal_probe_timeout(
    headers: &HeaderMap,
    state: &AppState,
    default_secs: u64,
) -> std::time::Duration {
    if let (Some(cli), Some(ms_hdr)) = (
        headers.get("x-9r-cli-token").and_then(|v| v.to_str().ok()),
        headers.get("x-9r-probe-timeout-ms").and_then(|v| v.to_str().ok()),
    ) {
        if crate::auth::constant_time_eq_str(cli, &state.cli_token) {
            if let Ok(ms) = ms_hdr.trim().parse::<u64>() {
                return std::time::Duration::from_millis(ms.clamp(5_000, 120_000));
            }
        }
    }
    std::time::Duration::from_secs(default_secs)
}

pub(crate) async fn check_proxy_auth(state: &AppState, headers: &HeaderMap) -> Result<bool, StatusCode> {
    // Allow internal probe traffic authenticated with the machine CLI token
    if let Some(cli) = headers.get("x-9r-cli-token").and_then(|v| v.to_str().ok()) {
        if crate::auth::constant_time_eq_str(cli, &state.cli_token) {
            return Ok(true);
        }
    }
    let require_key = std::env::var("REQUIRE_API_KEY")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    if !require_key {
        let settings = state
            .db
            .get_settings()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let settings_require = settings
            .get("requireApiKey")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !settings_require {
            return Ok(true);
        }
    }
    if let Some(key) = extract_api_key(headers) {
        return state
            .db
            .validate_api_key(&key)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(false)
}

pub(crate) fn proxy_auth_error_response(status: StatusCode) -> Response {
    if status == StatusCode::SERVICE_UNAVAILABLE {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": { "message": "Authentication service temporarily unavailable", "type": "server_error" } })),
        )
            .into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": { "message": "Invalid API key", "type": "authentication_error" } })),
    )
        .into_response()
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
    let db = state.db.clone();
    let ttl = state.cache.config.catalog_ttl;
    let routing_item = state
        .cache
        .get_or_load(&state.db, "proxy:routing_inputs", "v1_models", ttl, || async move {
            const SCOPES: [&str; 3] = ["modelAliases", "disabledModels", "modelBlocks"];
            let (combos_res, connections_res, nodes_res, scopes_res) = tokio::join!(
                db.list_combos(),
                db.list_connections(),
                db.list_provider_nodes(),
                db.kv_get_scopes(&SCOPES),
            );
            let combos = combos_res.map_err(|e| format!("combos: {e}"))?;
            let connections = connections_res.map_err(|e| format!("connections: {e}"))?;
            let nodes = nodes_res.map_err(|e| format!("nodes: {e}"))?;
            let mut scopes = scopes_res.map_err(|e| format!("scopes: {e}"))?;
            let aliases_map: serde_json::Map<String, Value> = scopes
                .remove("modelAliases")
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, v)| v.is_string())
                .collect();
            let disabled_list: Vec<String> = build_disabled_or_blocked_set(
                scopes.remove("disabledModels").unwrap_or_default(),
            )
            .into_iter()
            .collect();
            let blocked_list: Vec<String> = build_disabled_or_blocked_set(
                scopes.remove("modelBlocks").unwrap_or_default(),
            )
            .into_iter()
            .collect();
            Ok(json!({
                "combos": combos,
                "connections": connections,
                "nodes": nodes,
                "aliases": aliases_map,
                "disabled": disabled_list,
                "blocked": blocked_list,
            }))
        })
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Database unavailable".to_string()))?;

    let empty_arr = Vec::new();
    let combos = routing_item
        .value
        .get("combos")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_arr);
    let connections = routing_item
        .value
        .get("connections")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_arr);
    let nodes = routing_item
        .value
        .get("nodes")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_arr);
    let disabled_set: HashSet<String> = routing_item
        .value
        .get("disabled")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let blocked_set: HashSet<String> = routing_item
        .value
        .get("blocked")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut targets = Vec::new();
    let mut matched_combo_name = None;
    let mut skipped_disabled = 0usize;
    let mut skipped_blocked = 0usize;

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
    expand_combo(state, raw_model, combos, &mut visited, &mut refs, &mut matched_combo_name);

    // Resolve aliases loaded alongside routing tables
    let aliases: std::collections::HashMap<String, String> = routing_item
        .value
        .get("aliases")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    for r in refs {
        let resolved_ref = aliases.get(&r).cloned().unwrap_or(r);
        let Some((alias, model_id)) = resolved_ref.split_once('/') else {
            continue;
        };
        let mut provider_id = state.registry.normalize_id(alias);
        if provider_id == alias && !is_custom_node_provider(&provider_id) {
            if let Some(node_id) = nodes.iter().find_map(|n| {
                let pfx = n.get("prefix").and_then(|v| v.as_str()).unwrap_or("").trim();
                let id = n.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                if !pfx.is_empty() && !id.is_empty() && pfx.eq_ignore_ascii_case(alias) {
                    Some(id.to_string())
                } else {
                    None
                }
            }).or_else(|| {
                connections.iter().find_map(|c| {
                    let pfx = c
                        .get("providerSpecificData")
                        .and_then(|p| p.get("prefix"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let p = c.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if !pfx.is_empty() && !p.is_empty() && pfx.eq_ignore_ascii_case(alias) {
                        Some(p.to_string())
                    } else {
                        None
                    }
                })
            }) {
                provider_id = node_id;
            }
        }
        let is_custom = is_custom_node_provider(&provider_id);
        let meta = state.registry.get(&provider_id);

        let mut candidate_keys = vec![
            format!("{alias}/{model_id}"),
            format!("{provider_id}/{model_id}"),
        ];
        if let Some(m) = meta {
            candidate_keys.push(format!("{}/{model_id}", m.alias));
        }
        if let Some(node_pfx) = nodes.iter().find_map(|n| {
            if n.get("id").and_then(|v| v.as_str()) == Some(provider_id.as_str()) {
                n.get("prefix")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            } else {
                None
            }
        }) {
            candidate_keys.push(format!("{node_pfx}/{model_id}"));
        }

        if candidate_keys.iter().any(|k| blocked_set.contains(k)) {
            skipped_blocked += 1;
            continue;
        }
        if candidate_keys.iter().any(|k| disabled_set.contains(k)) {
            skipped_disabled += 1;
            continue;
        }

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
                            connection_name: None,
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
            let conn_name = conn
                .get("name")
                .or_else(|| conn.get("email"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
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
                connection_name: conn_name,
            });
        }
    }

    if targets.is_empty() {
        if skipped_blocked > 0 && skipped_disabled == 0 {
            return Err((
                StatusCode::FORBIDDEN,
                format!("Model '{raw_model}' is blocked"),
            ));
        }
        if skipped_disabled > 0 || skipped_blocked > 0 {
            return Err((
                StatusCode::NOT_FOUND,
                format!("All target models for '{raw_model}' are disabled or blocked"),
            ));
        }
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

fn build_disabled_or_blocked_set(rows: Vec<(String, Value)>) -> HashSet<String> {
    let mut set = HashSet::new();
    for (k, v) in rows {
        if let Some((alias, mid)) = k.split_once('/') {
            let a = alias.trim();
            let m = mid.trim();
            if !a.is_empty() && !m.is_empty() && (v.as_bool() == Some(true) || v.is_object()) {
                set.insert(format!("{a}/{m}"));
                continue;
            }
        }
        let alias = k.trim();
        if alias.is_empty() {
            continue;
        }
        if let Some(arr) = v.as_array() {
            for item in arr {
                if let Some(mid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if mid.contains('/') {
                        set.insert(mid.to_string());
                    } else {
                        set.insert(format!("{alias}/{mid}"));
                    }
                }
            }
        } else if let Some(obj) = v.as_object() {
            for (mk, mv) in obj {
                let m = mk.trim();
                if !m.is_empty() && (mv.as_bool() == Some(true) || mv.is_object()) {
                    set.insert(format!("{alias}/{m}"));
                }
            }
        }
    }
    set
}

fn infer_catalog_kind(id: &str) -> &'static str {
    let lower = id.to_ascii_lowercase();
    if lower.contains("embed") {
        "embedding"
    } else if lower.contains("dall-e")
        || lower.contains("imagen")
        || lower.contains("flux")
        || lower.contains("sdxl")
    {
        "image"
    } else if lower.contains("sora")
        || lower.contains("veo")
        || lower.contains("kling")
        || lower.contains("video")
    {
        "video"
    } else if lower.contains("whisper") || lower.contains("transcrib") || lower.contains("stt") {
        "stt"
    } else if lower.contains("tts") || lower.contains("speech") {
        "tts"
    } else {
        "llm"
    }
}

pub(crate) async fn get_cached_v1_catalog(
    state: &AppState,
) -> Result<std::sync::Arc<crate::cache::CachedItem>, String> {
    let db = state.db.clone();
    let registry = state.registry.clone();
    let ttl = state.cache.config.catalog_ttl;

    state
        .cache
        .get_or_load(&state.db, "v1:catalog", "v1_models", ttl, || async move {
            const SCOPES: [&str; 5] = [
                "customModels",
                "modelAliases",
                "syncedModels",
                "disabledModels",
                "modelBlocks",
            ];
            let (combos_res, conns_res, nodes_res, scopes_res) = tokio::join!(
                db.list_combos(),
                db.list_connections(),
                db.list_provider_nodes(),
                db.kv_get_scopes(&SCOPES),
            );
            let combos = combos_res.map_err(|e| format!("Failed to load combos: {e}"))?;
            let connections =
                conns_res.map_err(|e| format!("Failed to load connections: {e}"))?;
            let nodes = nodes_res.map_err(|e| format!("Failed to load nodes: {e}"))?;
            let mut scopes = scopes_res.map_err(|e| format!("Failed to load scopes: {e}"))?;

            let custom_rows = scopes.remove("customModels").unwrap_or_default();
            let alias_rows = scopes.remove("modelAliases").unwrap_or_default();
            let synced_rows = scopes.remove("syncedModels").unwrap_or_default();
            let disabled_set =
                build_disabled_or_blocked_set(scopes.remove("disabledModels").unwrap_or_default());
            let blocked_set =
                build_disabled_or_blocked_set(scopes.remove("modelBlocks").unwrap_or_default());

            let mut label_by_alias: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for n in &nodes {
                let id = n.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let name = n.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let prefix = n.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
                if !name.is_empty() {
                    if !id.is_empty() {
                        label_by_alias.insert(id.to_string(), name.to_string());
                    }
                    if !prefix.is_empty() {
                        label_by_alias.insert(prefix.to_string(), name.to_string());
                    }
                }
            }
            for c in &connections {
                let prov = c.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                let pfx = c
                    .get("providerSpecificData")
                    .and_then(|p| p.get("prefix"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let nname = c
                    .get("providerSpecificData")
                    .and_then(|p| p.get("nodeName"))
                    .and_then(|v| v.as_str())
                    .or_else(|| registry.get(prov).map(|m| m.name.as_str()))
                    .unwrap_or("");
                if !nname.is_empty() {
                    if !prov.is_empty() {
                        label_by_alias
                            .entry(prov.to_string())
                            .or_insert_with(|| nname.to_string());
                    }
                    if !pfx.is_empty() {
                        label_by_alias
                            .entry(pfx.to_string())
                            .or_insert_with(|| nname.to_string());
                    }
                }
            }

            let is_hidden_model = |alias: &str, model_id: &str| -> bool {
                let norm_prov = registry.normalize_id(alias);
                let canon_alias = registry
                    .get(&norm_prov)
                    .map(|m| m.alias.as_str())
                    .unwrap_or(alias);
                let keys = [
                    format!("{alias}/{model_id}"),
                    format!("{norm_prov}/{model_id}"),
                    format!("{canon_alias}/{model_id}"),
                ];
                keys.iter()
                    .any(|k| disabled_set.contains(k) || blocked_set.contains(k))
            };

            let created = chrono::Utc::now().timestamp();
            let mut seen = HashSet::new();
            let mut data: Vec<Value> = Vec::new();

            let mut push_entry = |id: String, owned_by: String, kind: String| {
                if !id.is_empty() && seen.insert(id.clone()) {
                    data.push(json!({
                        "id": id,
                        "object": "model",
                        "created": created,
                        "owned_by": owned_by,
                        "kind": kind,
                    }));
                }
            };

            for c in combos {
                if let Some(name) = c.get("name").and_then(|v| v.as_str()) {
                    let kind = c
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("llm")
                        .to_string();
                    push_entry(name.to_string(), "ultraroute-combo".to_string(), kind);
                }
            }

            for (alias, target) in alias_rows {
                let target_str = target.as_str().unwrap_or(&alias);
                let kind = infer_catalog_kind(target_str).to_string();
                push_entry(alias, "ultraroute-alias".to_string(), kind);
            }

            for (key, val) in custom_rows {
                let Some(norm) = crate::routes::models_extra::normalize_custom_entry(&key, val)
                else {
                    continue;
                };
                let alias = norm
                    .get("providerAlias")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let model_id = norm.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if alias.is_empty() || model_id.is_empty() || is_hidden_model(alias, model_id) {
                    continue;
                }
                let kind = norm
                    .get("type")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty() && *s != "llm")
                    .map(str::to_string)
                    .unwrap_or_else(|| infer_catalog_kind(model_id).to_string());
                let full = if model_id.starts_with(&format!("{alias}/")) {
                    model_id.to_string()
                } else {
                    format!("{alias}/{model_id}")
                };
                let owned_by = label_by_alias
                    .get(alias)
                    .cloned()
                    .unwrap_or_else(|| "custom".to_string());
                push_entry(full, owned_by, kind);
            }

            for (kv_key, kv_val) in synced_rows {
                let mut handle_item = |raw: &Value, fallback_alias: &str| {
                    let Some(entry) =
                        crate::routes::models_extra::normalize_synced_entry(raw, fallback_alias)
                    else {
                        return;
                    };
                    let alias = entry
                        .get("storageAlias")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let model_id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let full = entry
                        .get("fullModel")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if alias.is_empty()
                        || model_id.is_empty()
                        || full.is_empty()
                        || is_hidden_model(alias, model_id)
                    {
                        return;
                    }
                    let explicit_type = entry
                        .get("type")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("llm");
                    let kind = if explicit_type == "llm" {
                        infer_catalog_kind(model_id).to_string()
                    } else {
                        explicit_type.to_string()
                    };
                    let owned_by = label_by_alias
                        .get(alias)
                        .cloned()
                        .unwrap_or_else(|| alias.to_string());
                    push_entry(full.to_string(), owned_by, kind);
                };

                match &kv_val {
                    Value::Array(arr) => {
                        for item in arr {
                            handle_item(item, &kv_key);
                        }
                    }
                    Value::Object(map) => {
                        if map.get("id").and_then(|v| v.as_str()).is_some() {
                            let alias = kv_key.split_once('|').map(|(a, _)| a).unwrap_or(&kv_key);
                            handle_item(&kv_val, alias);
                        } else if let Some(Value::Array(arr)) = map.get("models") {
                            for item in arr {
                                handle_item(item, &kv_key);
                            }
                        } else {
                            for item in map.values() {
                                handle_item(item, &kv_key);
                            }
                        }
                    }
                    _ => {}
                }
            }

            Ok(json!({ "object": "list", "data": data }))
        })
        .await
}

/// GET /v1/models
pub async fn list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match check_proxy_auth(&state, &headers).await {
        Ok(true) => {}
        Ok(false) => return proxy_auth_error_response(StatusCode::UNAUTHORIZED),
        Err(st) => return proxy_auth_error_response(st),
    }

    match get_cached_v1_catalog(&state).await {
        Ok(item) => item.to_json_response(),
        Err(err) => {
            tracing::warn!(error = %err, "GET /v1/models failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "message": "Models catalog temporarily unavailable", "type": "server_error" } })),
            )
                .into_response()
        }
    }
}

/// POST /v1/chat/completions — supports true SSE streaming, cancellation,
/// combo strategies (priority/round-robin/random), connection failover, and async usage logging.
pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    match check_proxy_auth(&state, &headers).await {
        Ok(true) => {}
        Ok(false) => return proxy_auth_error_response(StatusCode::UNAUTHORIZED),
        Err(st) => return proxy_auth_error_response(st),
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

        let mut req = if let Some(raw_bytes) = prepared.raw_body.take() {
            let ct = prepared
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.as_str())
                .unwrap_or("application/octet-stream");
            state.stream_client.post(&prepared.url).header("content-type", ct).body(raw_bytes)
        } else {
            state.stream_client.post(&prepared.url).json(&prepared.body)
        };
        if !is_stream {
            req = req.timeout(internal_probe_timeout(&headers, &state, 120));
        }
        for (k, v) in &prepared.headers {
            if !k.eq_ignore_ascii_case("content-type") {
                req = req.header(k.as_str(), v.as_str());
            }
        }
        let upstream_resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                last_status = if err.is_timeout() {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                last_err = if err.is_timeout() {
                    format!("Upstream request timed out: {}", redact_secrets(&err.to_string()))
                } else {
                    redact_secrets(&err.to_string())
                };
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
        if let Some(cname) = target.connection_name.as_deref() {
            if let Ok(v) = HeaderValue::from_str(cname) {
                resp.headers_mut().insert("x-9r-connection-name", v);
            }
        }
        if let Ok(v) = HeaderValue::from_str(&target.model_id) {
            resp.headers_mut().insert("x-9r-upstream-model", v);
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
    default_timeout_secs: u64,
) -> Response {
    match check_proxy_auth(&state, &headers).await {
        Ok(true) => {}
        Ok(false) => return proxy_auth_error_response(StatusCode::UNAUTHORIZED),
        Err(st) => return proxy_auth_error_response(st),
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

    let req_timeout = internal_probe_timeout(&headers, &state, default_timeout_secs);
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_err = "Upstream request failed".to_string();

    for target in targets {
        let mut upstream_body = body.clone();
        if let Some(m) = upstream_body.as_object_mut() {
            m.insert("model".into(), Value::String(target.model_id.clone()));
        }
        let req = apply_auth(
            state
                .stream_client
                .post(&target.base_url)
                .timeout(req_timeout)
                .json(&upstream_body),
            &target,
        );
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
                if let Some(cname) = target.connection_name.as_deref() {
                    if let Ok(v) = HeaderValue::from_str(cname) {
                        out.headers_mut().insert("x-9r-connection-name", v);
                    }
                }
                if let Ok(v) = HeaderValue::from_str(&target.model_id) {
                    out.headers_mut().insert("x-9r-upstream-model", v);
                }
                return out;
            }
            Err(err) => {
                if err.is_timeout() {
                    last_status = StatusCode::GATEWAY_TIMEOUT;
                    last_err = format!("Upstream request timed out: {}", redact_secrets(&err.to_string()));
                } else {
                    last_status = StatusCode::BAD_GATEWAY;
                    last_err = redact_secrets(&err.to_string());
                }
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
    proxy_simple(state, headers, body, "/embeddings", "/v1/embeddings", 60).await
}

pub async fn image_generations(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/images/generations", "/v1/images/generations", 60).await
}

pub async fn audio_speech(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/audio/speech", "/v1/audio/speech", 60).await
}

pub async fn video_generations(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    proxy_simple(state, headers, body, "/video/generations", "/v1/video/generations", 120).await
}

pub async fn audio_transcriptions(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> Response {
    match check_proxy_auth(&state, &headers).await {
        Ok(true) => {}
        Ok(false) => return proxy_auth_error_response(StatusCode::UNAUTHORIZED),
        Err(st) => return proxy_auth_error_response(st),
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
    let req_timeout = internal_probe_timeout(&headers, &state, 60);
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

    match apply_auth(
        state
            .stream_client
            .post(&target.base_url)
            .timeout(req_timeout)
            .multipart(form),
        target,
    )
    .send()
    .await
    {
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
            if let Some(cname) = target.connection_name.as_deref() {
                if let Ok(v) = HeaderValue::from_str(cname) {
                    out.headers_mut().insert("x-9r-connection-name", v);
                }
            }
            if let Ok(v) = HeaderValue::from_str(&target.model_id) {
                out.headers_mut().insert("x-9r-upstream-model", v);
            }
            out
        }
        Err(err) => {
            let (st, msg) = if err.is_timeout() {
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("Upstream request timed out: {}", redact_secrets(&err.to_string())),
                )
            } else {
                (StatusCode::BAD_GATEWAY, redact_secrets(&err.to_string()))
            };
            (st, Json(json!({ "error": { "message": msg } }))).into_response()
        }
    }
}
