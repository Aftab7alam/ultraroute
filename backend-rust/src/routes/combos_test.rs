use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Semaphore;

pub const NEVER_DISABLE_CODES: &[&str] = &[
    "auth",
    "billing",
    "rate_limited",
    "timeout",
    "network",
    "not_configured",
    "probe_mismatch",
    "not_applicable",
    "cycle",
    "upstream_error",
    "invalid_response",
    "provider",
    "unknown",
    "cancelled",
    "failed",
];

/// Strict removal eligibility: ONLY top-level confirmed model failures (`deprecated` or `not_found`)
/// may ever be removed. Transient/inconclusive errors (`auth`, `billing`, `upstream_error`,
/// `invalid_response`, etc.) must NEVER be marked removable.
pub fn is_confirmed_model_failure(error_code: &str) -> bool {
    matches!(error_code, "deprecated" | "not_found")
}

fn infer_kind(model_id: &str) -> &'static str {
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
        "chat"
    }
}

fn actionable_hint(error_code: Option<&str>) -> Option<&'static str> {
    match error_code? {
        "auth" => Some("Check the provider API key or OAuth connection — this is not a model failure."),
        "billing" => Some("Account credits, billing, or plan required — this is not a model failure."),
        "rate_limited" => Some("Provider rate limit hit — retry later."),
        "timeout" => Some("Request timed out — upstream may be slow or temporarily unavailable."),
        "network" => Some("Network or DNS error contacting the provider."),
        "not_configured" => Some("No active connection is configured for this provider."),
        "probe_mismatch" => Some("Probe parameters did not match the provider API schema — model was not marked broken."),
        "not_applicable" => Some("Probe is not applicable for this model/provider combination."),
        "cycle" => Some("Nested combo reference forms a cycle and cannot be expanded."),
        "deprecated" => Some("Provider reported this model does not exist or is deprecated."),
        "not_found" => Some("Model or endpoint was not found on the provider."),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct ExpandedTarget {
    pub index: usize,
    pub original_ref: String,
    pub expanded_ref: String,
    pub via_combo: Option<String>,
    pub is_nested: bool,
    pub kind: &'static str,
    pub cycle_error: Option<String>,
}

/// Recursively expand combo models while preserving top-level entry index and detecting multi-hop cycles.
pub fn expand_combo_targets(combo_name: &str, raw_models: &[String], all_combos: &[Value]) -> Vec<ExpandedTarget> {
    let by_name: HashMap<&str, &Value> = all_combos
        .iter()
        .filter_map(|c| c.get("name").and_then(|v| v.as_str()).map(|n| (n, c)))
        .collect();

    let mut out = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn visit(
        mref: &str,
        top_index: usize,
        top_ref: &str,
        via_chain: &[String],
        seen_combos: &HashSet<String>,
        by_name: &HashMap<&str, &Value>,
        out: &mut Vec<ExpandedTarget>,
    ) {
        let trimmed = mref.trim();
        if trimmed.is_empty() {
            return;
        }
        if !trimmed.contains('/') {
            if let Some(nested) = by_name.get(trimmed) {
                if seen_combos.contains(trimmed) {
                    let mut chain = via_chain.to_vec();
                    chain.push(trimmed.to_string());
                    out.push(ExpandedTarget {
                        index: top_index,
                        original_ref: top_ref.to_string(),
                        expanded_ref: trimmed.to_string(),
                        via_combo: Some(chain.join(" → ")),
                        is_nested: true,
                        kind: "chat",
                        cycle_error: Some(format!("Combo cycle detected at '{trimmed}'")),
                    });
                    return;
                }
                let mut next_seen = seen_combos.clone();
                next_seen.insert(trimmed.to_string());
                let mut next_via = via_chain.to_vec();
                next_via.push(trimmed.to_string());
                let nested_models: Vec<String> = nested
                    .get("models")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                for child in nested_models {
                    visit(&child, top_index, top_ref, &next_via, &next_seen, by_name, out);
                }
                return;
            } else if seen_combos.contains(trimmed) {
                // Self-reference even before combo is in `by_name`
                let mut chain = via_chain.to_vec();
                chain.push(trimmed.to_string());
                out.push(ExpandedTarget {
                    index: top_index,
                    original_ref: top_ref.to_string(),
                    expanded_ref: trimmed.to_string(),
                    via_combo: Some(chain.join(" → ")),
                    is_nested: true,
                    kind: "chat",
                    cycle_error: Some(format!("Combo cycle detected at '{trimmed}'")),
                });
                return;
            }
        }

        let is_nested = !via_chain.is_empty();
        let via_combo = if is_nested {
            Some(via_chain.join(" → "))
        } else {
            None
        };
        out.push(ExpandedTarget {
            index: top_index,
            original_ref: top_ref.to_string(),
            expanded_ref: trimmed.to_string(),
            via_combo,
            is_nested,
            kind: infer_kind(trimmed),
            cycle_error: None,
        });
    }

    let mut root_seen = HashSet::new();
    if !combo_name.is_empty() {
        root_seen.insert(combo_name.to_string());
    }

    for (idx, mref) in raw_models.iter().enumerate() {
        visit(mref, idx, mref, &[], &root_seen, &by_name, &mut out);
    }

    out
}

/// GET /api/combos/{id}/test
pub async fn get_combo_test(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let running = state
        .combo_test_cancels
        .lock()
        .map(|m| m.contains_key(&id))
        .unwrap_or(false);
    let mut result = state
        .db
        .kv_get("comboTestResults", &id)
        .await
        .ok()
        .flatten();
    if let Some(ref mut res_val) = result {
        if let Ok(Some(combo)) = state.db.get_combo_by_id(&id).await {
            let actual_updated = combo.get("updatedAt").and_then(|v| v.as_str()).unwrap_or("");
            let tested_updated = res_val.get("comboUpdatedAt").and_then(|v| v.as_str()).unwrap_or("");
            let flagged_stale = res_val.get("isStale").and_then(|v| v.as_bool()).unwrap_or(false);
            let is_stale = flagged_stale
                || (!actual_updated.is_empty()
                    && (tested_updated.is_empty() || tested_updated != actual_updated));
            res_val["isStale"] = Value::Bool(is_stale);
            res_val["currentUpdatedAt"] = combo.get("updatedAt").cloned().unwrap_or(Value::Null);
            if is_stale {
                res_val["removableIndices"] = json!([]);
                if let Some(arr) = res_val.get_mut("targets").and_then(|v| v.as_array_mut()) {
                    for t in arr {
                        t["removable"] = Value::Bool(false);
                        t["eligibleForAutoSelect"] = Value::Bool(false);
                    }
                }
                if let Some(sum) = res_val.get_mut("summary").and_then(|v| v.as_object_mut()) {
                    sum.insert("removableCount".into(), json!(0));
                }
            }
        }
    }
    Json(json!({ "running": running, "result": result })).into_response()
}

/// POST /api/combos/{id}/test/cancel
pub async fn cancel_combo_test(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let cancelled = if let Ok(map) = state.combo_test_cancels.lock() {
        if let Some(flag) = map.get(&id) {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    } else {
        false
    };
    Json(json!({ "cancelled": cancelled })).into_response()
}

/// POST /api/combos/{id}/test — directly probes every target in a combo without fallback
/// hiding which target responded. Detects multi-hop nested combo cycles, deduplicates identical
/// target probes within one run, blocks paid image/video probes unless confirmPaidProbes=true,
/// and records comboUpdatedAt so stale results are rejected on removal.
pub async fn run_combo_test(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let combo = match state.db.get_combo_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Combo not found" })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to read combo" })),
            )
                .into_response();
        }
    };

    let all_combos = state.db.list_combos().await.unwrap_or_default();
    let combo_name = combo.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let combo_updated_at = combo.get("updatedAt").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let confirm_paid = body
        .get("confirmPaidProbes")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let concurrency = body
        .get("concurrency")
        .and_then(|v| v.as_u64())
        .unwrap_or(4)
        .clamp(1, 8) as usize;
    let preferred_conn = body
        .get("connectionId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let raw_models: Vec<String> = combo
        .get("models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let expanded = expand_combo_targets(&combo_name, &raw_models, &all_combos);
    let mut paid_refs: Vec<String> = Vec::new();
    for e in &expanded {
        if e.cycle_error.is_none()
            && (e.kind == "image" || e.kind == "video")
            && !paid_refs.contains(&e.expanded_ref)
        {
            paid_refs.push(e.expanded_ref.clone());
        }
    }

    if !paid_refs.is_empty() && !confirm_paid {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "requiresPaidConfirmation": true,
                "paidTargets": paid_refs,
                "message": "This combo includes billable image/video models. Pass confirmPaidProbes: true to test them."
            })),
        )
            .into_response();
    }

    // Register cancellation flag (reject duplicate concurrent runs on the same combo)
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let mut map = state.combo_test_cancels.lock().unwrap();
        if map.contains_key(&id) {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "A test is already running for this combo" })),
            )
                .into_response();
        }
        map.insert(id.clone(), cancel_flag.clone());
    }

    let started_at = chrono::Utc::now().to_rfc3339();
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut probe_cache: HashMap<String, Value> = HashMap::new();

    // Collect unique targets to avoid double spend on duplicate entries
    let mut unique_refs: Vec<(String, &'static str)> = Vec::new();
    let mut seen_refs = HashSet::new();
    for entry in &expanded {
        if entry.cycle_error.is_none() && seen_refs.insert(entry.expanded_ref.clone()) {
            unique_refs.push((entry.expanded_ref.clone(), entry.kind));
        }
    }

    let mut handles = Vec::new();
    let test_url = format!("http://127.0.0.1:{}/api/models/test", state.config.port);
    for (eref, kind) in unique_refs {
        let sem_c = sem.clone();
        let cancel_c = cancel_flag.clone();
        let client = state.http_client.clone();
        let cli_token = state.cli_token.clone();
        let url = test_url.clone();
        let pref = preferred_conn.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem_c.acquire().await.ok();
            if cancel_c.load(Ordering::Relaxed) {
                return (
                    eref,
                    json!({
                        "status": "cancelled",
                        "ok": false,
                        "errorCode": "cancelled",
                        "error": "Combo test cancelled",
                    }),
                );
            }
            let mut payload = json!({
                "model": eref,
                "kind": if kind == "chat" { "llm" } else { kind },
            });
            if let Some(cid) = pref {
                payload["connectionId"] = Value::String(cid);
            }
            let start = std::time::Instant::now();
            let res = match client
                .post(&url)
                .header("x-9r-cli-token", &cli_token)
                .json(&payload)
                .send()
                .await
            {
                Ok(r) => {
                    let body_val: Value = r.json().await.unwrap_or_else(|_| json!({}));
                    let ok = body_val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    let err_code = body_val.get("errorCode").and_then(|v| v.as_str()).map(|s| s.to_string());
                    let err_msg = body_val.get("error").and_then(|v| v.as_str()).map(|s| s.to_string());
                    json!({
                        "status": body_val.get("status").and_then(|v| v.as_str()).unwrap_or(if ok { "ok" } else { "error" }),
                        "ok": ok,
                        "latencyMs": body_val.get("latencyMs").and_then(|v| v.as_u64()).unwrap_or(start.elapsed().as_millis() as u64),
                        "errorCode": err_code,
                        "error": err_msg,
                        "hint": actionable_hint(err_code.as_deref()),
                        "verdictNote": body_val.get("verdictNote").cloned().unwrap_or(Value::Null),
                        "connectionId": body_val.get("connectionId").cloned().unwrap_or(Value::Null),
                    })
                }
                Err(e) => json!({
                    "status": "error",
                    "ok": false,
                    "latencyMs": start.elapsed().as_millis() as u64,
                    "errorCode": "network",
                    "error": crate::safety::redact_secrets(&e.to_string()),
                    "hint": actionable_hint(Some("network")),
                }),
            };
            (eref, res)
        }));
    }

    for h in handles {
        if let Ok((eref, res)) = h.await {
            probe_cache.insert(eref, res);
        }
    }

    // Clear running flag
    if let Ok(mut map) = state.combo_test_cancels.lock() {
        map.remove(&id);
    }

    let mut targets_out = Vec::with_capacity(expanded.len());
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut inconclusive = 0usize;
    let mut removable_indices = Vec::new();

    for entry in expanded {
        if let Some(cycle_err) = entry.cycle_error {
            inconclusive += 1;
            targets_out.push(json!({
                "index": entry.index,
                "ref": entry.original_ref,
                "target": entry.expanded_ref,
                "viaCombo": entry.via_combo,
                "isNested": true,
                "kind": entry.kind,
                "ok": false,
                "status": "cycle",
                "errorCode": "cycle",
                "error": cycle_err,
                "hint": actionable_hint(Some("cycle")),
                "removable": false,
                "eligibleForAutoSelect": false,
            }));
            continue;
        }
        let probe = probe_cache
            .get(&entry.expanded_ref)
            .cloned()
            .unwrap_or_else(|| json!({ "ok": false, "status": "error", "errorCode": "network" }));
        let ok = probe.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let code = probe.get("errorCode").and_then(|v| v.as_str()).unwrap_or("");
        let removable = !ok && !entry.is_nested && is_confirmed_model_failure(code);

        if ok {
            passed += 1;
        } else if removable {
            failed += 1;
            if !removable_indices.contains(&entry.index) {
                removable_indices.push(entry.index);
            }
        } else {
            inconclusive += 1;
        }
        let mut item = json!({
            "index": entry.index,
            "ref": entry.original_ref,
            "target": entry.expanded_ref,
            "viaCombo": entry.via_combo,
            "isNested": entry.is_nested,
            "kind": entry.kind,
            "removable": removable,
            "eligibleForAutoSelect": removable,
        });
        if let (Some(dst), Some(src)) = (item.as_object_mut(), probe.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        targets_out.push(item);
    }

    let cancelled = cancel_flag.load(Ordering::Relaxed);
    let finished_at = chrono::Utc::now().to_rfc3339();
    let result = json!({
        "comboId": id,
        "comboName": combo_name,
        "comboUpdatedAt": combo_updated_at,
        "startedAt": started_at,
        "finishedAt": finished_at,
        "cancelled": cancelled,
        "isStale": false,
        "directProbe": true,
        "summary": {
            "total": targets_out.len(),
            "passed": passed,
            "failed": failed,
            "inconclusive": inconclusive,
            "removableCount": removable_indices.len(),
        },
        "removableIndices": removable_indices,
        "targets": targets_out,
    });

    let _ = state.db.kv_set("comboTestResults", &id, &result).await;
    state.invalidate_domains(&["combos"]).await;
    Json(result).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_combo_targets_multihop_dfs_and_cycles() {
        let combos = vec![
            json!({ "name": "B", "models": ["C"] }),
            json!({ "name": "C", "models": ["openai/gpt-4o", "B"] }),
            json!({ "name": "D", "models": ["openai/text-embedding-3-small"] }),
        ];
        let raw = vec!["B".to_string(), "D".to_string(), "anthropic/claude-sonnet-4".to_string()];
        let expanded = expand_combo_targets("A", &raw, &combos);
        assert_eq!(expanded.len(), 4);

        // First from C inside B: concrete model, is_nested=true
        assert_eq!(expanded[0].index, 0);
        assert_eq!(expanded[0].expanded_ref, "openai/gpt-4o");
        assert!(expanded[0].is_nested);
        assert!(expanded[0].cycle_error.is_none());
        assert_eq!(expanded[0].via_combo.as_deref(), Some("B → C"));

        // Second from C inside B: cycle back to B
        assert_eq!(expanded[1].index, 0);
        assert_eq!(expanded[1].expanded_ref, "B");
        assert!(expanded[1].is_nested);
        assert!(expanded[1].cycle_error.as_deref().unwrap_or("").contains("cycle"));

        // Sibling D
        assert_eq!(expanded[2].index, 1);
        assert_eq!(expanded[2].expanded_ref, "openai/text-embedding-3-small");
        assert_eq!(expanded[2].kind, "embedding");
        assert!(expanded[2].is_nested);
        assert!(expanded[2].cycle_error.is_none());

        // Top-level concrete model
        assert_eq!(expanded[3].index, 2);
        assert_eq!(expanded[3].expanded_ref, "anthropic/claude-sonnet-4");
        assert!(!expanded[3].is_nested);
        assert!(expanded[3].via_combo.is_none());
    }

    #[test]
    fn test_confirmed_failure_removal_gate() {
        assert!(is_confirmed_model_failure("deprecated"));
        assert!(is_confirmed_model_failure("not_found"));

        for non_removable in [
            "auth",
            "billing",
            "rate_limited",
            "timeout",
            "network",
            "not_configured",
            "probe_mismatch",
            "not_applicable",
            "cycle",
            "upstream_error",
            "invalid_response",
            "provider",
            "unknown",
            "cancelled",
            "",
        ] {
            assert!(
                !is_confirmed_model_failure(non_removable),
                "{non_removable} must never be removable"
            );
        }
    }
}
