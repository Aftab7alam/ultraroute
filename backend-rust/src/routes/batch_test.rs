use crate::registry::ProviderRegistry;
use crate::routes::model_test::{
    build_test_result_kv_for_kind, execute_probe_with_retry, is_inconclusive_code, normalize_kind,
    MAX_PROBE_TIMEOUT_MS, MIN_PROBE_TIMEOUT_MS,
};
use crate::routes::models::{mutate_grouped_scope, normalize_grouped_model_map};
use crate::routes::models_extra::{normalize_custom_entry, normalize_synced_entry};
use crate::safety::redact_secrets;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Datelike, DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch, Mutex, OnceCell, RwLock};

pub const DEFAULT_CONCURRENCY: usize = 6;
pub const MIN_CONCURRENCY: usize = 1;
pub const MAX_CONCURRENCY: usize = 10;
pub const MAX_PER_PROVIDER: usize = 2;
pub const MAX_MODELS_PER_JOB: usize = 20_000;
pub const JOB_TTL_MS: i64 = 30 * 60 * 1000;
pub const MAX_JOBS: usize = 32;
pub const RECENT_RESULTS_LIMIT: usize = 50;
pub const UPDATE_INTERVAL_MS: u64 = 120;
const DB_FLUSH_BATCH_SIZE: usize = 25;
const DB_FLUSH_INTERVAL_MS: u64 = 500;
const SCHEDULER_TICK_SECS: u64 = 30;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Pausing,
    Paused,
    Stopping,
    Done,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchEntry {
    pub model: String,
    pub kind: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchSummary {
    pub total: usize,
    pub pending: usize,
    pub testing: usize,
    pub passed: usize,
    pub failed: usize,
    pub confirmed_failed: usize,
    pub inconclusive: usize,
    pub auth_issues: usize,
    pub skipped: usize,
    pub cancelled: usize,
    pub timeout: usize,
    pub not_applicable: usize,
    pub not_configured: usize,
    pub deprecated: usize,
}

impl BatchSummary {
    fn is_record_inconclusive(status: &str, inconclusive: bool, error_code: Option<&str>) -> bool {
        inconclusive
            || matches!(
                status,
                "timeout" | "not_configured" | "not_applicable" | "cancelled"
            )
            || error_code.map(is_inconclusive_code).unwrap_or(false)
    }

    fn is_auth_issue_code(error_code: Option<&str>) -> bool {
        matches!(
            error_code,
            Some("auth" | "billing" | "rate_limited" | "not_configured")
        )
    }

    fn add_record_delta(
        &mut self,
        status: &str,
        inconclusive: bool,
        error_code: Option<&str>,
        delta: isize,
    ) {
        let apply = |field: &mut usize| {
            if delta < 0 {
                *field = field.saturating_sub((-delta) as usize);
            } else {
                *field = field.saturating_add(delta as usize);
            }
        };
        match status {
            "passed" => apply(&mut self.passed),
            "failed" => {
                apply(&mut self.failed);
                if Self::is_auth_issue_code(error_code) {
                    apply(&mut self.auth_issues);
                }
                if Self::is_record_inconclusive(status, inconclusive, error_code) {
                    apply(&mut self.inconclusive);
                } else {
                    apply(&mut self.confirmed_failed);
                }
            }
            "timeout" => {
                apply(&mut self.timeout);
                apply(&mut self.failed);
                apply(&mut self.inconclusive);
            }
            "not_applicable" => {
                apply(&mut self.not_applicable);
                apply(&mut self.inconclusive);
            }
            "not_configured" => {
                apply(&mut self.not_configured);
                if Self::is_auth_issue_code(error_code) {
                    apply(&mut self.auth_issues);
                }
                apply(&mut self.inconclusive);
            }
            "deprecated" => {
                apply(&mut self.deprecated);
                apply(&mut self.failed);
                apply(&mut self.confirmed_failed);
            }
            "skipped" => apply(&mut self.skipped),
            "cancelled" => {
                apply(&mut self.cancelled);
                apply(&mut self.inconclusive);
            }
            "testing" => apply(&mut self.testing),
            _ => apply(&mut self.pending),
        }
    }

    fn from_results(results: &[BatchResultRecord]) -> Self {
        let mut s = Self {
            total: results.len(),
            ..Default::default()
        };
        for r in results {
            s.add_record_delta(&r.status, r.inconclusive, r.error_code.as_deref(), 1);
        }
        s
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResultRecord {
    pub model_id: String,
    pub provider_alias: Option<String>,
    pub kind: String,
    pub status: String,
    pub latency_ms: Option<u64>,
    pub status_code: Option<u16>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    #[serde(default)]
    pub inconclusive: bool,
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub upstream_model: Option<String>,
    pub attempt_count: usize,
    pub verdict_note: Option<String>,
    pub skip_reason: Option<String>,
    pub tested_at: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct AutoFinishContext {
    settings: AutoTestSettings,
    disabled_before: Map<String, Value>,
    provider_conn_revisions: HashMap<String, Vec<(String, String)>>,
    started_at_iso: String,
    trigger: String,
}

struct BatchJobInner {
    status: JobStatus,
    paused: bool,
    stopping: bool,
    finalizing: bool,
    finished_at_ms: Option<i64>,
    results: Vec<BatchResultRecord>,
    index_by_model: HashMap<String, usize>,
    testing_models: Vec<String>,
    summary: BatchSummary,
    latest_result: Option<BatchResultRecord>,
    recent_results: VecDeque<BatchResultRecord>,
    queue: VecDeque<BatchEntry>,
    active_count: usize,
    provider_counts: HashMap<String, usize>,
    dead_providers: HashSet<String>,
    report: Option<Value>,
    update_scheduled: bool,
    dirty_model_results: Vec<(String, Value)>,
    dirty_job_results: Vec<(String, Value)>,
    auto_finish: Option<AutoFinishContext>,
}

pub struct BatchJobState {
    pub id: String,
    pub trigger: String,
    pub concurrency: usize,
    pub timeout_ms: Option<u64>,
    pub entries: Vec<BatchEntry>,
    pub created_at_iso: String,
    pub started_at_ms: i64,
    inner: Mutex<BatchJobInner>,
    wake_tx: watch::Sender<u64>,
    cancel_tx: watch::Sender<bool>,
    emitter: broadcast::Sender<(String, Value)>,
}

pub struct BatchManager {
    jobs: RwLock<HashMap<String, Arc<BatchJobState>>>,
    restore_once: OnceCell<()>,
    cleanup_lock: Mutex<()>,
    auto_job_id: RwLock<Option<String>>,
    auto_tick_lock: Mutex<()>,
}

impl Default for BatchManager {
    fn default() -> Self {
        Self {
            jobs: RwLock::new(HashMap::new()),
            restore_once: OnceCell::new(),
            cleanup_lock: Mutex::new(()),
            auto_job_id: RwLock::new(None),
            auto_tick_lock: Mutex::new(()),
        }
    }
}

fn no_store_json(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub fn clamp_concurrency(val: Option<usize>) -> usize {
    val.unwrap_or(DEFAULT_CONCURRENCY)
        .clamp(MIN_CONCURRENCY, MAX_CONCURRENCY)
}

pub fn clamp_timeout_ms(val: Option<u64>) -> Option<u64> {
    val.filter(|&v| v > 0)
        .map(|v| v.clamp(MIN_PROBE_TIMEOUT_MS, MAX_PROBE_TIMEOUT_MS))
}

fn provider_key(model: &str) -> String {
    match model.split_once('/') {
        Some((prefix, _)) if !prefix.is_empty() => prefix.to_ascii_lowercase(),
        _ => "__unscoped__".to_string(),
    }
}

fn provider_alias_of(model: &str) -> Option<String> {
    model
        .split_once('/')
        .map(|(prefix, _)| prefix)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn status_for_error_code(code: &str) -> &'static str {
    match code {
        "timeout" => "timeout",
        "not_applicable" | "probe_mismatch" => "not_applicable",
        "not_configured" | "billing" => "not_configured",
        "deprecated" => "deprecated",
        _ => "failed",
    }
}

fn skip_reason_for_code(code: &str, explicit: Option<&str>) -> Option<String> {
    if let Some(exp) = explicit {
        return Some(exp.to_string());
    }
    match code {
        "probe_mismatch" => Some("probeMismatch".to_string()),
        "not_applicable" => Some("notApplicable".to_string()),
        "auth" | "billing" | "not_configured" => Some("needsConnection".to_string()),
        _ => None,
    }
}

fn sanitize_err_opt(msg: Option<&str>) -> Option<String> {
    let raw = msg?.trim();
    if raw.is_empty() {
        return None;
    }
    let truncated: String = raw.chars().take(240).collect();
    Some(redact_secrets(&truncated))
}

fn normalize_models_input(input: &[Value]) -> Vec<BatchEntry> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in input {
        let model_opt = if let Some(s) = item.as_str() {
            Some(s)
        } else {
            item.get("model")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
        };
        let Some(raw_model) = model_opt else {
            continue;
        };
        let trimmed: String = raw_model.trim().chars().take(200).collect();
        if trimmed.is_empty() || !seen.insert(trimmed.clone()) {
            continue;
        }
        let kind_raw = item.get("kind").and_then(|v| v.as_str());
        let kind = normalize_kind(kind_raw);
        out.push(BatchEntry {
            model: trimmed,
            kind,
        });
    }
    out
}

fn make_pending_record(entry: &BatchEntry) -> BatchResultRecord {
    BatchResultRecord {
        model_id: entry.model.clone(),
        provider_alias: provider_alias_of(&entry.model),
        kind: entry.kind.clone(),
        status: "pending".to_string(),
        latency_ms: None,
        status_code: None,
        error_code: None,
        error_message: None,
        inconclusive: false,
        connection_id: None,
        connection_name: None,
        upstream_model: None,
        attempt_count: 0,
        verdict_note: None,
        skip_reason: None,
        tested_at: None,
    }
}

fn apply_record_patch(inner: &mut BatchJobInner, model: &str, new_rec: BatchResultRecord) -> bool {
    let Some(&idx) = inner.index_by_model.get(model) else {
        return false;
    };
    let prev = inner.results[idx].clone();
    let next_status = new_rec.status.clone();
    let next_inc = new_rec.inconclusive;
    let next_code = new_rec.error_code.clone();
    inner.results[idx] = new_rec;
    if prev.status != next_status || prev.inconclusive != next_inc || prev.error_code != next_code {
        inner.summary.add_record_delta(
            &prev.status,
            prev.inconclusive,
            prev.error_code.as_deref(),
            -1,
        );
        inner.summary.add_record_delta(
            &next_status,
            next_inc,
            next_code.as_deref(),
            1,
        );
    }
    if next_status == "testing" {
        if !inner.testing_models.iter().any(|m| m == model) {
            inner.testing_models.push(model.to_string());
        }
    } else {
        inner.testing_models.retain(|m| m != model);
    }
    true
}

fn remember_result(inner: &mut BatchJobInner, rec: BatchResultRecord) {
    inner.latest_result = Some(rec.clone());
    inner.recent_results.push_back(rec);
    while inner.recent_results.len() > RECENT_RESULTS_LIMIT {
        inner.recent_results.pop_front();
    }
}

fn snapshot_locked(job: &BatchJobState, inner: &BatchJobInner, include_results: bool) -> Value {
    let now_ms = Utc::now().timestamp_millis();
    let terminal = inner.status.is_terminal();
    let elapsed_ms = (inner.finished_at_ms.unwrap_or(now_ms) - job.started_at_ms).max(0);
    let current = inner.testing_models.first().cloned();
    let recent: Vec<&BatchResultRecord> = inner.recent_results.iter().collect();

    let mut obj = json!({
        "jobId": job.id,
        "status": inner.status.as_str(),
        "paused": inner.paused,
        "stopping": inner.stopping,
        "trigger": job.trigger,
        "concurrency": job.concurrency,
        "timeoutMs": job.timeout_ms,
        "createdAt": job.created_at_iso,
        "startedAt": job.started_at_ms,
        "finishedAt": inner.finished_at_ms,
        "elapsedMs": elapsed_ms,
        "current": current,
        "activeModels": inner.testing_models,
        "summary": inner.summary,
        "latestResult": inner.latest_result,
        "recentResults": recent,
        "report": inner.report,
    });
    if terminal || include_results {
        obj["results"] = serde_json::to_value(&inner.results).unwrap_or_else(|_| json!([]));
    }
    obj
}

fn checkpoint_locked(job: &BatchJobState, inner: &BatchJobInner) -> Value {
    json!({
        "id": job.id,
        "status": inner.status.as_str(),
        "trigger": job.trigger,
        "concurrency": job.concurrency,
        "timeoutMs": job.timeout_ms,
        "entries": job.entries,
        "createdAt": job.created_at_iso,
        "startedAt": job.started_at_ms,
        "finishedAt": inner.finished_at_ms,
        "paused": inner.paused,
        "stopping": inner.stopping,
        "deadProviders": inner.dead_providers.iter().cloned().collect::<Vec<_>>(),
        "report": inner.report,
    })
}

pub fn build_report(
    created_at_iso: &str,
    started_at_ms: i64,
    finished_at_ms: i64,
    stopping: bool,
    results: &[BatchResultRecord],
) -> Value {
    let mut per_provider: BTreeMap<String, (usize, usize, usize, usize, usize, usize)> =
        BTreeMap::new();
    let mut errors: HashMap<&'static str, usize> = HashMap::new();
    let mut failed_models: Vec<String> = Vec::new();
    let mut inconclusive_models: Vec<String> = Vec::new();
    let mut timeout_models: Vec<String> = Vec::new();
    let mut deprecated_models: Vec<String> = Vec::new();
    let mut skipped_needs_conn = 0usize;
    let mut skipped_dead_provider = 0usize;
    let mut skipped_probe_mismatch = 0usize;
    let mut skipped_not_applicable = 0usize;

    let mut working_count = 0usize;
    let mut failed_count = 0usize;
    let mut timeout_count = 0usize;
    let mut not_applicable_count = 0usize;
    let mut not_configured_count = 0usize;
    let mut deprecated_count = 0usize;

    for r in results {
        let prov = provider_key(&r.model_id);
        let stats = per_provider.entry(prov).or_insert((0, 0, 0, 0, 0, 0));
        // tuple: (passed, failed, timeout, not_applicable, not_configured, deprecated)

        if let Some(reason) = r
            .skip_reason
            .as_deref()
            .or_else(|| r.error_code.as_deref().and_then(|c| match c {
                "probe_mismatch" => Some("probeMismatch"),
                "not_applicable" => Some("notApplicable"),
                "auth" | "billing" | "not_configured" => Some("needsConnection"),
                _ => None,
            }))
        {
            match reason {
                "needsConnection" => skipped_needs_conn += 1,
                "deadProvider" => skipped_dead_provider += 1,
                "probeMismatch" => skipped_probe_mismatch += 1,
                "notApplicable" => skipped_not_applicable += 1,
                _ => {}
            }
        }

        if r.status == "passed" {
            stats.0 += 1;
            working_count += 1;
            continue;
        }
        if r.status == "not_applicable" {
            stats.3 += 1;
            not_applicable_count += 1;
            if r.error_code.as_deref().map(is_inconclusive_code).unwrap_or(false) || r.inconclusive {
                inconclusive_models.push(r.model_id.clone());
            }
            continue;
        }
        if r.status == "not_configured" {
            stats.4 += 1;
            not_configured_count += 1;
            inconclusive_models.push(r.model_id.clone());
            continue;
        }
        if r.status != "failed" && r.status != "timeout" && r.status != "deprecated" {
            if r.status == "cancelled" {
                inconclusive_models.push(r.model_id.clone());
            }
            continue;
        }

        let err_code = r.error_code.as_deref().unwrap_or("unknown");
        let is_inconc = r.inconclusive || is_inconclusive_code(err_code);

        if r.status == "timeout" {
            stats.2 += 1;
            timeout_count += 1;
            timeout_models.push(r.model_id.clone());
            inconclusive_models.push(r.model_id.clone());
        } else if r.status == "deprecated" {
            stats.5 += 1;
            stats.1 += 1;
            deprecated_count += 1;
            failed_count += 1;
            deprecated_models.push(r.model_id.clone());
            failed_models.push(r.model_id.clone());
        } else {
            stats.1 += 1;
            failed_count += 1;
            if is_inconc {
                inconclusive_models.push(r.model_id.clone());
            } else {
                failed_models.push(r.model_id.clone());
            }
        }

        let category = if err_code == "timeout" || r.status == "timeout" {
            "Timeout"
        } else if err_code == "deprecated" || r.status == "deprecated" {
            "404 Deprecated"
        } else if r.status_code == Some(401) {
            "401 Auth"
        } else if r.status_code == Some(403) {
            "403 Restricted"
        } else if r.status_code == Some(429) {
            "429 Quota"
        } else if r.status_code == Some(404) {
            "404 Unsupported"
        } else if err_code == "network" {
            "Network"
        } else if err_code == "not_configured" {
            "Not configured"
        } else if err_code == "billing" {
            "Billing / plan"
        } else if err_code == "probe_mismatch" {
            "Probe mismatch"
        } else if err_code == "auth" {
            "Auth"
        } else if err_code == "upstream_error" {
            "Upstream error"
        } else {
            "Other"
        };
        *errors.entry(category).or_insert(0) += 1;
    }

    let mut error_categories: Vec<Value> = errors
        .into_iter()
        .map(|(cat, count)| json!({ "category": cat, "count": count }))
        .collect();
    error_categories.sort_by(|a, b| {
        b["count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["count"].as_u64().unwrap_or(0))
    });

    let providers: Vec<Value> = per_provider
        .into_iter()
        .map(|(provider, (passed, failed, timeout, not_app, not_conf, depr))| {
            json!({
                "provider": provider,
                "passed": passed,
                "failed": failed,
                "timeout": timeout,
                "notApplicable": not_app,
                "notConfigured": not_conf,
                "deprecated": depr,
            })
        })
        .collect();

    let finished_iso = DateTime::<Utc>::from_timestamp_millis(finished_at_ms)
        .unwrap_or_else(Utc::now)
        .to_rfc3339();

    json!({
        "startedAt": created_at_iso,
        "finishedAt": finished_iso,
        "durationMs": (finished_at_ms - started_at_ms).max(0),
        "total": results.len(),
        "workingCount": working_count,
        "passed": working_count,
        "failedCount": failed_count,
        "confirmedFailedCount": failed_models.len(),
        "inconclusiveCount": inconclusive_models.len(),
        "failed": failed_count + timeout_count,
        "timeoutCount": timeout_count,
        "notApplicableCount": not_applicable_count,
        "notConfiguredCount": not_configured_count,
        "deprecatedCount": deprecated_count,
        "skippedByReason": {
            "needsConnection": skipped_needs_conn,
            "deadProvider": skipped_dead_provider,
            "probeMismatch": skipped_probe_mismatch,
            "notApplicable": skipped_not_applicable,
        },
        "stopped": stopping,
        "providers": providers,
        "errorCategories": error_categories,
        "confirmedFailedModels": failed_models,
        "failedModels": failed_models,
        "inconclusiveModels": inconclusive_models,
        "timeoutModels": timeout_models,
        "deprecatedModels": deprecated_models,
    })
}

async fn flush_dirty_batches(state: &AppState, job: &BatchJobState) {
    let (model_entries, job_entries) = {
        let mut inner = job.inner.lock().await;
        (
            std::mem::take(&mut inner.dirty_model_results),
            std::mem::take(&mut inner.dirty_job_results),
        )
    };
    let had_model_writes = !model_entries.is_empty();
    if had_model_writes {
        if let Err(e) = state.db.kv_set_many("modelTestResults", &model_entries).await {
            tracing::warn!(error = %e, "Failed flushing modelTestResults batch");
        }
    }
    if !job_entries.is_empty() {
        if let Err(e) = state.db.kv_set_many("modelTestBatchResults", &job_entries).await {
            tracing::warn!(error = %e, "Failed flushing modelTestBatchResults batch");
        }
    }
    if had_model_writes {
        state.invalidate_domains(&["models"]).await;
    }
}

fn schedule_coalesced_update(job: &Arc<BatchJobState>, inner: &mut BatchJobInner) {
    if inner.update_scheduled || inner.status.is_terminal() {
        return;
    }
    inner.update_scheduled = true;
    let j = job.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(UPDATE_INTERVAL_MS)).await;
        let snapshot_opt = {
            let mut locked = j.inner.lock().await;
            if !locked.update_scheduled || locked.status.is_terminal() {
                None
            } else {
                locked.update_scheduled = false;
                Some(snapshot_locked(&j, &locked, false))
            }
        };
        if let Some(snap) = snapshot_opt {
            let _ = j.emitter.send(("update".to_string(), snap));
        }
    });
}

fn drain_dead_provider_locked(
    job: &BatchJobState,
    inner: &mut BatchJobInner,
    alias_key: &str,
) {
    if !inner.dead_providers.insert(alias_key.to_string()) {
        return;
    }
    let mut kept = VecDeque::with_capacity(inner.queue.len());
    let mut drained = Vec::new();
    while let Some(item) = inner.queue.pop_front() {
        if provider_key(&item.model) == alias_key {
            drained.push(item);
        } else {
            kept.push_back(item);
        }
    }
    inner.queue = kept;
    if drained.is_empty() {
        return;
    }
    let tested_at = Utc::now().to_rfc3339();
    for entry in drained {
        let should_update = inner
            .index_by_model
            .get(&entry.model)
            .and_then(|&idx| inner.results.get(idx))
            .map(|r| r.status == "pending")
            .unwrap_or(false);
        if !should_update {
            continue;
        }
        let rec = BatchResultRecord {
            model_id: entry.model.clone(),
            provider_alias: provider_alias_of(&entry.model),
            kind: entry.kind.clone(),
            status: "not_configured".to_string(),
            latency_ms: None,
            status_code: None,
            error_code: Some("not_configured".to_string()),
            error_message: Some("Provider connection failed earlier in this run".to_string()),
            inconclusive: true,
            connection_id: None,
            connection_name: None,
            upstream_model: None,
            attempt_count: 0,
            verdict_note: None,
            skip_reason: Some("deadProvider".to_string()),
            tested_at: Some(tested_at.clone()),
        };
        let kv_entry = (
            format!("{}::{}", entry.model, entry.kind),
            json!({
                "kind": entry.kind,
                "status": "not_configured",
                "errorCode": "not_configured",
                "errorMessage": rec.error_message,
                "inconclusive": true,
                "providerAlias": rec.provider_alias,
                "attemptCount": 0,
                "testedAt": rec.tested_at,
            }),
        );
        let rec_val = serde_json::to_value(&rec).unwrap_or(Value::Null);
        inner.dirty_model_results.push(kv_entry);
        inner
            .dirty_job_results
            .push((format!("{}:{}", job.id, entry.model), rec_val));
        apply_record_patch(inner, &entry.model, rec);
    }
}

async fn persist_checkpoint(state: &AppState, job: &BatchJobState) {
    let checkpoint = {
        let inner = job.inner.lock().await;
        checkpoint_locked(job, &inner)
    };
    if let Err(e) = state
        .db
        .kv_set("modelTestBatch", "activeJob", &checkpoint)
        .await
    {
        tracing::warn!(error = %e, "Failed persisting batch checkpoint");
    }
}

async fn run_one_model(state: AppState, job: Arc<BatchJobState>, entry: BatchEntry) {
    let mut cancel_rx = job.cancel_tx.subscribe();
    let timeout_ms = job.timeout_ms;

    let outcome_opt = if *cancel_rx.borrow() {
        None
    } else {
        tokio::select! {
            biased;
            _ = async {
                let _ = cancel_rx.wait_for(|&c| c).await;
            } => None,
            out = execute_probe_with_retry(&state, &entry.model, &entry.kind, timeout_ms, None) => {
                Some(out)
            }
        }
    };

    let (need_flush, p_key) = {
        let mut inner = job.inner.lock().await;
        let pkey = provider_key(&entry.model);
        inner.active_count = inner.active_count.saturating_sub(1);
        let next_p = inner
            .provider_counts
            .get(&pkey)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);
        if next_p == 0 {
            inner.provider_counts.remove(&pkey);
        } else {
            inner.provider_counts.insert(pkey.clone(), next_p);
        }

        let rec = match outcome_opt {
            None => BatchResultRecord {
                model_id: entry.model.clone(),
                provider_alias: provider_alias_of(&entry.model),
                kind: entry.kind.clone(),
                status: "cancelled".to_string(),
                latency_ms: None,
                status_code: None,
                error_code: Some("cancelled".to_string()),
                error_message: Some("Cancelled before probe completed".to_string()),
                inconclusive: true,
                connection_id: None,
                connection_name: None,
                upstream_model: None,
                attempt_count: 1,
                verdict_note: None,
                skip_reason: None,
                tested_at: Some(Utc::now().to_rfc3339()),
            },
            Some(outcome) => {
                let err_code = if outcome.ok {
                    None
                } else {
                    Some(
                        outcome
                            .error_code
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string()),
                    )
                };
                let status = if outcome.ok {
                    "passed"
                } else {
                    status_for_error_code(err_code.as_deref().unwrap_or("unknown"))
                };
                let rec_obj = BatchResultRecord {
                    model_id: entry.model.clone(),
                    provider_alias: provider_alias_of(&entry.model),
                    kind: entry.kind.clone(),
                    status: status.to_string(),
                    latency_ms: Some(outcome.latency_ms),
                    status_code: outcome.status_code,
                    error_code: err_code.clone(),
                    error_message: if outcome.ok {
                        None
                    } else {
                        sanitize_err_opt(outcome.error.as_deref())
                    },
                    inconclusive: !outcome.ok && outcome.inconclusive,
                    connection_id: outcome.connection_id.clone(),
                    connection_name: outcome.connection_name.clone(),
                    upstream_model: outcome.upstream_model.clone(),
                    attempt_count: outcome.attempt.max(1),
                    verdict_note: outcome.verdict_note.clone(),
                    skip_reason: if outcome.ok {
                        None
                    } else {
                        skip_reason_for_code(err_code.as_deref().unwrap_or("unknown"), None)
                    },
                    tested_at: Some(Utc::now().to_rfc3339()),
                };

                let (kv_key, kv_rec) =
                    build_test_result_kv_for_kind(&entry.model, &entry.kind, &outcome);
                inner.dirty_model_results.push((kv_key, kv_rec));
                let rec_val = serde_json::to_value(&rec_obj).unwrap_or(Value::Null);
                inner
                    .dirty_job_results
                    .push((format!("{}:{}", job.id, entry.model), rec_val));
                rec_obj
            }
        };

        let is_dead_auth = rec.error_code.as_deref() == Some("auth");
        apply_record_patch(&mut inner, &entry.model, rec.clone());
        remember_result(&mut inner, rec);

        if is_dead_auth {
            drain_dead_provider_locked(&job, &mut inner, &pkey);
        }

        schedule_coalesced_update(&job, &mut inner);
        let need_flush = inner.dirty_model_results.len() >= DB_FLUSH_BATCH_SIZE
            || inner.dirty_job_results.len() >= DB_FLUSH_BATCH_SIZE;
        (need_flush, pkey)
    };
    let _ = p_key;

    if need_flush {
        flush_dirty_batches(&state, &job).await;
    }

    job.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
}

