//! Native Rust implementations of:
//! - POST /api/automation/cloudflare-ai (pure HTTPS Workers AI token provisioning)
//! - POST /api/models/metadata/refresh (OpenRouter + models.dev catalog enrichment)

use crate::safety::{redact_secrets, validate_external_url};
use crate::state::AppState;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const CF_API_DEFAULT: &str = "https://api.cloudflare.com/client/v4";
const OPENROUTER_CATALOG_DEFAULT: &str = "https://openrouter.ai/api/v1/models";
const MODELSDEV_CATALOG_DEFAULT: &str = "https://models.dev/api.json";

const CATALOG_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const SHAPE_PROBE_TIMEOUT_MS: u64 = 2000;
const FETCH_TIMEOUT_MS: u64 = 6000;

fn env_url_override(var_name: &str, default_url: &str, allow_private: bool) -> String {
    if allow_private {
        if let Ok(v) = std::env::var(var_name) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.trim_end_matches('/').to_string();
            }
        }
    }
    default_url.to_string()
}

// ============================================================================
// CLOUDFLARE WORKERS AI TOKEN SETUP
// ============================================================================

async fn cf_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    global_api_key: &str,
    email: &str,
    body: Option<&Value>,
    allow_private: bool,
) -> Result<Value, String> {
    validate_external_url(url, allow_private)?;
    let mut req = client
        .request(method, url)
        .header("X-Auth-Key", global_api_key)
        .header("X-Auth-Email", email)
        .header(header::CONTENT_TYPE, "application/json")
        .timeout(Duration::from_secs(20));
    if let Some(payload) = body {
        req = req.json(payload);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| redact_secrets(&e.to_string()))?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !data.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
        let msg = data
            .get("errors")
            .and_then(|e| e.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("message"))
            .and_then(|m| m.as_str())
            .map(redact_secrets)
            .unwrap_or_else(|| format!("Cloudflare API error (HTTP {})", status.as_u16()));
        return Err(msg);
    }
    Ok(data.get("result").cloned().unwrap_or(Value::Null))
}

fn find_permission_group<'a>(groups: &'a [Value], kind: &str) -> Option<&'a str> {
    let exact_a = format!("Workers AI {kind}");
    let exact_b = format!("Workers AI:{kind}");
    if let Some(g) = groups.iter().find(|g| {
        let name = g.get("name").and_then(|v| v.as_str()).unwrap_or("");
        name == exact_a || name == exact_b
    }) {
        return g.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    }
    let kind_lc = kind.to_ascii_lowercase();
    groups
        .iter()
        .find(|g| {
            let name = g
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            name.contains("workers ai") && name.contains(&kind_lc)
        })
        .and_then(|g| g.get("id").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
}

