use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Deserialize)]
pub struct StatsQuery {
    #[serde(default)]
    period: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

fn period_since(period: &str) -> Result<Option<String>, &'static str> {
    let now = chrono::Utc::now();
    match period {
        "today" => {
            let start = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
            Ok(Some(
                chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(start, chrono::Utc)
                    .to_rfc3339(),
            ))
        }
        "24h" => Ok(Some((now - chrono::Duration::hours(24)).to_rfc3339())),
        "7d" => Ok(Some((now - chrono::Duration::days(7)).to_rfc3339())),
        "30d" => Ok(Some((now - chrono::Duration::days(30)).to_rfc3339())),
        "60d" => Ok(Some((now - chrono::Duration::days(60)).to_rfc3339())),
        "all" => Ok(None),
        _ => Err("Invalid period"),
    }
}

pub async fn usage_stats(State(state): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let period = q.period.as_deref().unwrap_or("7d");
    let since = match period_since(period) {
        Ok(s) => s,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    };
    let rows = state
        .db
        .list_usage_since(since.as_deref(), 5000)
        .await
        .unwrap_or_default();

    let mut total_requests = 0usize;
    let mut prompt_tokens = 0i64;
    let mut completion_tokens = 0i64;
    let mut total_cost = 0f64;
    let mut by_provider: HashMap<String, (usize, i64, i64, f64)> = HashMap::new();
    let mut by_model: HashMap<String, (usize, i64, i64, f64)> = HashMap::new();

    for r in rows {
        total_requests += 1;
        let pt = r.get("promptTokens").and_then(|v| v.as_i64()).unwrap_or(0);
        let ct = r.get("completionTokens").and_then(|v| v.as_i64()).unwrap_or(0);
        let cost = r.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
        prompt_tokens += pt;
        completion_tokens += ct;
        total_cost += cost;

        let prov = r.get("provider").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
        let pe = by_provider.entry(prov).or_insert((0, 0, 0, 0.0));
        pe.0 += 1;
        pe.1 += pt;
        pe.2 += ct;
        pe.3 += cost;

        let mdl = r.get("model").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
        let me = by_model.entry(mdl).or_insert((0, 0, 0, 0.0));
        me.0 += 1;
        me.1 += pt;
        me.2 += ct;
        me.3 += cost;
    }

    let providers_map: Map<String, Value> = by_provider
        .into_iter()
        .map(|(k, (reqs, pt, ct, cost))| {
            (k, json!({ "requests": reqs, "promptTokens": pt, "completionTokens": ct, "cost": cost }))
        })
        .collect();
    let models_map: Map<String, Value> = by_model
        .into_iter()
        .map(|(k, (reqs, pt, ct, cost))| {
            (k, json!({ "requests": reqs, "promptTokens": pt, "completionTokens": ct, "cost": cost }))
        })
        .collect();

    Json(json!({
        "period": period,
        "totalRequests": total_requests,
        "promptTokens": prompt_tokens,
        "completionTokens": completion_tokens,
        "totalTokens": prompt_tokens + completion_tokens,
        "totalCost": total_cost,
        "byProvider": providers_map,
        "byModel": models_map,
    }))
    .into_response()
}

pub async fn usage_history(State(state): State<AppState>) -> Response {
    usage_stats(State(state), Query(StatsQuery { period: Some("7d".into()), limit: None })).await
}

pub async fn usage_logs(State(state): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let limit = q.limit.unwrap_or(100);
    match state.db.list_usage_since(None, limit).await {
        Ok(logs) => Json(json!({ "logs": logs })).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch usage logs" })),
        )
            .into_response(),
    }
}

pub async fn usage_providers(State(state): State<AppState>) -> Response {
    let rows = state.db.list_usage_since(None, 5000).await.unwrap_or_default();
    let mut map: HashMap<String, usize> = HashMap::new();
    for r in rows {
        let p = r.get("provider").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
        *map.entry(p).or_insert(0) += 1;
    }
    Json(json!({ "providers": map })).into_response()
}

pub async fn request_details(State(state): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let limit = q.limit.unwrap_or(100);
    match state.db.list_request_details(limit).await {
        Ok(details) => Json(json!({ "details": details })).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to fetch request details" })),
        )
            .into_response(),
    }
}

pub async fn get_pricing(State(state): State<AppState>) -> Response {
    let pricing: Map<String, Value> = state
        .db
        .kv_get_all("pricing")
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    Json(json!({ "pricing": pricing })).into_response()
}

pub async fn put_pricing(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim();
    if provider.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "provider is required" })),
        )
            .into_response();
    }
    let val = body.get("pricing").cloned().unwrap_or(Value::Null);
    if val.is_null() {
        let _ = state.db.kv_delete("pricing", provider).await;
    } else if state.db.kv_set("pricing", provider, &val).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save pricing" })),
        )
            .into_response();
    }
    Json(json!({ "success": true })).into_response()
}

pub async fn get_tags(State(state): State<AppState>) -> Response {
    let tags = state
        .db
        .kv_get("tags", "all")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!([]));
    Json(json!({ "tags": tags })).into_response()
}

pub async fn put_tags(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let tags = body.get("tags").cloned().unwrap_or_else(|| json!([]));
    if state.db.kv_set("tags", "all", &tags).await.is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to save tags" })),
        )
            .into_response();
    }
    Json(json!({ "tags": tags })).into_response()
}