async fn finalize_job(state: AppState, job: Arc<BatchJobState>, final_status: JobStatus) {
    let (now_ms, stopping_flag, results_snap, report, auto_finish_opt) = {
        let mut inner = job.inner.lock().await;
        if inner.finalizing || inner.finished_at_ms.is_some() {
            return;
        }
        inner.finalizing = true;
        inner.paused = false;
        inner.update_scheduled = false;

        let now_ms = Utc::now().timestamp_millis();
        if matches!(final_status, JobStatus::Cancelled) || inner.stopping {
            let tested_at = Utc::now().to_rfc3339();
            let pending_indices: Vec<usize> = inner
                .results
                .iter()
                .enumerate()
                .filter(|(_, r)| r.status == "pending" || r.status == "testing")
                .map(|(i, _)| i)
                .collect();
            for idx in pending_indices {
                let mut rec = inner.results[idx].clone();
                rec.status = "cancelled".to_string();
                rec.error_code = Some("cancelled".to_string());
                rec.inconclusive = true;
                rec.tested_at = Some(tested_at.clone());
                let model = rec.model_id.clone();
                apply_record_patch(&mut inner, &model, rec);
            }
        }
        inner.queue.clear();
        inner.testing_models.clear();

        let stopping_flag = matches!(final_status, JobStatus::Cancelled) || inner.stopping;
        let rep = build_report(
            &job.created_at_iso,
            job.started_at_ms,
            now_ms,
            stopping_flag,
            &inner.results,
        );
        inner.report = Some(rep.clone());
        let auto_ctx = inner.auto_finish.take();
        (now_ms, stopping_flag, inner.results.clone(), rep, auto_ctx)
    };
    let _ = (stopping_flag, &results_snap);

    flush_dirty_batches(&state, &job).await;

    {
        let _guard = state.batch_manager.cleanup_lock.lock().await;
        if let Err(e) = state
            .db
            .kv_set("modelTestBatch", "lastModelTestReport", &report)
            .await
        {
            tracing::warn!(error = %e, "Failed saving lastModelTestReport");
        }
        if let Err(e) = state
            .db
            .kv_set("modelTestBatch", "lastReport", &report)
            .await
        {
            tracing::warn!(error = %e, "Failed saving lastReport");
        }
        if let Err(e) = state
            .db
            .kv_set("modelTestBatch", "activeJob", &Value::Null)
            .await
        {
            tracing::warn!(error = %e, "Failed clearing activeJob checkpoint");
        }
        if let Err(e) = state.db.kv_delete_scope("modelTestBatchResults").await {
            tracing::warn!(error = %e, "Failed clearing modelTestBatchResults scope");
        }
        state.invalidate_domains(&["models"]).await;
    }

    let snapshot = {
        let mut inner = job.inner.lock().await;
        inner.finished_at_ms = Some(now_ms);
        inner.status = final_status.clone();
        snapshot_locked(&job, &inner, true)
    };

    let _ = job.emitter.send(("update".to_string(), snapshot.clone()));
    let _ = job.emitter.send(("done".to_string(), snapshot.clone()));

    if let Some(ctx) = auto_finish_opt {
        apply_auto_test_outcome(&state, &ctx, &report, &job.id, &final_status, &snapshot).await;
    }
    {
        let mut auto_id = state.batch_manager.auto_job_id.write().await;
        if auto_id.as_deref() == Some(job.id.as_str()) {
            *auto_id = None;
        }
    }

    let mut inner = job.inner.lock().await;
    inner.finalizing = false;
}