/// POST /api/automation/cloudflare-ai — create a scoped Workers AI API token and upsert connection.
pub async fn cloudflare_ai_setup(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let global_api_key = body
        .get("globalApiKey")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let email = body
        .get("email")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let token_name = body
        .get("tokenName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("9router Workers AI");

    if global_api_key.is_empty() || email.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "globalApiKey and email are required" })),
        )
            .into_response();
    }

    let allow_private = state.config.allow_private_upstreams;
    let cf_base = env_url_override("CLOUDFLARE_API_BASE", CF_API_DEFAULT, allow_private);

    // 1. List accounts -> take first
    let accounts_val = match cf_request(
        &state.http_client,
        reqwest::Method::GET,
        &format!("{cf_base}/accounts?per_page=1"),
        global_api_key,
        email,
        None,
        allow_private,
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": msg }))).into_response();
        }
    };
    let Some(account) = accounts_val.as_array().and_then(|a| a.first()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "No Cloudflare accounts found for this credential" })),
        )
            .into_response();
    };
    let account_id = account
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let account_name = account
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Cloudflare")
        .trim()
        .to_string();
    if account_id.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "Cloudflare account response missing id" })),
        )
            .into_response();
    }

    // 2. Get permission groups -> find Workers AI Read + Edit
    let perm_val = match cf_request(
        &state.http_client,
        reqwest::Method::GET,
        &format!("{cf_base}/accounts/{account_id}/tokens/permission_groups"),
        global_api_key,
        email,
        None,
        allow_private,
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": msg }))).into_response();
        }
    };
    let groups = perm_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let read_id = find_permission_group(groups, "Read");
    let edit_id = find_permission_group(groups, "Edit");
    let (Some(read_id), Some(edit_id)) = (read_id, edit_id) else {
        let avail: Vec<&str> = groups
            .iter()
            .filter_map(|g| g.get("name").and_then(|v| v.as_str()))
            .collect();
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("Workers AI permission groups not found. Available: {}", avail.join(", "))
            })),
        )
            .into_response();
    };

    // 3. Create scoped token
    let resource_key = format!("com.cloudflare.api.account.{account_id}");
    let mut resources = Map::new();
    resources.insert(resource_key, Value::String("*".to_string()));
    let token_payload = json!({
        "name": token_name,
        "policies": [{
            "effect": "allow",
            "permission_groups": [
                { "id": read_id },
                { "id": edit_id }
            ],
            "resources": Value::Object(resources)
        }]
    });
    let token_res = match cf_request(
        &state.http_client,
        reqwest::Method::POST,
        &format!("{cf_base}/user/tokens"),
        global_api_key,
        email,
        Some(&token_payload),
        allow_private,
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": msg }))).into_response();
        }
    };
    let new_token = token_res
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let token_id = token_res
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if new_token.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "Cloudflare did not return a created token value" })),
        )
            .into_response();
    }

    // 4. Upsert cloudflare-ai connection
    let now = chrono::Utc::now().to_rfc3339();
    let existing = state
        .db
        .list_connections()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.get("provider").and_then(|v| v.as_str()) == Some("cloudflare-ai"));

    let (conn_id, conn_obj, event_kind) = if let Some(mut old) = existing {
        let id = old
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(map) = old.as_object_mut() {
            map.insert("apiKey".to_string(), Value::String(new_token));
            let mut psd = map
                .get("providerSpecificData")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            psd.insert("accountId".to_string(), Value::String(account_id.clone()));
            map.insert("providerSpecificData".to_string(), Value::Object(psd));
            if map
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .is_empty()
            {
                map.insert(
                    "name".to_string(),
                    Value::String(format!("Cloudflare ({account_name})")),
                );
            }
            map.insert("updatedAt".to_string(), Value::String(now));
        }
        (id, old, "updated")
    } else {
        let id = uuid::Uuid::new_v4().to_string();
        let created = json!({
            "id": id,
            "provider": "cloudflare-ai",
            "authType": "apikey",
            "name": format!("Cloudflare ({account_name})"),
            "apiKey": new_token,
            "email": "",
            "priority": 1,
            "globalPriority": Value::Null,
            "defaultModel": Value::Null,
            "providerSpecificData": { "accountId": account_id },
            "isActive": true,
            "testStatus": "unknown",
            "createdAt": now,
            "updatedAt": now,
        });
        (id, created, "created")
    };

    if state.db.upsert_connection(&conn_obj).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save Cloudflare AI connection" })),
        )
            .into_response();
    }
    state.notify_connection_change(event_kind, Some(&conn_id), Some("cloudflare-ai")).await;

    // Never echo secrets (globalApiKey or newly created token value) in response.
    Json(json!({
        "ok": true,
        "accountId": account_id,
        "accountName": account_name,
        "tokenId": token_id,
        "connectionId": conn_id,
        "message": format!("Token created and saved! Account: {account_name} ({account_id})")
    }))
    .into_response()
}

// ============================================================================
// MODEL CATALOG ENRICHMENT (OpenRouter + models.dev)
// ============================================================================

#[derive(Clone, Debug, Default)]
struct CatalogEntry {
    id: String,
    context_length: Option<f64>,
    max_output_tokens: Option<f64>,
    pricing: Option<Value>,
    modalities: Option<Value>,
    params: Option<Vec<String>>,
    capabilities: Option<Map<String, Value>>,
}

fn catalog_enrichment_enabled() -> bool {
    let raw = std::env::var("MODEL_CATALOG_ENRICH")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    !matches!(raw.as_str(), "off" | "0" | "false" | "disabled")
}

fn non_neg_num(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    let n = if let Some(f) = v.as_f64() {
        f
    } else if let Some(s) = v.as_str() {
        s.trim().parse::<f64>().ok()?
    } else {
        return None;
    };
    if n.is_finite() && n >= 0.0 {
        Some(n)
    } else {
        None
    }
}