fn spawn_scheduler(state: AppState, job: Arc<BatchJobState>) {
    tokio::spawn(async move {
        let mut wake_rx = job.wake_tx.subscribe();
        let mut last_flush = Instant::now();

        let final_status = loop {
            let seen_wake = *wake_rx.borrow();
            let mut to_spawn: Vec<BatchEntry> = Vec::new();
            let mut just_paused_snapshot: Option<Value> = None;
            let mut dirty_sse = false;

            let loop_action: Option<JobStatus> = {
                let mut inner = job.inner.lock().await;
                if inner.stopping {
                    if inner.active_count == 0 {
                        Some(JobStatus::Cancelled)
                    } else {
                        None
                    }
                } else if inner.paused {
                    if inner.active_count == 0 {
                        if inner.status != JobStatus::Paused {
                            inner.status = JobStatus::Paused;
                            inner.update_scheduled = false;
                            just_paused_snapshot = Some(snapshot_locked(&job, &inner, false));
                        }
                    }
                    None
                } else {
                    while inner.active_count < job.concurrency && !inner.queue.is_empty() {
                        let pick_idx = inner.queue.iter().position(|entry| {
                            let pk = provider_key(&entry.model);
                            !inner.dead_providers.contains(&pk)
                                && inner.provider_counts.get(&pk).copied().unwrap_or(0)
                                    < MAX_PER_PROVIDER
                        });
                        let Some(idx) = pick_idx else {
                            let dead_keys: Vec<String> = inner
                                .queue
                                .iter()
                                .map(|e| provider_key(&e.model))
                                .filter(|pk| inner.dead_providers.contains(pk))
                                .collect();
                            if !dead_keys.is_empty() {
                                for dk in dead_keys {
                                    // Drain any leftover entries for dead providers (e.g. restored checkpoint).
                                    inner.dead_providers.remove(&dk);
                                    drain_dead_provider_locked(&job, &mut inner, &dk);
                                }
                                dirty_sse = true;
                                continue;
                            }
                            break;
                        };
                        let entry = inner.queue.remove(idx).expect("checked idx");
                        let pk = provider_key(&entry.model);
                        inner.active_count += 1;
                        *inner.provider_counts.entry(pk).or_insert(0) += 1;

                        let testing_rec = inner
                            .index_by_model
                            .get(&entry.model)
                            .and_then(|&i| inner.results.get(i))
                            .cloned()
                            .map(|mut r| {
                                r.status = "testing".to_string();
                                r
                            });
                        if let Some(rec) = testing_rec {
                            apply_record_patch(&mut inner, &entry.model, rec);
                            dirty_sse = true;
                        }
                        to_spawn.push(entry);
                    }

                    if dirty_sse {
                        schedule_coalesced_update(&job, &mut inner);
                    }

                    if inner.queue.is_empty() && inner.active_count == 0 {
                        Some(JobStatus::Done)
                    } else {
                        None
                    }
                }
            };

            for entry in to_spawn {
                let st = state.clone();
                let j = job.clone();
                tokio::spawn(async move {
                    run_one_model(st, j, entry).await;
                });
            }

            if let Some(paused_snap) = just_paused_snapshot {
                flush_dirty_batches(&state, &job).await;
                persist_checkpoint(&state, &job).await;
                let _ = job.emitter.send(("update".to_string(), paused_snap));
                last_flush = Instant::now();
            } else if last_flush.elapsed() >= Duration::from_millis(DB_FLUSH_INTERVAL_MS) {
                flush_dirty_batches(&state, &job).await;
                last_flush = Instant::now();
            }

            if let Some(done_status) = loop_action {
                break done_status;
            }

            if *wake_rx.borrow() == seen_wake {
                let _ = tokio::time::timeout(
                    Duration::from_millis(DB_FLUSH_INTERVAL_MS),
                    wake_rx.changed(),
                )
                .await;
            }
        };

        finalize_job(state, job, final_status).await;
    });
}

impl BatchManager {
    pub async fn sweep_expired_jobs(&self) {
        let now_ms = Utc::now().timestamp_millis();
        let snapshot_list: Vec<(String, Arc<BatchJobState>)> = {
            let jobs = self.jobs.read().await;
            jobs.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let mut to_remove = Vec::new();
        for (id, job) in snapshot_list {
            let inner = job.inner.lock().await;
            if let Some(finished_at) = inner.finished_at_ms {
                if !inner.finalizing && (now_ms - finished_at > JOB_TTL_MS) {
                    to_remove.push(id);
                }
            }
        }
        if !to_remove.is_empty() {
            let mut jobs = self.jobs.write().await;
            for id in to_remove {
                jobs.remove(&id);
            }
        }
    }

    async fn insert_job_bounded(&self, job: Arc<BatchJobState>) {
        let mut jobs = self.jobs.write().await;
        if jobs.len() >= MAX_JOBS && !jobs.contains_key(&job.id) {
            let candidates: Vec<(String, i64)> = jobs
                .iter()
                .map(|(k, v)| (k.clone(), v.started_at_ms))
                .collect();
            let mut oldest_finished: Option<(String, i64)> = None;
            let mut oldest_any: Option<(String, i64)> = None;
            for (k, started) in candidates {
                if let Some(j) = jobs.get(&k) {
                    if let Ok(inner) = j.inner.try_lock() {
                        if inner.finished_at_ms.is_some()
                            && !inner.finalizing
                            && oldest_finished.as_ref().map(|o| started < o.1).unwrap_or(true)
                        {
                            oldest_finished = Some((k.clone(), started));
                        }
                    }
                }
                if oldest_any.as_ref().map(|o| started < o.1).unwrap_or(true) {
                    oldest_any = Some((k, started));
                }
            }
            if let Some((evict_id, _)) = oldest_finished.or(oldest_any) {
                jobs.remove(&evict_id);
            }
        }
        jobs.insert(job.id.clone(), job);
    }

    pub async fn restore_active_job(&self, state: &AppState) {
        self.restore_once
            .get_or_init(|| async {
                let Ok(Some(checkpoint)) = state.db.kv_get("modelTestBatch", "activeJob").await
                else {
                    return;
                };
                let id = checkpoint
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let Some(job_id) = id else {
                    return;
                };
                let status_str = checkpoint
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("running");
                let has_report = checkpoint.get("report").map(|v| !v.is_null()).unwrap_or(false);
                if has_report || matches!(status_str, "done" | "cancelled" | "completed") {
                    let _ = state
                        .db
                        .kv_set("modelTestBatch", "activeJob", &Value::Null)
                        .await;
                    let _ = state.db.kv_delete_scope("modelTestBatchResults").await;
                    return;
                }

                let entries_val = checkpoint
                    .get("entries")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let entries = normalize_models_input(&entries_val);
                if entries.is_empty() {
                    let _ = state
                        .db
                        .kv_set("modelTestBatch", "activeJob", &Value::Null)
                        .await;
                    let _ = state.db.kv_delete_scope("modelTestBatchResults").await;
                    return;
                }

                let stored_rows = state
                    .db
                    .kv_get_all("modelTestBatchResults")
                    .await
                    .unwrap_or_default();
                let mut stored_by_model: HashMap<String, BatchResultRecord> = HashMap::new();
                let prefix = format!("{job_id}:");
                for (k, v) in stored_rows {
                    if let Some(model_id) = k.strip_prefix(&prefix) {
                        if let Ok(rec) = serde_json::from_value::<BatchResultRecord>(v) {
                            stored_by_model.insert(model_id.to_string(), rec);
                        }
                    }
                }

                let mut results = Vec::with_capacity(entries.len());
                let mut index_by_model = HashMap::with_capacity(entries.len());
                let mut queue = VecDeque::new();
                for entry in &entries {
                    let rec = stored_by_model
                        .remove(&entry.model)
                        .unwrap_or_else(|| make_pending_record(entry));
                    let finished_row = matches!(
                        rec.status.as_str(),
                        "passed"
                            | "failed"
                            | "timeout"
                            | "not_applicable"
                            | "not_configured"
                            | "deprecated"
                            | "cancelled"
                    );
                    if !finished_row {
                        queue.push_back(entry.clone());
                    }
                    index_by_model.insert(entry.model.clone(), results.len());
                    results.push(rec);
                }

                let paused = status_str == "paused" || status_str == "pausing";
                let stopping = status_str == "stopping";
                let status = if stopping {
                    JobStatus::Stopping
                } else if paused {
                    JobStatus::Paused
                } else {
                    JobStatus::Running
                };
                let concurrency = clamp_concurrency(
                    checkpoint
                        .get("concurrency")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                );
                let timeout_ms = clamp_timeout_ms(checkpoint.get("timeoutMs").and_then(|v| v.as_u64()));
                let trigger = checkpoint
                    .get("trigger")
                    .and_then(|v| v.as_str())
                    .unwrap_or("manual")
                    .to_string();
                let created_at_iso = checkpoint
                    .get("createdAt")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| Utc::now().to_rfc3339());
                let started_at_ms = checkpoint
                    .get("startedAt")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(|| Utc::now().timestamp_millis());
                let dead_providers: HashSet<String> = checkpoint
                    .get("deadProviders")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let summary = BatchSummary::from_results(&results);
                let (wake_tx, _) = watch::channel(0u64);
                let (cancel_tx, _) = watch::channel(stopping);
                let (emitter, _) = broadcast::channel(256);

                let job = Arc::new(BatchJobState {
                    id: job_id,
                    trigger,
                    concurrency,
                    timeout_ms,
                    entries,
                    created_at_iso,
                    started_at_ms,
                    inner: Mutex::new(BatchJobInner {
                        status,
                        paused,
                        stopping,
                        finalizing: false,
                        finished_at_ms: None,
                        results,
                        index_by_model,
                        testing_models: Vec::new(),
                        summary,
                        latest_result: None,
                        recent_results: VecDeque::new(),
                        queue,
                        active_count: 0,
                        provider_counts: HashMap::new(),
                        dead_providers,
                        report: None,
                        update_scheduled: false,
                        dirty_model_results: Vec::new(),
                        dirty_job_results: Vec::new(),
                        auto_finish: None,
                    }),
                    wake_tx,
                    cancel_tx,
                    emitter,
                });
                self.insert_job_bounded(job.clone()).await;
                spawn_scheduler(state.clone(), job);
            })
            .await;
    }

    pub async fn active_job(&self, state: &AppState) -> Option<Arc<BatchJobState>> {
        self.restore_active_job(state).await;
        self.sweep_expired_jobs().await;
        let snapshot_list: Vec<Arc<BatchJobState>> = {
            let jobs = self.jobs.read().await;
            jobs.values().cloned().collect()
        };
        let mut active: Option<Arc<BatchJobState>> = None;
        for job in snapshot_list {
            let inner = job.inner.lock().await;
            if !inner.status.is_terminal() && !inner.finalizing {
                active = Some(job.clone());
            }
        }
        active
    }

    pub async fn get_job(&self, state: &AppState, job_id: &str) -> Option<Arc<BatchJobState>> {
        self.restore_active_job(state).await;
        self.sweep_expired_jobs().await;
        self.jobs.read().await.get(job_id).cloned()
    }

    pub async fn create_job(
        &self,
        state: &AppState,
        entries: Vec<BatchEntry>,
        concurrency: Option<usize>,
        timeout_ms: Option<u64>,
        trigger: &str,
        auto_finish: Option<AutoFinishContext>,
    ) -> Result<Arc<BatchJobState>, (StatusCode, &'static str)> {
        if entries.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "At least one model is required"));
        }
        if entries.len() > MAX_MODELS_PER_JOB {
            return Err((StatusCode::BAD_REQUEST, "Too many models requested for batch"));
        }
        self.restore_active_job(state).await;
        self.sweep_expired_jobs().await;
        if self.active_job(state).await.is_some() {
            return Err((StatusCode::CONFLICT, "A model test batch is already active"));
        }

        // Wait for any previous job cleanup before resetting checkpoint/results.
        {
            let _guard = self.cleanup_lock.lock().await;
            let _ = state.db.kv_delete_scope("modelTestBatchResults").await;
        }

        let conc = clamp_concurrency(concurrency);
        let eff_timeout = clamp_timeout_ms(timeout_ms);
        let job_id = uuid::Uuid::new_v4().to_string();
        let created_at_iso = Utc::now().to_rfc3339();
        let started_at_ms = Utc::now().timestamp_millis();

        let mut results = Vec::with_capacity(entries.len());
        let mut index_by_model = HashMap::with_capacity(entries.len());
        for (idx, e) in entries.iter().enumerate() {
            index_by_model.insert(e.model.clone(), idx);
            results.push(make_pending_record(e));
        }
        let summary = BatchSummary::from_results(&results);
        let queue = VecDeque::from(entries.clone());
        let (wake_tx, _) = watch::channel(0u64);
        let (cancel_tx, _) = watch::channel(false);
        let (emitter, _) = broadcast::channel(256);

        let job = Arc::new(BatchJobState {
            id: job_id,
            trigger: trigger.to_string(),
            concurrency: conc,
            timeout_ms: eff_timeout,
            entries,
            created_at_iso,
            started_at_ms,
            inner: Mutex::new(BatchJobInner {
                status: JobStatus::Running,
                paused: false,
                stopping: false,
                finalizing: false,
                finished_at_ms: None,
                results,
                index_by_model,
                testing_models: Vec::new(),
                summary,
                latest_result: None,
                recent_results: VecDeque::new(),
                queue,
                active_count: 0,
                provider_counts: HashMap::new(),
                dead_providers: HashSet::new(),
                report: None,
                update_scheduled: false,
                dirty_model_results: Vec::new(),
                dirty_job_results: Vec::new(),
                auto_finish,
            }),
            wake_tx,
            cancel_tx,
            emitter,
        });

        self.insert_job_bounded(job.clone()).await;
        persist_checkpoint(state, &job).await;
        spawn_scheduler(state.clone(), job.clone());
        Ok(job)
    }

    pub async fn pause_job(&self, state: &AppState, job_id: &str) -> Option<Value> {
        let job = self.get_job(state, job_id).await?;
        let (changed, snapshot) = {
            let mut inner = job.inner.lock().await;
            if inner.finalizing || inner.status.is_terminal() || inner.stopping {
                return None;
            }
            if inner.paused || inner.status == JobStatus::Pausing {
                (false, snapshot_locked(&job, &inner, false))
            } else {
                inner.paused = true;
                inner.status = JobStatus::Pausing;
                inner.update_scheduled = false;
                (true, snapshot_locked(&job, &inner, false))
            }
        };
        if changed {
            persist_checkpoint(state, &job).await;
            job.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
            let _ = job.emitter.send(("update".to_string(), snapshot.clone()));
        }
        Some(snapshot)
    }

    pub async fn resume_job(&self, state: &AppState, job_id: &str) -> Option<Value> {
        let job = self.get_job(state, job_id).await?;
        let (changed, snapshot) = {
            let mut inner = job.inner.lock().await;
            if inner.finalizing || inner.status.is_terminal() {
                return None;
            }
            if !inner.paused && !inner.stopping && inner.status == JobStatus::Running {
                (false, snapshot_locked(&job, &inner, false))
            } else {
                inner.paused = false;
                inner.stopping = false;
                inner.status = JobStatus::Running;
                inner.update_scheduled = false;
                (true, snapshot_locked(&job, &inner, false))
            }
        };
        if changed {
            persist_checkpoint(state, &job).await;
            job.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
            let _ = job.emitter.send(("update".to_string(), snapshot.clone()));
        }
        Some(snapshot)
    }

    pub async fn cancel_job(&self, state: &AppState, job_id: &str) -> Option<Value> {
        let job = self.get_job(state, job_id).await?;
        let (changed, snapshot) = {
            let mut inner = job.inner.lock().await;
            if inner.finalizing || inner.status.is_terminal() {
                return None;
            }
            if inner.stopping {
                (false, snapshot_locked(&job, &inner, false))
            } else {
                inner.stopping = true;
                inner.paused = false;
                inner.status = JobStatus::Stopping;
                inner.update_scheduled = false;
                (true, snapshot_locked(&job, &inner, false))
            }
        };
        if changed {
            let _ = job.cancel_tx.send_replace(true);
            persist_checkpoint(state, &job).await;
            job.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
            let _ = job.emitter.send(("update".to_string(), snapshot.clone()));
        }
        Some(snapshot)
    }
}

async fn load_last_report(state: &AppState) -> Option<Value> {
    if let Ok(Some(v)) = state
        .db
        .kv_get("modelTestBatch", "lastModelTestReport")
        .await
    {
        if !v.is_null() {
            return Some(v);
        }
    }
    state
        .db
        .kv_get("modelTestBatch", "lastReport")
        .await
        .ok()
        .flatten()
        .filter(|v| !v.is_null())
}

// ── Timezone & schedule helpers ────────────────────────────────

pub fn parse_run_at(value: &str) -> Option<(u32, u32)> {
    let trimmed = value.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    if h_str.len() != 2 || m_str.len() != 2 {
        return None;
    }
    let h: u32 = h_str.parse().ok()?;
    let m: u32 = m_str.parse().ok()?;
    if h < 24 && m < 60 {
        Some((h, m))
    } else {
        None
    }
}