fn per_million(v: Option<&Value>) -> Option<f64> {
    non_neg_num(v).map(|n| n * 1e6)
}

fn string_list(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in arr {
        let s = item.as_str().unwrap_or("").trim().to_ascii_lowercase();
        if !s.is_empty() && s.len() <= 60 && seen.insert(s.clone()) {
            out.push(s);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn capability_flags(
    tool_call: Option<bool>,
    json_schema: Option<bool>,
    reasoning: Option<bool>,
    vision: Option<bool>,
) -> Option<Map<String, Value>> {
    let mut caps = Map::new();
    if let Some(b) = tool_call {
        caps.insert("tools".to_string(), Value::Bool(b));
    }
    if let Some(b) = json_schema {
        caps.insert("jsonSchema".to_string(), Value::Bool(b));
    }
    if let Some(b) = reasoning {
        caps.insert("reasoning".to_string(), Value::Bool(b));
    }
    if let Some(b) = vision {
        caps.insert("vision".to_string(), Value::Bool(b));
    }
    if caps.is_empty() {
        None
    } else {
        Some(caps)
    }
}

fn parse_openrouter_pricing(pricing: Option<&Value>) -> Option<Value> {
    let p = pricing?.as_object()?;
    let input = per_million(p.get("prompt").or_else(|| p.get("input")));
    let output = per_million(p.get("completion").or_else(|| p.get("output")));
    let cache_read = per_million(p.get("input_cache_read").or_else(|| p.get("cache_read")));
    let cache_write = per_million(p.get("input_cache_write").or_else(|| p.get("cache_write")));
    if input.is_none() && output.is_none() && cache_read.is_none() && cache_write.is_none() {
        return None;
    }
    Some(json!({
        "input": input,
        "output": output,
        "cacheRead": cache_read,
        "cacheWrite": cache_write,
        "per": "1M",
        "currency": "USD"
    }))
}

fn parse_modelsdev_pricing(cost: Option<&Value>) -> Option<Value> {
    let c = cost?.as_object()?;
    let input = non_neg_num(c.get("input"));
    let output = non_neg_num(c.get("output"));
    let cache_read = non_neg_num(c.get("cache_read").or_else(|| c.get("cacheRead")));
    let cache_write = non_neg_num(c.get("cache_write").or_else(|| c.get("cacheWrite")));
    if input.is_none() && output.is_none() && cache_read.is_none() && cache_write.is_none() {
        return None;
    }
    Some(json!({
        "input": input,
        "output": output,
        "cacheRead": cache_read,
        "cacheWrite": cache_write,
        "per": "1M",
        "currency": "USD"
    }))
}

fn parse_openrouter(val: &Value) -> Vec<CatalogEntry> {
    let list = val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());
    let Some(list) = list else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in list {
        let Some(id) = raw.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let params = string_list(raw.get("supported_parameters"));
        let input_mods = string_list(
            raw.get("architecture")
                .and_then(|a| a.get("input_modalities")),
        );
        let output_mods = string_list(
            raw.get("architecture")
                .and_then(|a| a.get("output_modalities")),
        );
        let caps = capability_flags(
            params.as_ref().and_then(|p| {
                if p.iter().any(|x| x == "tools" || x == "tool_choice") {
                    Some(true)
                } else {
                    None
                }
            }),
            params.as_ref().and_then(|p| {
                if p.iter()
                    .any(|x| x == "response_format" || x == "structured_outputs")
                {
                    Some(true)
                } else {
                    None
                }
            }),
            params.as_ref().and_then(|p| {
                if p.iter()
                    .any(|x| x == "reasoning" || x == "include_reasoning")
                {
                    Some(true)
                } else {
                    None
                }
            }),
            input_mods.as_ref().map(|m| m.iter().any(|x| x == "image")),
        );
        let modalities = if input_mods.is_some() || output_mods.is_some() {
            Some(json!({
                "input": input_mods.unwrap_or_default(),
                "output": output_mods.unwrap_or_default(),
            }))
        } else {
            None
        };
        let entry = CatalogEntry {
            id: id.to_string(),
            context_length: non_neg_num(
                raw.get("top_provider").and_then(|t| t.get("context_length")),
            )
            .or_else(|| non_neg_num(raw.get("context_length"))),
            max_output_tokens: non_neg_num(
                raw.get("top_provider")
                    .and_then(|t| t.get("max_completion_tokens")),
            )
            .or_else(|| non_neg_num(raw.get("max_completion_tokens")))
            .or_else(|| non_neg_num(raw.get("max_output_tokens"))),
            pricing: parse_openrouter_pricing(raw.get("pricing")),
            modalities,
            params,
            capabilities: caps,
        };
        if entry.context_length.is_some()
            || entry.max_output_tokens.is_some()
            || entry.pricing.is_some()
            || entry.modalities.is_some()
            || entry.params.is_some()
            || entry.capabilities.is_some()
        {
            out.push(entry);
        }
    }
    out
}

fn parse_modelsdev_model(raw: &Value, fallback_id: Option<&str>) -> Option<CatalogEntry> {
    let id = raw
        .get("id")
        .and_then(|v| v.as_str())
        .or(fallback_id)
        .filter(|s| !s.is_empty())?;
    let input_mods = string_list(raw.get("modalities").and_then(|m| m.get("input")));
    let output_mods = string_list(raw.get("modalities").and_then(|m| m.get("output")));
    let vision = input_mods
        .as_ref()
        .map(|m| m.iter().any(|x| x == "image"))
        .or_else(|| raw.get("attachment").and_then(|v| v.as_bool()));
    let caps = capability_flags(
        raw.get("tool_call").and_then(|v| v.as_bool()),
        raw.get("structured_output").and_then(|v| v.as_bool()),
        raw.get("reasoning").and_then(|v| v.as_bool()),
        vision,
    );
    let modalities = if input_mods.is_some() || output_mods.is_some() {
        Some(json!({
            "input": input_mods.unwrap_or_default(),
            "output": output_mods.unwrap_or_default(),
        }))
    } else {
        None
    };
    let entry = CatalogEntry {
        id: id.to_string(),
        context_length: non_neg_num(raw.get("limit").and_then(|l| l.get("context"))),
        max_output_tokens: non_neg_num(raw.get("limit").and_then(|l| l.get("output"))),
        pricing: parse_modelsdev_pricing(raw.get("cost")),
        modalities,
        params: string_list(raw.get("supported_parameters")),
        capabilities: caps,
    };
    if entry.context_length.is_none()
        && entry.max_output_tokens.is_none()
        && entry.pricing.is_none()
        && entry.modalities.is_none()
        && entry.params.is_none()
        && entry.capabilities.is_none()
    {
        return None;
    }
    Some(entry)
}

fn parse_modelsdev(val: &Value) -> Vec<CatalogEntry> {
    let mut out = Vec::new();
    let collect = |models: &Value, out: &mut Vec<CatalogEntry>| {
        if let Some(arr) = models.as_array() {
            for m in arr {
                if let Some(parsed) = parse_modelsdev_model(m, m.get("id").and_then(|v| v.as_str()))
                {
                    out.push(parsed);
                }
            }
        } else if let Some(obj) = models.as_object() {
            for (k, m) in obj {
                if let Some(parsed) = parse_modelsdev_model(m, Some(k.as_str())) {
                    out.push(parsed);
                }
            }
        }
    };
    if let Some(models) = val.get("models") {
        collect(models, &mut out);
        return out;
    }
    if let Some(root) = val.as_object() {
        for provider in root.values() {
            if let Some(models) = provider.get("models") {
                collect(models, &mut out);
            }
        }
    }
    out
}

fn entry_to_json(e: &CatalogEntry) -> Value {
    json!({
        "id": e.id,
        "contextLength": e.context_length,
        "maxOutputTokens": e.max_output_tokens,
        "pricing": e.pricing,
        "modalities": e.modalities,
        "params": e.params,
        "capabilities": e.capabilities,
    })
}

fn entry_from_json(v: &Value) -> Option<CatalogEntry> {
    let id = v.get("id").and_then(|x| x.as_str())?.to_string();
    Some(CatalogEntry {
        id,
        context_length: non_neg_num(v.get("contextLength")),
        max_output_tokens: non_neg_num(v.get("maxOutputTokens")),
        pricing: v.get("pricing").filter(|x| !x.is_null()).cloned(),
        modalities: v.get("modalities").filter(|x| !x.is_null()).cloned(),
        params: string_list(v.get("params")),
        capabilities: v.get("capabilities").and_then(|x| x.as_object()).cloned(),
    })
}

fn normalize_catalog_key(model_id: &str) -> String {
    let mut s = model_id.trim().to_ascii_lowercase();
    if s.is_empty() {
        return s;
    }
    if let Some(pos) = s.rfind('/') {
        s = s[pos + 1..].to_string();
    }
    for suffix in [":free", ":preview", "-free", "-preview"] {
        if s.ends_with(suffix) {
            s.truncate(s.len() - suffix.len());
            break;
        }
    }
    s
}

fn starts_with_version_suffix(remainder: &str) -> bool {
    let mut chars = remainder.chars();
    let Some(sep) = chars.next() else {
        return false;
    };
    if !matches!(sep, '-' | '.' | ':') {
        return false;
    }
    match chars.next() {
        Some('v') => matches!(chars.next(), Some(c) if c.is_ascii_digit()),
        Some(c) if c.is_ascii_digit() => true,
        _ => false,
    }
}

fn find_catalog_match<'a>(
    index: &'a BTreeMap<String, CatalogEntry>,
    model_id: &str,
) -> Option<(&'a CatalogEntry, f64)> {
    let key = normalize_catalog_key(model_id);
    if key.is_empty() {
        return None;
    }
    if let Some(exact) = index.get(&key) {
        return Some((exact, 1.0));
    }
    if key.len() < 5 {
        return None;
    }
    let mut best: Option<(&str, &CatalogEntry)> = None;
    for (ck, entry) in index {
        if ck.len() > key.len()
            && ck.starts_with(&key)
            && starts_with_version_suffix(&ck[key.len()..])
            && best.map(|(b, _)| ck.len() < b.len()).unwrap_or(true)
        {
            best = Some((ck.as_str(), entry));
        }
    }
    if best.is_none() {
        for (ck, entry) in index {
            if ck.len() < key.len()
                && key.starts_with(ck.as_str())
                && starts_with_version_suffix(&key[ck.len()..])
                && best.map(|(b, _)| ck.len() > b.len()).unwrap_or(true)
            {
                best = Some((ck.as_str(), entry));
            }
        }
    }
    best.map(|(_, e)| (e, 0.8))
}

fn merge_catalog_entry(target: &mut CatalogEntry, extra: &CatalogEntry) {
    if target.context_length.is_none() {
        target.context_length = extra.context_length;
    }
    if target.max_output_tokens.is_none() {
        target.max_output_tokens = extra.max_output_tokens;
    }
    if target.pricing.is_none() {
        target.pricing = extra.pricing.clone();
    }
    if target.modalities.is_none() {
        target.modalities = extra.modalities.clone();
    }
    if target.params.is_none() {
        target.params = extra.params.clone();
    }
    match (&mut target.capabilities, &extra.capabilities) {
        (None, Some(ec)) => target.capabilities = Some(ec.clone()),
        (Some(tc), Some(ec)) => {
            for (k, v) in ec {
                tc.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        _ => {}
    }
}

fn source_rank(source: &str) -> u8 {
    match source {
        "probe" | "verified" => 5,
        "provider" => 4,
        "static" => 3,
        "catalog" => 2,
        _ => 1,
    }
}

fn apply_catalog_patch(existing: Option<Value>, full_model: &str, entry: &CatalogEntry, confidence: f64) -> Value {
    let mut base = existing
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339();
    base.entry("fullModel")
        .or_insert_with(|| Value::String(full_model.to_string()));
    if let Some((prov, mid)) = full_model.split_once('/') {
        base.entry("provider")
            .or_insert_with(|| Value::String(prov.to_string()));
        base.entry("modelId")
            .or_insert_with(|| Value::String(mid.to_string()));
    }
    let mut sources = base
        .get("sources")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut provenance = base
        .get("_sources")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let can_write = |field: &str, srcs: &Map<String, Value>, provs: &Map<String, Value>| -> bool {
        let cur = srcs
            .get(field)
            .or_else(|| provs.get(field))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        source_rank("catalog") >= source_rank(cur)
    };

    let catalog_rank_fields: [(&str, Option<Value>); 5] = [
        ("contextLength", entry.context_length.map(|n| json!(n))),
        ("maxOutputTokens", entry.max_output_tokens.map(|n| json!(n))),
        ("pricing", entry.pricing.clone()),
        ("modalities", entry.modalities.clone()),
        ("params", entry.params.as_ref().map(|p| json!(p))),
    ];
    for (field, maybe_val) in catalog_rank_fields {
        if let Some(val) = maybe_val {
            if can_write(field, &sources, &provenance) {
                base.insert(field.to_string(), val);
                sources.insert(field.to_string(), Value::String("catalog".to_string()));
                provenance.insert(field.to_string(), Value::String("catalog".to_string()));
            }
        }
    }

    if let Some(caps_patch) = &entry.capabilities {
        let mut caps = base
            .get("capabilities")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        for (ck, cv) in caps_patch {
            let src_key = format!("capabilities.{ck}");
            let cur = sources
                .get(&src_key)
                .or_else(|| provenance.get(&src_key))
                .or_else(|| provenance.get("capabilities"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            if source_rank("catalog") >= source_rank(cur) {
                caps.insert(ck.clone(), cv.clone());
                sources.insert(src_key.clone(), Value::String("catalog".to_string()));
                provenance.insert(src_key, Value::String("catalog".to_string()));
            }
        }
        base.insert("capabilities".to_string(), Value::Object(caps));
    }

    base.insert("sources".to_string(), Value::Object(sources));
    base.insert("_sources".to_string(), Value::Object(provenance));
    base.insert("catalogConfidence".to_string(), json!(confidence));
    base.insert("updatedAt".to_string(), Value::String(now));
    Value::Object(base)
}

async fn fetch_catalog_source(
    state: &AppState,
    source_id: &str,
    url: &str,
    force: bool,
) -> (Vec<CatalogEntry>, Option<i64>, bool, Option<String>) {
    let cached = state.db.kv_get("modelCatalog", source_id).await.ok().flatten();
    let cached_entries: Vec<CatalogEntry> = cached
        .as_ref()
        .and_then(|c| c.get("entries"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(entry_from_json).collect())
        .unwrap_or_default();
    let cached_fetched_at = cached
        .as_ref()
        .and_then(|c| c.get("fetchedAt"))
        .and_then(|v| v.as_i64());
    let cached_etag = cached
        .as_ref()
        .and_then(|c| c.get("etag"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let now_ms = chrono::Utc::now().timestamp_millis();
    let fresh = cached_fetched_at
        .map(|t| now_ms - t < CATALOG_TTL_MS)
        .unwrap_or(false);
    if fresh && !force {
        return (cached_entries, cached_fetched_at, true, None);
    }

    if let Err(msg) = validate_external_url(url, state.config.allow_private_upstreams) {
        return (cached_entries, cached_fetched_at, cached.is_some(), Some(msg));
    }

    let send_once = |timeout_ms: u64| {
        let mut req = state
            .http_client
            .get(url)
            .header(header::ACCEPT, "application/json")
            .header(header::USER_AGENT, "9router-model-catalog/1.0")
            .timeout(Duration::from_millis(timeout_ms));
        if let Some(etag) = cached_etag.as_deref() {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        req.send()
    };

    let resp = match send_once(SHAPE_PROBE_TIMEOUT_MS).await {
        Ok(r) => r,
        Err(_) => match send_once(FETCH_TIMEOUT_MS).await {
            Ok(r) => r,
            Err(e) => {
                let err = if e.is_timeout() {
                    "timeout".to_string()
                } else {
                    redact_secrets(&e.to_string())
                };
                return (cached_entries, cached_fetched_at, cached.is_some(), Some(err));
            }
        },
    };

    let status = resp.status();
    if status == StatusCode::NOT_MODIFIED {
        if let Some(mut rec) = cached {
            rec["fetchedAt"] = json!(now_ms);
            rec["checkedAt"] = json!(chrono::Utc::now().to_rfc3339());
            let _ = state.db.kv_set("modelCatalog", source_id, &rec).await;
            return (cached_entries, Some(now_ms), true, None);
        }
    }
    if !status.is_success() {
        return (
            cached_entries,
            cached_fetched_at,
            cached.is_some(),
            Some(format!("HTTP {}", status.as_u16())),
        );
    }

    let etag = resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .or(cached_etag);
    let text = match resp.text().await {
        Ok(t) => t,
        Err(_) => {
            return (
                cached_entries,
                cached_fetched_at,
                cached.is_some(),
                Some("failed to read response body".to_string()),
            );
        }
    };
    let parsed_json: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return (
                cached_entries,
                cached_fetched_at,
                cached.is_some(),
                Some("invalid JSON".to_string()),
            );
        }
    };
    let entries = if source_id == "openrouter" {
        parse_openrouter(&parsed_json)
    } else {
        parse_modelsdev(&parsed_json)
    };
    if entries.is_empty() {
        return (
            cached_entries,
            cached_fetched_at,
            cached.is_some(),
            Some("unexpected response shape".to_string()),
        );
    }

    let record = json!({
        "source": source_id,
        "entries": entries.iter().map(entry_to_json).collect::<Vec<_>>(),
        "etag": etag,
        "fetchedAt": now_ms,
        "checkedAt": chrono::Utc::now().to_rfc3339(),
    });
    let _ = state.db.kv_set("modelCatalog", source_id, &record).await;
    (entries, Some(now_ms), false, None)
}

async fn collect_known_full_models(state: &AppState) -> Vec<String> {
    let mut set = BTreeSet::new();
    // From syncedModels KV scope
    if let Ok(rows) = state.db.kv_get_all("syncedModels").await {
        for (alias, val) in rows {
            match val {
                Value::Array(arr) => {
                    for m in arr {
                        let id = m
                            .get("id")
                            .or_else(|| m.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if !id.is_empty() {
                            set.insert(format!("{alias}/{id}"));
                        }
                    }
                }
                Value::Object(map) => {
                    for (k, m) in map {
                        let id = m
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or(k.as_str());
                        if !id.is_empty() {
                            set.insert(format!("{alias}/{id}"));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // From existing modelMetadata, modelTestResults, customModels
    for scope in ["modelMetadata", "modelTestResults"] {
        if let Ok(rows) = state.db.kv_get_all(scope).await {
            for (k, _) in rows {
                if k.contains('/') {
                    set.insert(k);
                }
            }
        }
    }
    if let Ok(rows) = state.db.kv_get_all("customModels").await {
        for (alias, val) in rows {
            if let Some(arr) = val.as_array() {
                for m in arr {
                    let id = m
                        .get("id")
                        .or_else(|| m.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !id.is_empty() {
                        set.insert(format!("{alias}/{id}"));
                    }
                }
            }
        }
    }
    set.into_iter().collect()
}

/// POST /api/models/metadata/refresh — bounded OpenRouter + models.dev enrichment.
pub async fn metadata_refresh(
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    if !catalog_enrichment_enabled() {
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

    let force = body
        .as_ref()
        .and_then(|Json(b)| b.get("force"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let allow_private = state.config.allow_private_upstreams;
    let source_defs = [
        (
            "openrouter",
            env_url_override("OPENROUTER_CATALOG_URL", OPENROUTER_CATALOG_DEFAULT, allow_private),
        ),
        (
            "modelsdev",
            env_url_override("MODELSDEV_CATALOG_URL", MODELSDEV_CATALOG_DEFAULT, allow_private),
        ),
    ];

    let mut index: BTreeMap<String, CatalogEntry> = BTreeMap::new();
    let mut sources = Vec::new();
    for (id, url) in &source_defs {
        let (entries, fetched_at, cached, error) =
            fetch_catalog_source(&state, id, url, force).await;
        sources.push(json!({
            "id": id,
            "entries": entries.len(),
            "fetchedAt": fetched_at,
            "cached": cached,
            "error": error,
        }));
        for entry in entries {
            let key = normalize_catalog_key(&entry.id);
            if key.is_empty() {
                continue;
            }
            if let Some(existing) = index.get_mut(&key) {
                merge_catalog_entry(existing, &entry);
            } else {
                index.insert(key, entry);
            }
        }
    }

    let full_models = collect_known_full_models(&state).await;
    let mut enriched = 0usize;
    let mut from_provider = 0usize;
    let mut from_catalog = 0usize;
    let mut unknown = 0usize;

    for full_model in &full_models {
        let model_id = full_model
            .split_once('/')
            .map(|(_, m)| m)
            .unwrap_or(full_model.as_str());
        let existing = state.db.kv_get("modelMetadata", full_model).await.ok().flatten();
        let record = if let Some((entry, confidence)) = find_catalog_match(&index, model_id) {
            let updated = apply_catalog_patch(existing, full_model, entry, confidence);
            if state
                .db
                .kv_set("modelMetadata", full_model, &updated)
                .await
                .is_ok()
            {
                enriched += 1;
            }
            Some(updated)
        } else {
            existing
        };

        let mut has_high = false;
        let mut has_catalog = false;
        if let Some(rec) = record {
            for map_key in ["sources", "_sources"] {
                if let Some(m) = rec.get(map_key).and_then(|v| v.as_object()) {
                    for sv in m.values().filter_map(|x| x.as_str()) {
                        match sv {
                            "probe" | "verified" | "provider" | "static" => has_high = true,
                            "catalog" => has_catalog = true,
                            _ => {}
                        }
                    }
                }
            }
        }
        if has_high {
            from_provider += 1;
        } else if has_catalog {
            from_catalog += 1;
        } else {
            unknown += 1;
        }
    }

    let mut catalog_status = Vec::new();
    for (id, _) in &source_defs {
        let cached = state.db.kv_get("modelCatalog", id).await.ok().flatten();
        let count = cached
            .as_ref()
            .and_then(|c| c.get("entries"))
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        catalog_status.push(json!({
            "id": id,
            "entries": count,
            "fetchedAt": cached.as_ref().and_then(|c| c.get("fetchedAt")).cloned().unwrap_or(Value::Null),
            "checkedAt": cached.as_ref().and_then(|c| c.get("checkedAt")).cloned().unwrap_or(Value::Null),
            "enabled": true,
        }));
    }

    if enriched > 0 {
        state.invalidate_domains(&["models", "metadata"]).await;
    }

    Json(json!({
        "enabled": true,
        "enriched": enriched,
        "fromProvider": from_provider,
        "fromCatalog": from_catalog,
        "unknown": unknown,
        "total": full_models.len(),
        "catalogSize": index.len(),
        "sources": sources,
        "catalog": catalog_status,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_and_match_catalog_key() {
        assert_eq!(normalize_catalog_key("openai/gpt-4o:free"), "gpt-4o");
        assert_eq!(normalize_catalog_key("anthropic/claude-sonnet-4-preview"), "claude-sonnet-4");

        let mut idx = BTreeMap::new();
        idx.insert(
            "gpt-4o".to_string(),
            CatalogEntry {
                id: "openai/gpt-4o".to_string(),
                context_length: Some(128000.0),
                ..Default::default()
            },
        );
        idx.insert(
            "claude-sonnet-4".to_string(),
            CatalogEntry {
                id: "anthropic/claude-sonnet-4".to_string(),
                context_length: Some(200000.0),
                ..Default::default()
            },
        );

        let exact = find_catalog_match(&idx, "openai/gpt-4o").unwrap();
        assert_eq!(exact.1, 1.0);
        let suff = find_catalog_match(&idx, "claude-sonnet-4-20250514").unwrap();
        assert_eq!(suff.1, 0.8);
        assert!(find_catalog_match(&idx, "gpt-4").is_none());
    }

    #[test]
    fn test_provenance_precedence_never_overwrites_probe_or_verified() {
        let existing = json!({
            "fullModel": "openai/gpt-4o",
            "contextLength": 64000,
            "capabilities": { "tools": true, "vision": false },
            "sources": {
                "contextLength": "provider",
                "capabilities.tools": "probe",
                "capabilities.vision": "verified"
            }
        });
        let entry = CatalogEntry {
            id: "openai/gpt-4o".to_string(),
            context_length: Some(128000.0),
            max_output_tokens: Some(16384.0),
            capabilities: capability_flags(Some(false), Some(true), None, Some(true)),
            ..Default::default()
        };
        let merged = apply_catalog_patch(Some(existing), "openai/gpt-4o", &entry, 1.0);
        assert_eq!(merged["contextLength"], 64000);
        assert_eq!(merged["maxOutputTokens"], 16384.0);
        assert_eq!(merged["capabilities"]["tools"], true);
        assert_eq!(merged["capabilities"]["vision"], false);
        assert_eq!(merged["capabilities"]["jsonSchema"], true);
        assert_eq!(merged["sources"]["maxOutputTokens"], "catalog");
    }
}