fn sanitize_tz_name(tz: &str) -> Option<&str> {
    let t = tz.trim();
    if t.is_empty() || t.len() > 64 || t.contains("..") || t.starts_with('/') {
        return None;
    }
    if t.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
    {
        Some(t)
    } else {
        None
    }
}

fn fallback_tz_offset_secs(tz: &str) -> Option<i32> {
    match tz {
        "UTC" | "Etc/UTC" | "GMT" => Some(0),
        "Asia/Kolkata" | "Asia/Calcutta" => Some(5 * 3600 + 30 * 60),
        "Asia/Dubai" => Some(4 * 3600),
        "Asia/Singapore" => Some(8 * 3600),
        "America/New_York" => Some(-5 * 3600),
        "Europe/London" => Some(0),
        "Australia/Sydney" => Some(10 * 3600),
        _ => None,
    }
}

fn parse_tzif_offset_secs(bytes: &[u8], unix_secs: i64) -> Option<i32> {
    if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
        return None;
    }
    let version = bytes[4];
    let read_u32 = |off: usize| -> Option<usize> {
        bytes
            .get(off..off + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as usize)
    };
    let read_i32 = |off: usize| -> Option<i32> {
        bytes
            .get(off..off + 4)
            .map(|s| i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };
    let read_i64 = |off: usize| -> Option<i64> {
        bytes
            .get(off..off + 8)
            .map(|s| i64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    };

    let ttisgmtcnt = read_u32(20)?;
    let ttisstdcnt = read_u32(24)?;
    let leapcnt = read_u32(28)?;
    let timecnt = read_u32(32)?;
    let typecnt = read_u32(36)?;
    let charcnt = read_u32(40)?;

    if version == b'2' || version == b'3' || version == b'4' {
        let v1_body = timecnt
            .checked_mul(5)?
            .checked_add(typecnt.checked_mul(6)?)?
            .checked_add(charcnt)?
            .checked_add(leapcnt.checked_mul(8)?)?
            .checked_add(ttisstdcnt)?
            .checked_add(ttisgmtcnt)?;
        let v2_hdr = 44usize.checked_add(v1_body)?;
        if bytes.get(v2_hdr..v2_hdr + 4) == Some(b"TZif") && bytes.len() >= v2_hdr + 44 {
            let v2_timecnt = read_u32(v2_hdr + 32)?;
            let v2_typecnt = read_u32(v2_hdr + 36)?;
            if v2_typecnt == 0 {
                return None;
            }
            let times_start = v2_hdr + 44;
            let types_start = times_start.checked_add(v2_timecnt.checked_mul(8)?)?;
            let ttinfo_start = types_start.checked_add(v2_timecnt)?;
            let mut chosen_type = 0usize;
            for i in 0..v2_timecnt {
                let t = read_i64(times_start + i * 8)?;
                if t <= unix_secs {
                    chosen_type = *bytes.get(types_start + i)? as usize;
                } else {
                    break;
                }
            }
            let idx = chosen_type.min(v2_typecnt.saturating_sub(1));
            return read_i32(ttinfo_start + idx * 6);
        }
    }

    if typecnt == 0 {
        return None;
    }
    let times_start = 44usize;
    let types_start = times_start.checked_add(timecnt.checked_mul(4)?)?;
    let ttinfo_start = types_start.checked_add(timecnt)?;
    let mut chosen_type = 0usize;
    for i in 0..timecnt {
        let t = read_i32(times_start + i * 4)? as i64;
        if t <= unix_secs {
            chosen_type = *bytes.get(types_start + i)? as usize;
        } else {
            break;
        }
    }
    let idx = chosen_type.min(typecnt.saturating_sub(1));
    read_i32(ttinfo_start + idx * 6)
}

pub fn is_valid_timezone(tz: &str) -> bool {
    let Some(clean) = sanitize_tz_name(tz) else {
        return false;
    };
    if fallback_tz_offset_secs(clean).is_some() {
        return true;
    }
    let path = std::path::Path::new("/usr/share/zoneinfo").join(clean);
    std::fs::read(path)
        .ok()
        .and_then(|b| parse_tzif_offset_secs(&b, Utc::now().timestamp()))
        .is_some()
}

fn resolve_tz_offset(tz: Option<&str>, at: DateTime<Utc>) -> Option<FixedOffset> {
    let clean = tz.and_then(sanitize_tz_name)?;
    let path = std::path::Path::new("/usr/share/zoneinfo").join(clean);
    let secs = std::fs::read(path)
        .ok()
        .and_then(|b| parse_tzif_offset_secs(&b, at.timestamp()))
        .or_else(|| fallback_tz_offset_secs(clean))?;
    FixedOffset::east_opt(secs)
}

pub fn compute_next_run_at(
    run_at: &str,
    time_zone: Option<&str>,
    from: DateTime<Utc>,
) -> Option<String> {
    let (hour, minute) = parse_run_at(run_at)?;
    let wall_now: NaiveDateTime = if let Some(offset) = resolve_tz_offset(time_zone, from) {
        from.with_timezone(&offset).naive_local()
    } else {
        from.with_timezone(&chrono::Local).naive_local()
    };
    let date = NaiveDate::from_ymd_opt(wall_now.year(), wall_now.month(), wall_now.day())?;
    let target_time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let wall_target = NaiveDateTime::new(date, target_time);
    let mut delta = wall_target.signed_duration_since(wall_now);
    if delta <= chrono::Duration::zero() {
        delta += chrono::Duration::hours(24);
    }
    Some((from + delta).to_rfc3339())
}

// ── Auto-test settings & execution ─────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoTestSettings {
    pub enabled: bool,
    pub run_at: String,
    pub timezone: Option<String>,
    pub scope: String,
    pub selected_providers: Vec<String>,
    pub concurrency: usize,
    pub max_run_minutes: i64,
    pub disable_failed: bool,
    pub test_disabled: bool,
    pub only_free: bool,
    pub free_only_media: bool,
    pub disable_after_failures: usize,
    pub next_run_at: Option<String>,
    pub last_run: Option<Value>,
    #[serde(default)]
    pub failure_streaks: HashMap<String, usize>,
}

impl Default for AutoTestSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            run_at: "13:30".to_string(),
            timezone: None,
            scope: "all".to_string(),
            selected_providers: Vec::new(),
            concurrency: DEFAULT_CONCURRENCY,
            max_run_minutes: 360,
            disable_failed: true,
            test_disabled: false,
            only_free: false,
            free_only_media: true,
            disable_after_failures: 2,
            next_run_at: None,
            last_run: None,
            failure_streaks: HashMap::new(),
        }
    }
}

fn sanitize_failure_streaks(raw: Option<&Value>) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return out;
    };
    for (k, v) in obj {
        if out.len() >= 10_000 || k.len() > 300 {
            continue;
        }
        if let Some(n) = v.as_u64() {
            if n > 0 {
                out.insert(k.clone(), n.min(1000) as usize);
            }
        }
    }
    out
}

fn sanitize_last_run(raw: Option<&Value>) -> Option<Value> {
    let obj = raw.and_then(|v| v.as_object())?;
    let mut out = Map::new();
    for k in ["startedAt", "finishedAt", "trigger", "status", "jobId"] {
        if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
            out.insert(k.into(), Value::String(s.chars().take(64).collect()));
        }
    }
    for k in [
        "total",
        "passed",
        "failed",
        "timeout",
        "notConfigured",
        "notApplicable",
        "disabled",
        "reEnabled",
    ] {
        if let Some(n) = obj.get(k).and_then(|v| v.as_u64()) {
            out.insert(k.into(), json!(n));
        }
    }
    if let Some(arr) = obj.get("circuitBrokenProviders").and_then(|v| v.as_array()) {
        let uniq: BTreeSet<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .take(50)
            .collect();
        out.insert(
            "circuitBrokenProviders".into(),
            Value::Array(uniq.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(err) = obj.get("error").and_then(|v| v.as_str()) {
        out.insert("error".into(), Value::String(err.chars().take(240).collect()));
    }
    Some(Value::Object(out))
}

fn sanitize_auto_test_settings(raw: &Value) -> AutoTestSettings {
    let mut s = AutoTestSettings::default();
    let Some(obj) = raw.as_object() else {
        return s;
    };
    if let Some(b) = obj.get("enabled").and_then(|v| v.as_bool()) {
        s.enabled = b;
    }
    if let Some(r) = obj.get("runAt").and_then(|v| v.as_str()) {
        if parse_run_at(r).is_some() {
            s.run_at = r.trim().to_string();
        }
    }
    s.timezone = obj
        .get("timezone")
        .and_then(|v| v.as_str())
        .filter(|tz| is_valid_timezone(tz))
        .map(|tz| tz.trim().to_string());
    s.scope = if obj.get("scope").and_then(|v| v.as_str()) == Some("selected") {
        "selected".to_string()
    } else {
        "all".to_string()
    };
    if let Some(arr) = obj.get("selectedProviders").and_then(|v| v.as_array()) {
        let mut uniq = BTreeSet::new();
        for v in arr {
            if let Some(p) = v.as_str().map(str::trim).filter(|x| !x.is_empty()) {
                uniq.insert(p.to_string());
                if uniq.len() >= 200 {
                    break;
                }
            }
        }
        s.selected_providers = uniq.into_iter().collect();
    }
    s.concurrency = clamp_concurrency(
        obj.get("concurrency")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
    );
    if let Some(m) = obj.get("maxRunMinutes").and_then(|v| v.as_i64()) {
        s.max_run_minutes = m.clamp(5, 720);
    }
    if let Some(b) = obj.get("disableFailed").and_then(|v| v.as_bool()) {
        s.disable_failed = b;
    }
    if let Some(b) = obj.get("testDisabled").and_then(|v| v.as_bool()) {
        s.test_disabled = b;
    }
    if let Some(b) = obj.get("onlyFree").and_then(|v| v.as_bool()) {
        s.only_free = b;
    }
    if let Some(b) = obj.get("freeOnlyMedia").and_then(|v| v.as_bool()) {
        s.free_only_media = b;
    }
    if let Some(d) = obj.get("disableAfterFailures").and_then(|v| v.as_u64()) {
        s.disable_after_failures = (d as usize).clamp(1, 10);
    }
    s.next_run_at = obj
        .get("nextRunAt")
        .and_then(|v| v.as_str())
        .and_then(|str_iso| DateTime::parse_from_rfc3339(str_iso).ok())
        .map(|dt| dt.with_timezone(&Utc).to_rfc3339());
    s.last_run = sanitize_last_run(obj.get("lastRun"));
    s.failure_streaks = sanitize_failure_streaks(obj.get("failureStreaks"));
    s
}

fn public_auto_test_settings(settings: &AutoTestSettings) -> Value {
    json!({
        "enabled": settings.enabled,
        "runAt": settings.run_at,
        "timezone": settings.timezone,
        "scope": settings.scope,
        "selectedProviders": settings.selected_providers,
        "concurrency": settings.concurrency,
        "maxRunMinutes": settings.max_run_minutes,
        "disableFailed": settings.disable_failed,
        "testDisabled": settings.test_disabled,
        "onlyFree": settings.only_free,
        "freeOnlyMedia": settings.free_only_media,
        "disableAfterFailures": settings.disable_after_failures,
        "nextRunAt": settings.next_run_at,
        "lastRun": settings.last_run,
    })
}

async fn load_auto_test_settings(state: &AppState) -> AutoTestSettings {
    let raw = state
        .db
        .kv_get("autoTest", "settings")
        .await
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    let mut settings = sanitize_auto_test_settings(&raw);
    if settings.enabled && settings.next_run_at.is_none() {
        settings.next_run_at = compute_next_run_at(
            &settings.run_at,
            settings.timezone.as_deref(),
            Utc::now(),
        );
    }
    settings
}

async fn save_auto_test_settings(state: &AppState, settings: &AutoTestSettings) {
    let val = serde_json::to_value(settings).unwrap_or(Value::Null);
    if let Err(e) = state.db.kv_set("autoTest", "settings", &val).await {
        tracing::warn!(error = %e, "Failed saving autoTest settings");
    }
}

fn normalize_category_token(raw: &str) -> Option<&'static str> {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match clean.as_str() {
        "chat" | "llm" | "completion" | "completions" | "generation" | "imagetotext" | "vision" => {
            Some("llm")
        }
        "image" | "images" | "text2img" | "texttoimage" | "imagegeneration" => Some("image"),
        "tts" | "texttospeech" | "speechsynthesis" => Some("tts"),
        "stt" | "asr" | "speechtotext" | "transcription" => Some("stt"),
        "embedding" | "embeddings" => Some("embedding"),
        "video" | "text2video" => Some("video"),
        "search" | "websearch" | "webfetch" | "webfetchsearch" => Some("search"),
        _ => None,
    }
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wbytes = word.as_bytes();
    if wbytes.is_empty() || bytes.len() < wbytes.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(word) {
        let idx = start + pos;
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after_idx = idx + wbytes.len();
        let after_ok = after_idx == bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn infer_kind_from_model_id(id_or_name: &str) -> &'static str {
    let lower = id_or_name.to_ascii_lowercase();
    if lower.contains("whisper")
        || lower.contains("transcribe")
        || contains_word(&lower, "stt")
        || contains_word(&lower, "asr")
    {
        return "stt";
    }
    if contains_word(&lower, "tts")
        || lower.contains("text-to-speech")
        || lower.contains("text_to_speech")
        || lower.contains("text to speech")
        || lower.contains("speech")
        || lower.contains("voice")
        || lower.contains("polly")
    {
        return "tts";
    }
    if lower.contains("flux")
        || lower.contains("dall-e")
        || lower.contains("dall_e")
        || lower.contains("dalle")
        || lower.contains("imagen")
        || lower.contains("sdxl")
        || lower.contains("seedream")
        || lower.contains("gpt-image")
        || lower.contains("gpt_image")
    {
        return "image";
    }
    if lower.contains("embed")
        || lower.contains("bge-")
        || lower.contains("bge_")
        || lower.contains("gte-")
        || lower.contains("gte_")
        || lower.contains("e5-")
        || lower.contains("e5_")
        || lower.contains("text-embedding")
        || lower.contains("text_embedding")
    {
        return "embedding";
    }
    if lower.contains("veo")
        || lower.contains("kling")
        || lower.contains("sora")
        || lower.contains("runway")
        || lower.contains("seedance")
        || lower.contains("hailuo")
    {
        return "video";
    }
    if lower.contains("sonar")
        || lower.contains("tavily")
        || lower.contains("serper")
        || lower.contains("brave-search")
        || lower.contains("brave_search")
        || contains_word(&lower, "exa")
        || lower.contains("jina")
        || lower.contains("search")
    {
        return "search";
    }
    "llm"
}

fn classify_entry_kind(
    meta: Option<&Value>,
    model_id: &str,
    service_kinds: &[String],
) -> &'static str {
    if let Some(m) = meta {
        for field in ["type", "kinds", "kind", "category"] {
            match m.get(field) {
                Some(Value::String(s)) => {
                    if let Some(k) = normalize_category_token(s) {
                        return k;
                    }
                }
                Some(Value::Array(arr)) => {
                    if let Some(first) = arr.first().and_then(|v| v.as_str()) {
                        if let Some(k) = normalize_category_token(first) {
                            return k;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if !service_kinds.is_empty() {
        let mut has_chat = false;
        let mut non_chat: Vec<&'static str> = Vec::new();
        for sk in service_kinds {
            if let Some(k) = normalize_category_token(sk) {
                if k == "llm" {
                    has_chat = true;
                } else if !non_chat.contains(&k) {
                    non_chat.push(k);
                }
            }
        }
        if !has_chat && non_chat.len() == 1 {
            return non_chat[0];
        }
    }

    infer_kind_from_model_id(model_id)
}

fn pricing_num(entry: &Value, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(n) = entry.get(*k).and_then(|v| v.as_f64()) {
            return Some(n);
        }
    }
    None
}

fn is_free_model(
    pricing: &Map<String, Value>,
    alias: &str,
    provider_id: &str,
    model_id: &str,
    explicit_free: bool,
) -> bool {
    if explicit_free {
        return true;
    }
    let entry = pricing
        .get(alias)
        .and_then(|m| m.get(model_id))
        .or_else(|| pricing.get(provider_id).and_then(|m| m.get(model_id)));
    let Some(e) = entry else {
        return false;
    };
    let input = pricing_num(e, &["input", "prompt", "inputCost", "input_cost"]);
    let output = pricing_num(e, &["output", "completion", "outputCost", "output_cost"]);
    matches!(input, Some(v) if v == 0.0) && matches!(output, None | Some(0.0))
}

fn map_contains_model(
    map: &Map<String, Value>,
    provider_id: &str,
    alias: &str,
    model_id: &str,
) -> bool {
    for key in [provider_id, alias] {
        if key.is_empty() {
            continue;
        }
        if let Some(Value::Array(arr)) = map.get(key) {
            if arr.iter().any(|v| v.as_str() == Some(model_id)) {
                return true;
            }
        }
    }
    false
}

fn resolve_provider_alias(
    registry: &ProviderRegistry,
    node_aliases: &HashMap<String, String>,
    provider_id: &str,
) -> String {
    if let Some(a) = node_aliases.get(provider_id) {
        return a.clone();
    }
    if let Some(meta) = registry.get(provider_id) {
        return meta.alias.clone();
    }
    provider_id.to_string()
}

pub async fn collect_auto_test_models(
    state: &AppState,
    settings: &AutoTestSettings,
) -> Result<Vec<BatchEntry>, String> {
    const SCOPES: [&str; 6] = [
        "customModels",
        "modelAliases",
        "disabledModels",
        "modelBlocks",
        "syncedModels",
        "pricing",
    ];
    let (connections, nodes, mut scopes_map) = state
        .db
        .load_bootstrap_snapshot(&SCOPES)
        .await
        .map_err(|e| format!("Failed loading catalog snapshot: {e}"))?;

    let mut node_aliases: HashMap<String, String> = HashMap::new();
    let mut alias_to_node_id: HashMap<String, String> = HashMap::new();
    for n in &nodes {
        if let Some(id) = n.get("id").and_then(|v| v.as_str()) {
            let prefix = n
                .get("prefix")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            node_aliases.insert(id.to_string(), prefix.to_string());
            alias_to_node_id.insert(prefix.to_string(), id.to_string());
            alias_to_node_id.insert(prefix.to_ascii_lowercase(), id.to_string());
        }
    }

    let mut connected_ids: HashSet<String> = HashSet::new();
    for conn in &connections {
        if conn.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
            continue;
        }
        if let Some(p) = conn
            .get("provider")
            .or_else(|| conn.get("id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            connected_ids.insert(p.to_string());
            let norm = state.registry.normalize_id(p);
            connected_ids.insert(norm);
            if let Some(pfx) = conn
                .get("providerSpecificData")
                .and_then(|d| d.get("prefix"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                node_aliases.entry(p.to_string()).or_insert_with(|| pfx.to_string());
                alias_to_node_id.entry(pfx.to_string()).or_insert_with(|| p.to_string());
                alias_to_node_id
                    .entry(pfx.to_ascii_lowercase())
                    .or_insert_with(|| p.to_string());
            }
        }
    }

    let disabled_map = normalize_grouped_model_map(
        scopes_map.remove("disabledModels").unwrap_or_default(),
    );
    let blocks_map = normalize_grouped_model_map(
        scopes_map.remove("modelBlocks").unwrap_or_default(),
    );
    let pricing_map: Map<String, Value> = scopes_map
        .remove("pricing")
        .unwrap_or_default()
        .into_iter()
        .collect();
    let custom_rows = scopes_map.remove("customModels").unwrap_or_default();
    let synced_rows = scopes_map.remove("syncedModels").unwrap_or_default();
    let alias_rows = scopes_map.remove("modelAliases").unwrap_or_default();

    let selected: HashSet<&str> = settings
        .selected_providers
        .iter()
        .map(|s| s.as_str())
        .collect();

    let is_eligible_provider = |pid: &str, alias: &str| -> bool {
        connected_ids.contains(pid)
            || connected_ids.contains(alias)
            || state
                .registry
                .get(pid)
                .map(|m| m.no_auth)
                .unwrap_or(false)
    };

    let in_scope = |pid: &str, alias: &str| -> bool {
        settings.scope != "selected" || selected.contains(pid) || selected.contains(alias)
    };

    let mut out: BTreeMap<String, BatchEntry> = BTreeMap::new();

    let mut consider = |pid: &str,
                        model_id: &str,
                        explicit_free: bool,
                        meta: Option<&Value>,
                        explicit_kind: Option<&str>| {
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return;
        }
        let alias = resolve_provider_alias(&state.registry, &node_aliases, pid);
        if !is_eligible_provider(pid, &alias) {
            return;
        }
        if !in_scope(pid, &alias) {
            return;
        }
        let full_model = format!("{alias}/{model_id}");
        if out.contains_key(&full_model) {
            return;
        }
        if map_contains_model(&blocks_map, pid, &alias, model_id) {
            return;
        }
        if !settings.test_disabled && map_contains_model(&disabled_map, pid, &alias, model_id) {
            return;
        }

        let service_kinds: Vec<String> = state
            .registry
            .get(pid)
            .map(|m| m.service_kinds.clone())
            .unwrap_or_default();
        let kind = if let Some(ek) = explicit_kind.and_then(normalize_category_token) {
            ek
        } else {
            classify_entry_kind(meta, model_id, &service_kinds)
        };
        if !matches!(
            kind,
            "llm" | "image" | "tts" | "stt" | "embedding" | "video" | "search"
        ) {
            return;
        }

        let meta_free = explicit_free
            || meta
                .and_then(|m| m.get("isFree"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        let is_free = is_free_model(&pricing_map, &alias, pid, model_id, meta_free);
        if settings.only_free && !is_free {
            return;
        }
        if kind != "llm" && settings.free_only_media && !is_free {
            return;
        }

        out.insert(
            full_model.clone(),
            BatchEntry {
                model: full_model,
                kind: kind.to_string(),
            },
        );
    };

    // 1. Built-in static provider models
    for pid in state.registry.providers.keys() {
        let alias = resolve_provider_alias(&state.registry, &node_aliases, pid);
        if !is_eligible_provider(pid, &alias) {
            continue;
        }
        for model in state.registry.static_models_for(pid, &alias) {
            consider(
                pid,
                &model.id,
                model.is_free,
                None,
                model.kind_type.as_deref(),
            );
        }
    }

    // Helper resolving storage/provider alias to canonical provider_id (static or custom node id).
    let resolve_pid = |raw_alias: &str| -> String {
        if let Some(nid) = alias_to_node_id
            .get(raw_alias)
            .or_else(|| alias_to_node_id.get(&raw_alias.to_ascii_lowercase()))
        {
            return nid.clone();
        }
        state.registry.normalize_id(raw_alias)
    };

    // 2. Custom models
    for (k, v) in custom_rows {
        let Some(entry) = normalize_custom_entry(&k, v) else {
            continue;
        };
        let Some(mid) = entry.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let p_alias = entry
            .get("providerAlias")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let pid = resolve_pid(p_alias);
        consider(&pid, mid, false, Some(&entry), None);
    }

    // 3. Synced models (supports all Rust and legacy Node KV layouts, NO truncation)
    for (kv_key, kv_val) in synced_rows {
        let mut handle_item = |item: &Value, fallback_alias: &str| {
            if item.get("stale").and_then(|v| v.as_bool()) == Some(true) {
                return;
            }
            let Some(entry) = normalize_synced_entry(item, fallback_alias) else {
                return;
            };
            let Some(mid) = entry.get("id").and_then(|v| v.as_str()) else {
                return;
            };
            let storage_alias = entry
                .get("storageAlias")
                .or_else(|| entry.get("providerAlias"))
                .and_then(|v| v.as_str())
                .unwrap_or(fallback_alias);
            let pid = resolve_pid(storage_alias);
            consider(&pid, mid, false, Some(&entry), None);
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

    // 4. User model aliases
    for (_alias_name, val) in alias_rows {
        let Some(full) = val.as_str() else {
            continue;
        };
        let Some((alias, id)) = full.split_once('/') else {
            continue;
        };
        let pid = resolve_pid(alias);
        consider(&pid, id, false, None, None);
    }

    Ok(out.into_values().collect())
}

fn disabled_key_set(map: &Map<String, Value>) -> HashSet<String> {
    let mut set = HashSet::new();
    for (prov, val) in map {
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(id) = item.as_str() {
                    set.insert(format!("{prov}/{id}"));
                }
            }
        }
    }
    set
}

fn snapshot_connection_revisions(
    registry: &ProviderRegistry,
    connections: &[Value],
) -> HashMap<String, Vec<(String, String)>> {
    let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for c in connections {
        if c.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
            continue;
        }
        let pid = c.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim();
        if pid.is_empty() {
            continue;
        }
        let cid = c.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let updated = c.get("updatedAt").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let norm = registry.normalize_id(pid);
        map.entry(norm).or_default().push((cid, updated));
    }
    for list in map.values_mut() {
        list.sort();
    }
    map
}

async fn apply_auto_test_outcome(
    state: &AppState,
    ctx: &AutoFinishContext,
    report: &Value,
    job_id: &str,
    final_status: &JobStatus,
    snapshot: &Value,
) {
    let disabled_rows = state.db.kv_get_all("disabledModels").await.unwrap_or_default();
    let disabled_after = normalize_grouped_model_map(disabled_rows);
    let before_set = disabled_key_set(&ctx.disabled_before);
    let after_set = disabled_key_set(&disabled_after);

    let current_conns = state.db.list_connections().await.unwrap_or_default();
    let current_revs = snapshot_connection_revisions(&state.registry, &current_conns);

    let results: Vec<BatchResultRecord> = snapshot
        .get("results")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    // Per-provider circuit breaker: 0 passed & >=1 fatal config/auth/billing/network error.
    let mut prov_stats: HashMap<String, (usize, usize)> = HashMap::new();
    for r in &results {
        let Some(alias) = r
            .provider_alias
            .clone()
            .or_else(|| provider_alias_of(&r.model_id))
        else {
            continue;
        };
        let st = prov_stats.entry(alias).or_insert((0, 0));
        if r.status == "passed" {
            st.0 += 1;
        }
        if matches!(
            r.error_code.as_deref(),
            Some("auth" | "billing" | "network")
        ) {
            st.1 += 1;
        }
    }
    let circuit_broken: BTreeSet<String> = prov_stats
        .into_iter()
        .filter(|(_, (passed, fatal))| *passed == 0 && *fatal > 0)
        .map(|(a, _)| a)
        .collect();

    let cancelled = *final_status == JobStatus::Cancelled;
    let latest_settings = load_auto_test_settings(state).await;
    let mut streaks = latest_settings.failure_streaks.clone();
    let mut to_disable: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut disable_details: Vec<(String, Value)> = Vec::new();
    let mut to_enable: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut stale_skipped_providers: BTreeSet<String> = BTreeSet::new();
    let mut run_keys = HashSet::new();
    let now_iso = Utc::now().to_rfc3339();

    for r in &results {
        let Some((alias, id)) = r.model_id.split_once('/') else {
            continue;
        };
        let provider_id = state.registry.normalize_id(alias);
        let streak_key = format!("{}::{}", r.model_id, r.kind);
        run_keys.insert(streak_key.clone());

        if r.status == "passed" {
            streaks.remove(&streak_key);
            if !cancelled && ctx.settings.test_disabled {
                let key_a = format!("{alias}/{id}");
                let key_p = format!("{provider_id}/{id}");
                let still_disabled = after_set.contains(&key_a) || after_set.contains(&key_p);
                let was_disabled = before_set.contains(&key_a) || before_set.contains(&key_p);
                if still_disabled && was_disabled {
                    to_enable
                        .entry(alias.to_string())
                        .or_default()
                        .insert(id.to_string());
                    if provider_id != alias {
                        to_enable
                            .entry(provider_id)
                            .or_default()
                            .insert(id.to_string());
                    }
                }
            }
            continue;
        }

        let err_code = r.error_code.as_deref().unwrap_or("unknown");
        let never_disable_status = matches!(
            r.status.as_str(),
            "timeout" | "not_configured" | "not_applicable" | "cancelled" | "skipped"
        );
        if never_disable_status
            || r.inconclusive
            || is_inconclusive_code(err_code)
            || circuit_broken.contains(alias)
            || !ctx.settings.disable_failed
            || cancelled
        {
            // Inconclusive / transient errors break failure streaks instead of disabling.
            streaks.remove(&streak_key);
            continue;
        }

        // Guard against stale results when active provider connections changed mid-run.
        let before_rev = ctx.provider_conn_revisions.get(&provider_id);
        let after_rev = current_revs.get(&provider_id);
        if before_rev != after_rev {
            stale_skipped_providers.insert(alias.to_string());
            continue;
        }

        let next = streaks.get(&streak_key).copied().unwrap_or(0) + 1;
        streaks.insert(streak_key, next.min(1000));
        if next < ctx.settings.disable_after_failures {
            continue;
        }
        let key_a = format!("{alias}/{id}");
        let key_p = format!("{provider_id}/{id}");
        if after_set.contains(&key_a) || after_set.contains(&key_p) {
            continue;
        }
        to_disable
            .entry(alias.to_string())
            .or_default()
            .insert(id.to_string());
        disable_details.push((
            key_a,
            json!({
                "reason": format!("Auto-disabled after confirmed {} failure", err_code),
                "errorCode": err_code,
                "errorMessage": r.error_message,
                "disabledAt": now_iso,
                "source": "auto_test",
                "connectionId": r.connection_id,
                "connectionName": r.connection_name,
            }),
        ));
    }

    let mut disabled_count = 0usize;
    let mut re_enabled_count = 0usize;
    let mut mutated_catalog = false;

    for (prov, ids) in to_disable {
        let list: Vec<String> = ids.into_iter().collect();
        if list.is_empty() {
            continue;
        }
        disabled_count += list.len();
        if mutate_grouped_scope(state, "disabledModels", &prov, list, "disable")
            .await
            .is_ok()
        {
            mutated_catalog = true;
        }
    }
    if !disable_details.is_empty() {
        let _ = state
            .db
            .kv_set_many("disabledModelDetails", &disable_details)
            .await;
    }
    for (prov, ids) in to_enable {
        let list: Vec<String> = ids.into_iter().collect();
        if list.is_empty() {
            continue;
        }
        re_enabled_count += list.len();
        for mid in &list {
            let _ = state
                .db
                .kv_delete("disabledModelDetails", &format!("{prov}/{mid}"))
                .await;
        }
        if mutate_grouped_scope(state, "disabledModels", &prov, list, "enable")
            .await
            .is_ok()
        {
            mutated_catalog = true;
        }
    }

    if mutated_catalog {
        state
            .invalidate_domains(&["models", "v1_models", "availability"])
            .await;
    }

    streaks.retain(|k, _| run_keys.contains(k));

    let last_run = json!({
        "startedAt": ctx.started_at_iso,
        "finishedAt": Utc::now().to_rfc3339(),
        "trigger": ctx.trigger,
        "jobId": job_id,
        "status": if cancelled { "cancelled" } else { "completed" },
        "total": report.get("total").and_then(|v| v.as_u64()).unwrap_or(0),
        "passed": report.get("workingCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "failed": report.get("failedCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "confirmedFailed": report.get("confirmedFailedCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "inconclusive": report.get("inconclusiveCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "timeout": report.get("timeoutCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "notConfigured": report.get("notConfiguredCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "notApplicable": report.get("notApplicableCount").and_then(|v| v.as_u64()).unwrap_or(0),
        "disabled": disabled_count,
        "reEnabled": re_enabled_count,
        "circuitBrokenProviders": circuit_broken.into_iter().collect::<Vec<_>>(),
        "staleSkippedProviders": stale_skipped_providers.into_iter().collect::<Vec<_>>(),
    });

    let mut next_settings = latest_settings;
    next_settings.failure_streaks = streaks;
    next_settings.last_run = Some(last_run);
    if next_settings.enabled {
        next_settings.next_run_at = compute_next_run_at(
            &next_settings.run_at,
            next_settings.timezone.as_deref(),
            Utc::now(),
        );
    }
    save_auto_test_settings(state, &next_settings).await;
}

pub async fn run_auto_test(state: &AppState, trigger: &str) -> Result<Value, (StatusCode, Value)> {
    let mut settings = load_auto_test_settings(state).await;
    if trigger == "schedule" && !settings.enabled {
        return Err((
            StatusCode::OK,
            json!({ "started": false, "reason": "Auto test is disabled" }),
        ));
    }
    if state.batch_manager.auto_job_id.read().await.is_some() {
        return Err((
            StatusCode::CONFLICT,
            json!({ "started": false, "reason": "An auto-test run is already active" }),
        ));
    }
    if state.batch_manager.active_job(state).await.is_some() {
        return Err((
            StatusCode::CONFLICT,
            json!({ "started": false, "reason": "A model test batch is already active" }),
        ));
    }

    let entries = collect_auto_test_models(state, &settings)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "started": false, "error": e })))?;

    if entries.is_empty() {
        let now_iso = Utc::now().to_rfc3339();
        settings.last_run = Some(json!({
            "startedAt": now_iso,
            "finishedAt": now_iso,
            "trigger": trigger,
            "status": "empty",
            "total": 0,
        }));
        if settings.enabled {
            settings.next_run_at = compute_next_run_at(
                &settings.run_at,
                settings.timezone.as_deref(),
                Utc::now(),
            );
        }
        save_auto_test_settings(state, &settings).await;
        return Err((
            StatusCode::OK,
            json!({
                "started": false,
                "reason": "No testable models matched the auto-test settings",
                "settings": public_auto_test_settings(&settings),
            }),
        ));
    }

    let disabled_before = normalize_grouped_model_map(
        state.db.kv_get_all("disabledModels").await.unwrap_or_default(),
    );
    let conns_before = state.db.list_connections().await.unwrap_or_default();
    let provider_conn_revisions = snapshot_connection_revisions(&state.registry, &conns_before);
    let started_at_iso = Utc::now().to_rfc3339();
    let total = entries.len();
    let next_run_at = if settings.enabled {
        compute_next_run_at(&settings.run_at, settings.timezone.as_deref(), Utc::now())
    } else {
        None
    };

    settings.last_run = Some(json!({
        "startedAt": started_at_iso,
        "trigger": trigger,
        "status": "running",
        "total": total,
    }));
    if let Some(ref nr) = next_run_at {
        settings.next_run_at = Some(nr.clone());
    }
    save_auto_test_settings(state, &settings).await;

    let ctx = AutoFinishContext {
        settings: settings.clone(),
        disabled_before,
        provider_conn_revisions,
        started_at_iso: started_at_iso.clone(),
        trigger: trigger.to_string(),
    };

    match state
        .batch_manager
        .create_job(
            state,
            entries,
            Some(settings.concurrency),
            None,
            "auto",
            Some(ctx),
        )
        .await
    {
        Ok(job) => {
            let snap = {
                let inner = job.inner.lock().await;
                if inner.finished_at_ms.is_none() {
                    *state.batch_manager.auto_job_id.write().await = Some(job.id.clone());
                }
                snapshot_locked(&job, &inner, false)
            };
            Ok(json!({
                "started": true,
                "jobId": job.id,
                "total": total,
                "nextRunAt": next_run_at,
                "activeJob": snap,
                "settings": public_auto_test_settings(&settings),
            }))
        }
        Err((code, msg)) => {
            *state.batch_manager.auto_job_id.write().await = None;
            settings.last_run = Some(json!({
                "startedAt": started_at_iso,
                "finishedAt": Utc::now().to_rfc3339(),
                "trigger": trigger,
                "status": "failed",
                "error": msg,
            }));
            save_auto_test_settings(state, &settings).await;
            Err((
                code,
                json!({
                    "started": false,
                    "reason": msg,
                    "error": msg,
                    "settings": public_auto_test_settings(&settings),
                }),
            ))
        }
    }
}

pub async fn cancel_auto_test_run(state: &AppState) -> bool {
    let auto_id_opt = state.batch_manager.auto_job_id.read().await.clone();
    let Some(auto_id) = auto_id_opt else {
        return false;
    };
    let Some(active) = state.batch_manager.active_job(state).await else {
        *state.batch_manager.auto_job_id.write().await = None;
        return false;
    };
    if active.id != auto_id {
        *state.batch_manager.auto_job_id.write().await = None;
        return false;
    }
    state.batch_manager.cancel_job(state, &auto_id).await.is_some()
}

pub fn spawn_auto_test_scheduler(state: AppState) {
    tokio::spawn(async move {
        // Always restore any in-flight manual/auto job from durable DB checkpoint on boot.
        state.batch_manager.restore_active_job(&state).await;

        if state.config.node_fallback_url.is_some() {
            tracing::info!(
                "autoTest scheduler deferred to Node backend (hybrid NODE_FALLBACK_URL active)"
            );
            return;
        }

        let mut interval = tokio::time::interval(Duration::from_secs(SCHEDULER_TICK_SECS));
        loop {
            interval.tick().await;
            let Ok(_guard) = state.batch_manager.auto_tick_lock.try_lock() else {
                continue;
            };

            state.batch_manager.sweep_expired_jobs().await;
            if let Some(active) = state.batch_manager.active_job(&state).await {
                let is_auto = state.batch_manager.auto_job_id.read().await.as_deref()
                    == Some(active.id.as_str());
                if is_auto {
                    let settings = load_auto_test_settings(&state).await;
                    let elapsed_ms = Utc::now().timestamp_millis() - active.started_at_ms;
                    if settings.max_run_minutes > 0
                        && elapsed_ms > settings.max_run_minutes * 60 * 1000
                    {
                        tracing::info!(job_id = %active.id, "autoTest exceeded maxRunMinutes, cancelling");
                        let _ = state.batch_manager.cancel_job(&state, &active.id).await;
                    }
                }
                continue;
            }

            {
                let mut auto_id = state.batch_manager.auto_job_id.write().await;
                if auto_id.is_some() {
                    *auto_id = None;
                }
            }

            let mut settings = load_auto_test_settings(&state).await;
            if !settings.enabled {
                continue;
            }
            let next_ms = settings
                .next_run_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis());
            let Some(due_ms) = next_ms else {
                settings.next_run_at = compute_next_run_at(
                    &settings.run_at,
                    settings.timezone.as_deref(),
                    Utc::now(),
                );
                save_auto_test_settings(&state, &settings).await;
                continue;
            };
            if Utc::now().timestamp_millis() < due_ms {
                continue;
            }
            let _ = run_auto_test(&state, "schedule").await;
        }
    });
}

// ── HTTP Handlers ──────────────────────────────────────────────

async fn auto_test_status_payload(state: &AppState) -> Value {
    let settings = load_auto_test_settings(state).await;
    let active_opt = state.batch_manager.active_job(state).await;
    let auto_id_opt = state.batch_manager.auto_job_id.read().await.clone();
    let active_snap = if let Some(ref job) = active_opt {
        if auto_id_opt.as_deref() == Some(job.id.as_str()) {
            let inner = job.inner.lock().await;
            Some(snapshot_locked(job, &inner, false))
        } else {
            None
        }
    } else {
        None
    };
    let last_report = load_last_report(state).await;
    json!({
        "settings": public_auto_test_settings(&settings),
        "enabled": settings.enabled,
        "activeJob": active_snap,
        "progress": active_snap,
        "failureStreakCount": settings.failure_streaks.len(),
        "lastModelTestReport": last_report,
    })
}

/// GET /api/models/auto-test
pub async fn get_auto_test(State(state): State<AppState>) -> Response {
    let payload = auto_test_status_payload(&state).await;
    no_store_json(StatusCode::OK, payload)
}

/// PATCH /api/models/auto-test
pub async fn patch_auto_test(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let current = load_auto_test_settings(&state).await;
    let mut merged_json = serde_json::to_value(&current).unwrap_or_else(|_| json!({}));
    if let (Some(dst), Some(src)) = (merged_json.as_object_mut(), body.as_object()) {
        for (k, v) in src {
            if k == "failureStreaks" {
                continue;
            }
            dst.insert(k.clone(), v.clone());
        }
    }
    let mut merged = sanitize_auto_test_settings(&merged_json);
    merged.failure_streaks = current.failure_streaks;

    let enabled_true = body.get("enabled").and_then(|v| v.as_bool()) == Some(true);
    let touched_schedule = body.get("runAt").is_some() || body.get("timezone").is_some();
    if !merged.enabled {
        merged.next_run_at = None;
    } else if enabled_true || touched_schedule || merged.next_run_at.is_none() {
        merged.next_run_at =
            compute_next_run_at(&merged.run_at, merged.timezone.as_deref(), Utc::now());
    }
    save_auto_test_settings(&state, &merged).await;

    let payload = auto_test_status_payload(&state).await;
    no_store_json(StatusCode::OK, payload)
}

/// POST /api/models/auto-test
pub async fn post_auto_test(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("run");
    if action == "cancel" {
        let cancelled = cancel_auto_test_run(&state).await;
        let mut payload = auto_test_status_payload(&state).await;
        payload["cancelled"] = Value::Bool(cancelled);
        return no_store_json(StatusCode::OK, payload);
    }
    if action != "run" {
        return no_store_json(StatusCode::BAD_REQUEST, json!({ "error": "Unknown action" }));
    }
    match run_auto_test(&state, "manual").await {
        Ok(payload) => no_store_json(StatusCode::ACCEPTED, payload),
        Err((status, payload)) => no_store_json(status, payload),
    }
}

/// GET /api/models/test-batch/active
pub async fn active_test_batch(State(state): State<AppState>) -> Response {
    let active_opt = state.batch_manager.active_job(&state).await;
    let active_snap = if let Some(job) = active_opt {
        let inner = job.inner.lock().await;
        Some(snapshot_locked(&job, &inner, false))
    } else {
        None
    };
    let last_report = load_last_report(&state).await;
    no_store_json(
        StatusCode::OK,
        json!({
            "activeJob": active_snap,
            "job": active_snap,
            "active": active_snap.is_some(),
            "lastModelTestReport": last_report,
        }),
    )
}

/// GET /api/models/test-batch
pub async fn get_test_batch(State(state): State<AppState>) -> Response {
    let active_opt = state.batch_manager.active_job(&state).await;
    let active_snap = if let Some(job) = active_opt {
        let inner = job.inner.lock().await;
        Some(snapshot_locked(&job, &inner, false))
    } else {
        None
    };
    let last_report = load_last_report(&state).await;
    no_store_json(
        StatusCode::OK,
        json!({
            "activeJob": active_snap,
            "lastReport": last_report,
            "lastModelTestReport": last_report,
        }),
    )
}

/// POST /api/models/test-batch
pub async fn post_test_batch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let raw_models = body
        .get("models")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let entries = normalize_models_input(&raw_models);
    if entries.is_empty() {
        return no_store_json(
            StatusCode::BAD_REQUEST,
            json!({ "error": "At least one model is required" }),
        );
    }
    if entries.len() > MAX_MODELS_PER_JOB {
        return no_store_json(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Too many models (max {MAX_MODELS_PER_JOB})") }),
        );
    }

    let concurrency = body
        .get("concurrency")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let timeout_ms = body.get("timeoutMs").and_then(|v| v.as_u64());

    match state
        .batch_manager
        .create_job(&state, entries, concurrency, timeout_ms, "manual", None)
        .await
    {
        Ok(job) => {
            let snap = {
                let inner = job.inner.lock().await;
                snapshot_locked(&job, &inner, false)
            };
            no_store_json(
                StatusCode::ACCEPTED,
                json!({
                    "jobId": job.id,
                    "job": snap,
                    "status": snap["status"],
                }),
            )
        }
        Err((status, msg)) => no_store_json(status, json!({ "error": msg })),
    }
}

/// DELETE /api/models/test-batch
pub async fn delete_test_batch(State(state): State<AppState>) -> Response {
    let Some(active) = state.batch_manager.active_job(&state).await else {
        return no_store_json(StatusCode::OK, json!({ "cancelled": false }));
    };
    let snap = state.batch_manager.cancel_job(&state, &active.id).await;
    no_store_json(
        StatusCode::OK,
        json!({ "cancelled": snap.is_some(), "job": snap }),
    )
}

/// GET /api/models/test-batch/{jobId}
pub async fn get_test_batch_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    let Some(job) = state.batch_manager.get_job(&state, &job_id).await else {
        return no_store_json(
            StatusCode::NOT_FOUND,
            json!({ "error": "Test job not found or expired" }),
        );
    };
    let inner = job.inner.lock().await;
    let snap = snapshot_locked(&job, &inner, false);
    no_store_json(StatusCode::OK, snap)
}

/// POST /api/models/test-batch/{jobId}/pause
pub async fn pause_test_batch_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    let Some(snap) = state.batch_manager.pause_job(&state, &job_id).await else {
        return no_store_json(
            StatusCode::NOT_FOUND,
            json!({ "error": "Test job not found or already finished" }),
        );
    };
    no_store_json(StatusCode::OK, snap)
}

/// POST /api/models/test-batch/{jobId}/resume
pub async fn resume_test_batch_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    let Some(snap) = state.batch_manager.resume_job(&state, &job_id).await else {
        return no_store_json(
            StatusCode::NOT_FOUND,
            json!({ "error": "Test job not found or already finished" }),
        );
    };
    no_store_json(StatusCode::OK, snap)
}

/// POST /api/models/test-batch/{jobId}/cancel
pub async fn cancel_test_batch_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    if let Some(snap) = state.batch_manager.cancel_job(&state, &job_id).await {
        return no_store_json(StatusCode::OK, snap);
    }
    if let Some(job) = state.batch_manager.get_job(&state, &job_id).await {
        let inner = job.inner.lock().await;
        if inner.status.is_terminal() {
            return no_store_json(StatusCode::OK, snapshot_locked(&job, &inner, false));
        }
    }
    no_store_json(
        StatusCode::NOT_FOUND,
        json!({ "error": "Test job not found or already finished" }),
    )
}

/// GET /api/models/test-batch/{jobId}/stream — SSE stream ("start", "update", "done").
pub async fn stream_test_batch_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    let Some(job) = state.batch_manager.get_job(&state, &job_id).await else {
        return no_store_json(
            StatusCode::NOT_FOUND,
            json!({ "error": "Test job not found or expired" }),
        );
    };

    // Subscribe BEFORE taking initial snapshot so no intermediate event is missed.
    let rx = job.emitter.subscribe();
    let (init_snap, already_terminal) = {
        let inner = job.inner.lock().await;
        (
            snapshot_locked(&job, &inner, false),
            inner.status.is_terminal(),
        )
    };

    let pending_terminal_done = if already_terminal {
        Some(init_snap.clone())
    } else {
        None
    };

    let events = stream::unfold(
        (Some(init_snap), pending_terminal_done, false, rx),
        |(init, term_done, done_sent, mut rx)| async move {
            if done_sent {
                return None;
            }
            if let Some(snap) = init {
                let ev = Event::default().event("start").data(snap.to_string());
                return Some((Ok::<Event, Infallible>(ev), (None, term_done, false, rx)));
            }
            if let Some(snap) = term_done {
                let ev = Event::default().event("done").data(snap.to_string());
                return Some((Ok::<Event, Infallible>(ev), (None, None, true, rx)));
            }
            loop {
                match rx.recv().await {
                    Ok((ev_name, payload)) => {
                        let done_now = ev_name == "done";
                        let ev = Event::default().event(ev_name).data(payload.to_string());
                        return Some((
                            Ok::<Event, Infallible>(ev),
                            (None, None, done_now, rx),
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    let mut resp = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping"))
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}
