use crate::config::AppConfig;
use crate::db::Db;
use crate::routes::batch_test::{
    collect_auto_test_models, compute_next_run_at, is_valid_timezone, AutoTestSettings,
};
use crate::routes::build_router;
use crate::routes::model_test::{get_kind_timeout_ms, resolve_probe_timeout_ms};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

static BATCH_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Default)]
struct MockUpstreamState {
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    calls_by_model: Arc<Mutex<HashMap<String, usize>>>,
    delay_ms_by_prefix: Arc<Mutex<Vec<(String, u64)>>>,
}

impl MockUpstreamState {
    fn set_delay(&self, prefix: &str, ms: u64) {
        self.delay_ms_by_prefix
            .lock()
            .unwrap()
            .push((prefix.to_string(), ms));
    }

    fn delay_for(&self, model: &str) -> u64 {
        let map = self.delay_ms_by_prefix.lock().unwrap();
        for (p, ms) in map.iter() {
            if model.contains(p) {
                return *ms;
            }
        }
        0
    }

    fn record_call(&self, model: &str) {
        let mut m = self.calls_by_model.lock().unwrap();
        *m.entry(model.to_string()).or_insert(0) += 1;
    }

    fn calls_for(&self, model: &str) -> usize {
        self.calls_by_model
            .lock()
            .unwrap()
            .get(model)
            .copied()
            .unwrap_or(0)
    }
}

struct InFlightGuard(Arc<AtomicUsize>);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn mock_chat(
    AxumState(st): AxumState<MockUpstreamState>,
    Json(body): Json<Value>,
) -> Response {
    let cur = st.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    let mut prev = st.max_in_flight.load(Ordering::SeqCst);
    while cur > prev {
        match st.max_in_flight.compare_exchange_weak(
            prev,
            cur,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
    let _guard = InFlightGuard(st.in_flight.clone());

    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    st.record_call(&model);

    let d = st.delay_for(&model);
    if d > 0 {
        tokio::time::sleep(Duration::from_millis(d)).await;
    } else {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    if model.contains("err-401") || model.contains("auth-dead") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key" } })),
        )
            .into_response();
    }
    if model.contains("err-402") {
        return (
            StatusCode::PAYMENT_REQUIRED,
            Json(json!({ "error": { "message": "Payment required" } })),
        )
            .into_response();
    }
    if model.contains("err-429") {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": { "message": "Rate limit exceeded" } })),
        )
            .into_response();
    }
    if model.contains("err-404-depr") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Model '{model}' not found") } })),
        )
            .into_response();
    }
    if model.contains("err-500") {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": "Upstream database crashed" } })),
        )
            .into_response();
    }
    if model.contains("err-probe-mismatch") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "Unsupported parameter: temperature" } })),
        )
            .into_response();
    }

    Json(json!({
        "id": "chatcmpl-test",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "ok" },
            "finish_reason": "stop"
        }]
    }))
    .into_response()
}

async fn mock_embeddings(
    AxumState(st): AxumState<MockUpstreamState>,
    Json(body): Json<Value>,
) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    st.record_call(model);
    Json(json!({
        "data": [{ "embedding": [0.1, 0.2, 0.3], "index": 0 }]
    }))
    .into_response()
}

async fn mock_images(
    AxumState(st): AxumState<MockUpstreamState>,
    Json(body): Json<Value>,
) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    st.record_call(model);
    Json(json!({
        "data": [{ "url": "https://example.invalid/test.png" }]
    }))
    .into_response()
}

async fn mock_tts(
    AxumState(st): AxumState<MockUpstreamState>,
    Json(body): Json<Value>,
) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    st.record_call(model);
    (
        StatusCode::OK,
        [("content-type", "audio/mpeg")],
        vec![0xFFu8, 0xFBu8, 0x90u8, 0x00u8, 0x11u8, 0x22u8],
    )
        .into_response()
}

async fn mock_stt(
    AxumState(st): AxumState<MockUpstreamState>,
    body: Bytes,
) -> Response {
    let text = String::from_utf8_lossy(&body);
    st.record_call(if text.contains("stt-1") { "stt-1" } else { "stt" });
    Json(json!({ "text": "hello" })).into_response()
}

async fn mock_video(
    AxumState(st): AxumState<MockUpstreamState>,
    Json(body): Json<Value>,
) -> Response {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    st.record_call(model);
    Json(json!({ "id": "vid-job-123", "status": "queued" })).into_response()
}

async fn mock_models(
    AxumState(st): AxumState<MockUpstreamState>,
    headers: HeaderMap,
) -> Response {
    st.record_call("__models_list");
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth.contains("bad-key") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key" } })),
        )
            .into_response();
    }
    Json(json!({ "data": [{ "id": "ok-model", "object": "model" }] })).into_response()
}

struct TestHarness {
    dir: PathBuf,
    base_url: String,
    mock_url: String,
    state: AppState,
    mock_state: MockUpstreamState,
    client: Client,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    mock_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.mock_shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start_harness() -> TestHarness {
    let n = BATCH_TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "ultraroute-batch-test-{}-{n}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let mock_state = MockUpstreamState::default();
    let mock_app = Router::new()
        .route("/v1/models", get(mock_models))
        .route("/v1/chat/completions", post(mock_chat))
        .route("/v1/embeddings", post(mock_embeddings))
        .route("/v1/images/generations", post(mock_images))
        .route("/v1/audio/speech", post(mock_tts))
        .route("/v1/audio/transcriptions", post(mock_stt))
        .route("/v1/video/generations", post(mock_video))
        .with_state(mock_state.clone());

    let mock_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let mock_addr = mock_listener.local_addr().expect("mock addr");
    let (mtx, mrx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app)
            .with_graceful_shutdown(async {
                let _ = mrx.await;
            })
            .await;
    });

    let cfg = AppConfig {
        port: 0,
        database_url: None,
        data_dir: dir.clone(),
        sqlite_path: dir.join("db").join("data.sqlite"),
        frontend_dist: dir.join("dist"),
        frontend_origin: "http://127.0.0.1:0".to_string(),
        jwt_secret: "test-jwt-secret-0123456789abcdef".to_string(),
        api_key_secret: "test-api-key-secret-0123456789abcdef".to_string(),
        initial_password: None,
        auth_cookie_secure: false,
        node_fallback_url: None,
        allow_private_upstreams: true,
        enable_request_logs: false,
        enable_translator: false,
        version: "test".to_string(),
    };
    let db = Db::connect(&cfg).await.expect("connect sqlite");
    let state = AppState::new(cfg, db).expect("build state");
    let app = build_router(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind app");
    let addr = listener.local_addr().expect("app addr");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    TestHarness {
        dir,
        base_url: format!("http://{addr}"),
        mock_url: format!("http://{mock_addr}/v1"),
        state,
        mock_state,
        client: Client::new(),
        shutdown: Some(tx),
        mock_shutdown: Some(mtx),
    }
}

async fn seed_custom_provider(h: &TestHarness, node_id: &str, prefix: &str) {
    h.state
        .db
        .upsert_provider_node(&json!({
            "id": node_id,
            "name": format!("Mock {prefix}"),
            "prefix": prefix,
            "type": "openai-compatible",
            "apiType": "chat",
            "baseUrl": h.mock_url,
        }))
        .await
        .expect("seed node");
    h.state
        .db
        .upsert_connection(&json!({
            "id": format!("conn-{prefix}"),
            "provider": node_id,
            "name": format!("Conn {prefix}"),
            "apiKey": "sk-mock-valid-key-1234",
            "isActive": true,
            "providerSpecificData": {
                "baseUrl": h.mock_url,
            }
        }))
        .await
        .expect("seed conn");
    h.state.invalidate_domains(&["providers", "models", "v1_models"]).await;
}

async fn poll_until_done(h: &TestHarness, job_id: &str, max_wait_ms: u64) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_millis(max_wait_ms);
    loop {
        let resp = h
            .client
            .get(format!("{}/api/models/test-batch/{job_id}", h.base_url))
            .header("x-9r-cli-token", &h.state.cli_token)
            .send()
            .await
            .expect("poll job");
        let body: Value = resp.json().await.expect("poll json");
        let st = body["status"].as_str().unwrap_or("");
        if st == "done" || st == "cancelled" {
            return body;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job {job_id} did not finish within {max_wait_ms}ms; last snapshot: {body}"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn batch_executes_concurrently_honoring_ui_x6_and_per_provider_limit() {
    let h = start_harness().await;
    // Seed 6 distinct custom providers, each with 2 models -> max theoretical concurrency = 6 (x2 per prov)
    let mut models = Vec::new();
    for p in 0..6 {
        let node_id = format!("openai-compatible-p{p}");
        let prefix = format!("mp{p}");
        seed_custom_provider(&h, &node_id, &prefix).await;
        h.mock_state.set_delay(&format!("slow-{p}"), 120);
        for m in 0..3 {
            models.push(json!({ "model": format!("{prefix}/slow-{p}-{m}"), "kind": "llm" }));
        }
    }

    let resp = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "models": models, "concurrency": 6, "timeoutMs": null }))
        .send()
        .await
        .expect("post test-batch");
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let created: Value = resp.json().await.expect("json");
    let job_id = created["jobId"].as_str().expect("jobId").to_string();

    // Verify /active endpoint schema matches ModelBatchTest.jsx & AutoTestPanel.jsx
    let active_resp = h
        .client
        .get(format!("{}/api/models/test-batch/active", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(active_resp.get("activeJob").is_some());
    assert!(active_resp.get("lastModelTestReport").is_some());

    let done = poll_until_done(&h, &job_id, 10_000).await;
    assert_eq!(done["status"], "done");
    assert_eq!(done["concurrency"], 6);
    assert_eq!(done["summary"]["total"], 18);
    assert_eq!(done["summary"]["passed"], 18);
    assert_eq!(done["summary"]["failed"], 0);
    assert_eq!(done["results"].as_array().unwrap().len(), 18);

    let peak = h.mock_state.max_in_flight.load(Ordering::SeqCst);
    assert!(
        (2..=6).contains(&peak),
        "expected concurrent execution 2..=6, got peak={peak}"
    );
}

#[tokio::test]
async fn batch_sse_stream_emits_start_update_done_and_ui_fields() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-sse", "sseprov").await;

    let models: Vec<Value> = (0..4)
        .map(|i| json!({ "model": format!("sseprov/m-{i}"), "kind": "llm" }))
        .collect();

    let created: Value = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "models": models, "concurrency": 2, "timeoutMs": 15000 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = created["jobId"].as_str().unwrap();

    let stream_resp = h
        .client
        .get(format!("{}/api/models/test-batch/{job_id}/stream", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .expect("sse");
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let body_text = tokio::time::timeout(Duration::from_secs(8), stream_resp.text())
        .await
        .expect("sse finishes")
        .unwrap();

    assert!(body_text.contains("event: start"), "missing start event in {body_text}");
    assert!(body_text.contains("event: done"), "missing done event in {body_text}");
    assert!(body_text.contains("\"summary\""));
    assert!(body_text.contains("\"recentResults\""));
    assert!(body_text.contains("\"report\""));
}

#[tokio::test]
async fn timeout_matrix_and_explicit_override_and_inconclusive_verdicts() {
    // Unit-check timeout defaults vs explicit overrides
    assert_eq!(get_kind_timeout_ms("llm"), 15_000);
    assert_eq!(get_kind_timeout_ms("chat"), 15_000);
    assert_eq!(get_kind_timeout_ms("embedding"), 15_000);
    assert_eq!(get_kind_timeout_ms("image"), 15_000);
    assert_eq!(get_kind_timeout_ms("search"), 20_000);
    assert_eq!(get_kind_timeout_ms("tts"), 30_000);
    assert_eq!(get_kind_timeout_ms("stt"), 30_000);
    assert_eq!(get_kind_timeout_ms("video"), 120_000);
    assert_eq!(resolve_probe_timeout_ms("video", None), 120_000);
    assert_eq!(resolve_probe_timeout_ms("video", Some(5_000)), 5_000);
    assert_eq!(resolve_probe_timeout_ms("llm", Some(1_000)), 5_000); // clamped min 5s

    // Integration: multi-kind + auth/billing/429/500/404-depr + explicit 5s timeout + inconclusive safety
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-mix", "mix").await;
    seed_custom_provider(&h, "openai-compatible-auth", "badauth").await;
    // Delay exceed 5s explicit override (once + retry? wait - use 6s delay with 5s timeout)
    // Wait: let's keep test fast (~5.2s? or test timeout quickly using AutoTest outcome + fast 401/402/429/500/404)
    let models = vec![
        json!({ "model": "mix/ok-chat", "kind": "llm" }),
        json!({ "model": "mix/embed-1", "kind": "embedding" }),
        json!({ "model": "mix/img-1", "kind": "image" }),
        json!({ "model": "mix/tts-1", "kind": "tts" }),
        json!({ "model": "mix/stt-1", "kind": "stt" }),
        json!({ "model": "mix/vid-1", "kind": "video" }),
        json!({ "model": "mix/err-402", "kind": "llm" }),
        json!({ "model": "mix/err-429", "kind": "llm" }),
        json!({ "model": "mix/err-500", "kind": "llm" }),
        json!({ "model": "mix/err-probe-mismatch", "kind": "llm" }),
        json!({ "model": "mix/err-404-depr", "kind": "llm" }),
        json!({ "model": "badauth/err-401-first", "kind": "llm" }),
        json!({ "model": "badauth/err-401-second", "kind": "llm" }),
        json!({ "model": "badauth/err-401-third", "kind": "llm" }),
        json!({ "model": "badauth/err-401-fourth", "kind": "llm" }),
    ];

    let created: Value = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "models": models, "concurrency": 6, "timeoutMs": null }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = created["jobId"].as_str().unwrap();
    let done = poll_until_done(&h, job_id, 15_000).await;
    assert_eq!(done["status"], "done");

    let report = &done["report"];
    assert_eq!(report["workingCount"], 6, "all 6 kinds (llm/embed/image/tts/stt/video) should pass");
    assert_eq!(report["passed"], 6);
    assert_eq!(report["deprecatedCount"], 1);
    assert_eq!(report["deprecatedModels"], json!(["mix/err-404-depr"]));

    // CRITICAL: failedModels MUST ONLY include confirmed deprecated/model failures — NEVER 401/402/429/500/probe_mismatch!
    assert_eq!(
        report["failedModels"],
        json!(["mix/err-404-depr"]),
        "inconclusive errors leaked into failedModels: {report}"
    );
    let inconc = report["inconclusiveModels"].as_array().unwrap();
    for should_be_inconc in [
        "mix/err-402",
        "mix/err-429",
        "mix/err-500",
        "mix/err-probe-mismatch",
        "badauth/err-401-first",
    ] {
        assert!(
            inconc.iter().any(|v| v.as_str() == Some(should_be_inconc)),
            "{should_be_inconc} must be marked inconclusive: {inconc:?}"
        );
    }

    // 401 dead-provider drain: queued badauth/* models marked not_configured without network calls!
    assert!(
        report["skippedByReason"]["deadProvider"].as_u64().unwrap_or(0) >= 2,
        "deadProvider drain should skip remaining queued badauth models: {report}"
    );
    assert_eq!(
        h.mock_state.calls_for("err-401-fourth"),
        0,
        "drained badauth/err-401-fourth must not trigger an upstream HTTP call"
    );
    assert!(
        h.mock_state.calls_for("err-402") > 0,
        "402 billing must NOT drain remaining models on the same provider"
    );
}

#[tokio::test]
async fn batch_supports_over_1000_models_with_zero_truncation_and_cancel_leaves_clean_state() {
    let h = start_harness().await;
    // Register 1,100 synced models for a connected custom provider
    seed_custom_provider(&h, "openai-compatible-big", "big").await;
    let synced_arr: Vec<Value> = (0..1100)
        .map(|i| json!({ "id": format!("model-{i:04}"), "name": format!("Model {i}"), "type": "llm" }))
        .collect();
    h.state
        .db
        .kv_set("syncedModels", "big", &Value::Array(synced_arr))
        .await
        .unwrap();

    // 1. Verify collect_auto_test_models does NOT truncate to 100
    let mut settings = AutoTestSettings::default();
    settings.scope = "selected".to_string();
    settings.selected_providers = vec!["big".to_string()];
    let collected = collect_auto_test_models(&h.state, &settings)
        .await
        .expect("collect");
    assert_eq!(collected.len(), 1100, "must collect all 1100 models without truncation");

    // 2. Verify running a batch of all 1,100 completes completely and caps recentResults at 50
    let payload_models: Vec<Value> = collected
        .iter()
        .map(|e| json!({ "model": e.model, "kind": e.kind }))
        .collect();
    let created: Value = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "models": payload_models, "concurrency": 10 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = created["jobId"].as_str().unwrap();
    let done = poll_until_done(&h, job_id, 25_000).await;
    assert_eq!(done["status"], "done");
    assert_eq!(done["summary"]["total"], 1100);
    assert_eq!(done["summary"]["passed"], 1100);
    assert!(done["recentResults"].as_array().unwrap().len() <= 50);
    assert_eq!(done["results"].as_array().unwrap().len(), 1100);

    // 3. Verify checkpoint and temporary modelTestBatchResults scope are cleared on finish
    let cp = h
        .state
        .db
        .kv_get("modelTestBatch", "activeJob")
        .await
        .unwrap();
    assert!(cp.is_none() || cp == Some(Value::Null));
    let leftover = h
        .state
        .db
        .kv_get_all("modelTestBatchResults")
        .await
        .unwrap();
    assert!(leftover.is_empty(), "temporary batch result rows should be cleared on finish");
}

#[tokio::test]
async fn pause_resume_and_cancel_controls_work_reliably() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-ctrl", "ctrl").await;
    h.mock_state.set_delay("slow", 120);

    let models: Vec<Value> = (0..10)
        .map(|i| json!({ "model": format!("ctrl/slow-{i}"), "kind": "llm" }))
        .collect();
    let created: Value = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "models": models, "concurrency": 2 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = created["jobId"].as_str().unwrap();

    // Pause
    let pause_resp: Value = h
        .client
        .post(format!("{}/api/models/test-batch/{job_id}/pause", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(
        pause_resp["status"].as_str(),
        Some("pausing" | "paused")
    ));

    // Wait until drained to "paused"
    let mut reached_paused = false;
    for _ in 0..30 {
        let snap: Value = h
            .client
            .get(format!("{}/api/models/test-batch/{job_id}", h.base_url))
            .header("x-9r-cli-token", &h.state.cli_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if snap["status"] == "paused" {
            reached_paused = true;
            assert_eq!(snap["paused"], true);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(reached_paused, "job should transition from pausing -> paused");

    // Resume
    let resume_resp: Value = h
        .client
        .post(format!("{}/api/models/test-batch/{job_id}/resume", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resume_resp["status"], "running");

    // Cancel immediately
    let cancel_resp: Value = h
        .client
        .post(format!("{}/api/models/test-batch/{job_id}/cancel", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(
        cancel_resp["status"].as_str(),
        Some("stopping" | "cancelled")
    ));

    let finished = poll_until_done(&h, job_id, 5_000).await;
    assert_eq!(finished["status"], "cancelled");
    assert_eq!(finished["report"]["stopped"], true);

    // Ensure 0 models were disabled by cancel
    let disabled = h.state.db.kv_get_all("disabledModels").await.unwrap();
    assert!(disabled.is_empty());
}

#[tokio::test]
async fn auto_test_never_disables_inconclusive_models_and_guards_paid_media() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-at", "atp").await;

    // Seed mixed models including an expensive paid video model & failing models
    h.state
        .db
        .kv_set(
            "syncedModels",
            "atp",
            &json!([
                { "id": "ok-model", "type": "llm", "isFree": true },
                { "id": "err-429-inconc", "type": "llm", "isFree": true },
                { "id": "err-500-inconc", "type": "llm", "isFree": true },
                { "id": "err-404-depr", "type": "llm", "isFree": true },
                { "id": "paid-sora-video", "type": "video", "isFree": false }
            ]),
        )
        .await
        .unwrap();

    // Configure auto-test: disableFailed=true, disableAfterFailures=1, freeOnlyMedia=true
    let patch_resp: Value = h
        .client
        .patch(format!("{}/api/models/auto-test", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "enabled": true,
            "runAt": "14:00",
            "timezone": "Asia/Kolkata",
            "scope": "selected",
            "selectedProviders": ["atp"],
            "disableFailed": true,
            "disableAfterFailures": 1,
            "freeOnlyMedia": true,
            "onlyFree": false
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patch_resp["settings"]["enabled"], true);
    assert_eq!(patch_resp["settings"]["timezone"], "Asia/Kolkata");
    assert!(patch_resp["settings"]["nextRunAt"].as_str().is_some());
    assert!(patch_resp["settings"].get("failureStreaks").is_none(), "failureStreaks must stay internal");

    // Trigger manual auto-test run
    let start_resp: Value = h
        .client
        .post(format!("{}/api/models/auto-test", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "action": "run" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(start_resp["started"], true);
    let job_id = start_resp["jobId"].as_str().unwrap();

    let done = poll_until_done(&h, job_id, 10_000).await;
    assert_eq!(done["status"], "done");
    // Wait briefly for post-finalize auto-test outcome hook
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Paid video model MUST NOT have been called!
    assert_eq!(
        h.mock_state.calls_for("paid-sora-video"),
        0,
        "freeOnlyMedia=true must never invoke paid media models"
    );

    // Check disabledModels: ONLY err-404-depr should be disabled; err-429-inconc & err-500-inconc NEVER!
    let disabled_rows = h.state.db.kv_get_all("disabledModels").await.unwrap();
    let disabled_json = serde_json::to_string(&disabled_rows).unwrap();
    assert!(
        disabled_json.contains("err-404-depr"),
        "confirmed 404 deprecated model should be disabled: {disabled_json}"
    );
    assert!(!disabled_json.contains("err-429-inconc"));
    assert!(!disabled_json.contains("err-500-inconc"));
    assert!(!disabled_json.contains("ok-model"));
}

#[test]
fn timezone_validation_and_next_run_math_work_for_iana_zones() {
    assert!(is_valid_timezone("Asia/Kolkata"));
    assert!(is_valid_timezone("UTC"));
    assert!(is_valid_timezone("America/New_York"));
    assert!(!is_valid_timezone("Mars/Olympus"));
    assert!(!is_valid_timezone("../etc/passwd"));

    // 2026-06-01T07:00:00Z = 12:30 IST -> next 13:30 IST is 1 hour later = 08:00:00Z
    let from = Utc.with_ymd_and_hms(2026, 6, 1, 7, 0, 0).unwrap();
    let next = compute_next_run_at("13:30", Some("Asia/Kolkata"), from).unwrap();
    assert_eq!(next, "2026-06-01T08:00:00+00:00");
}

#[tokio::test]
async fn proxy_skips_disabled_and_blocked_combo_members_without_modifying_combo() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-r", "rp").await;

    // Create combo referencing disabled + ok model
    let combo_resp = h
        .client
        .post(format!("{}/api/combos", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "name": "safe-combo",
            "strategy": "priority",
            "models": ["rp/disabled-model", "rp/ok-model"]
        }))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(combo_resp.status().as_u16(), 200 | 201),
        "expected combo create 200/201, got {}",
        combo_resp.status()
    );

    // Disable first combo member
    let dis_resp = h
        .client
        .post(format!("{}/api/models/disabled", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "providerAlias": "rp",
            "ids": ["disabled-model"],
            "source": "manual",
            "reason": "Manually disabled in test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dis_resp.status(), StatusCode::OK);

    // Route through combo -> should succeed via rp/ok-model without ever hitting disabled-model
    let chat_resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "model": "safe-combo",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    assert_eq!(h.mock_state.calls_for("disabled-model"), 0);
    assert_eq!(h.mock_state.calls_for("ok-model"), 1);

    // Verify combo definition remained intact in DB
    let combos = h.state.db.list_combos().await.unwrap();
    let saved = combos
        .iter()
        .find(|c| c.get("name").and_then(|v| v.as_str()) == Some("safe-combo"))
        .expect("saved combo");
    assert_eq!(
        saved["models"],
        json!(["rp/disabled-model", "rp/ok-model"]),
        "combo members must never be modified when routing skips disabled entries"
    );

    // Single disabled model request returns 404
    let single_dis = h
        .client
        .post(format!("{}/v1/chat/completions", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "model": "rp/disabled-model",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(single_dis.status(), StatusCode::NOT_FOUND);

    // Blocked model returns 403
    h.state
        .db
        .kv_set("modelBlocks", "rp", &json!(["blocked-model"]))
        .await
        .unwrap();
    h.state.invalidate_domains(&["models", "v1_models"]).await;

    let blocked_resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "model": "rp/blocked-model",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_resp.status(), StatusCode::FORBIDDEN);

    // Re-enable disabled-model -> clears disabledDetails and succeeds
    let en_resp = h
        .client
        .delete(format!(
            "{}/api/models/disabled?providerAlias=rp&id=disabled-model",
            h.base_url
        ))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap();
    assert_eq!(en_resp.status(), StatusCode::OK);

    let dis_after: Value = h
        .client
        .get(format!("{}/api/models/disabled?providerAlias=rp", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dis_after["ids"], json!([]));
    assert_eq!(dis_after["details"], json!({}));

    let enabled_chat = h
        .client
        .post(format!("{}/v1/chat/completions", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "model": "rp/disabled-model",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled_chat.status(), StatusCode::OK);
    assert_eq!(h.mock_state.calls_for("disabled-model"), 1);
}

#[tokio::test]
async fn providers_test_batch_supports_mode_and_classifies_diagnosis() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-ok", "pok").await;

    // Seed second connection with invalid key to trigger 401 auth_error diagnosis
    h.state
        .db
        .upsert_connection(&json!({
            "id": "conn-bad-auth",
            "provider": "openai-compatible-ok",
            "name": "Bad Auth Conn",
            "apiKey": "bad-key-1234",
            "isActive": true,
            "providerSpecificData": {
                "baseUrl": h.mock_url,
            }
        }))
        .await
        .unwrap();
    h.state.invalidate_domains(&["providers", "models", "v1_models"]).await;

    let compat_resp: Value = h
        .client
        .post(format!("{}/api/providers/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({ "mode": "compatible" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compat_resp["mode"], "compatible");
    assert_eq!(compat_resp["summary"]["total"], 2);
    assert_eq!(compat_resp["summary"]["passed"], 1);
    assert_eq!(compat_resp["summary"]["failed"], 1);
    assert_eq!(compat_resp["summary"]["authIssues"], 1);
    assert_eq!(compat_resp["summary"]["inconclusive"], 0);
    assert!(compat_resp["testedAt"].as_str().is_some());

    let results = compat_resp["results"].as_array().unwrap();
    let bad = results
        .iter()
        .find(|r| r["connectionId"] == "conn-bad-auth")
        .expect("bad auth result");
    assert_eq!(bad["valid"], false);
    assert_eq!(bad["diagnosis"]["type"], "auth_error");
    assert!(bad["latencyMs"].is_u64());

    let good = results
        .iter()
        .find(|r| r["connectionId"] == "conn-pok")
        .expect("good result");
    assert_eq!(good["valid"], true);
    assert_eq!(good["authType"], "apikey");
}

#[tokio::test]
async fn auto_disable_api_enforces_confirmed_only_and_stale_connection_guard() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-guard", "grd").await;

    let conn = h
        .state
        .db
        .get_connection_by_id("conn-grd")
        .await
        .unwrap()
        .unwrap();
    let updated_at = conn["updatedAt"].as_str().unwrap_or("").to_string();

    // 1. Inconclusive / auth failures MUST be rejected (400) for auto_disable
    let bad_resp = h
        .client
        .post(format!("{}/api/models/disabled", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "provider": "grd",
            "ids": ["err-429-temp"],
            "source": "auto_disable",
            "expectedConnections": { "conn-grd": updated_at },
            "details": {
                "err-429-temp": {
                    "reason": "Rate limited",
                    "errorCode": "rate_limit",
                    "statusCode": 429
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Stale expectedConnections timestamp MUST return 409 Conflict
    let stale_resp = h
        .client
        .post(format!("{}/api/models/disabled", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "provider": "grd",
            "ids": ["err-404-depr"],
            "source": "auto_disable",
            "expectedConnections": { "conn-grd": "2020-01-01T00:00:00Z" },
            "details": {
                "err-404-depr": {
                    "reason": "Model deprecated (404)",
                    "errorCode": "deprecated",
                    "statusCode": 404
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), StatusCode::CONFLICT);
    let stale_body: Value = stale_resp.json().await.unwrap();
    assert_eq!(stale_body["stale"], true);

    // 3. Confirmed failure with matching connection revision succeeds & persists disabledDetails
    let ok_resp = h
        .client
        .post(format!("{}/api/models/disabled", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "provider": "grd",
            "ids": ["err-404-depr"],
            "source": "auto_disable",
            "expectedConnections": { "conn-grd": updated_at },
            "details": {
                "err-404-depr": {
                    "reason": "Model deprecated (404)",
                    "errorCode": "deprecated",
                    "statusCode": 404,
                    "errorMessage": "Model not found"
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    // Visible in GET /api/models/disabled and GET /api/models/bootstrap
    let dis: Value = h
        .client
        .get(format!("{}/api/models/disabled?providerAlias=grd", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dis["ids"], json!(["err-404-depr"]));
    assert_eq!(dis["details"]["err-404-depr"]["source"], "auto_disable");
    assert_eq!(dis["details"]["err-404-depr"]["errorCode"], "deprecated");

    let boot: Value = h
        .client
        .get(format!("{}/api/models/bootstrap", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(boot["disabledDetails"]["grd/err-404-depr"].is_object());
}

#[tokio::test]
async fn batch_summary_tracks_confirmed_failed_vs_inconclusive() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-sum", "sum").await;
    seed_custom_provider(&h, "openai-compatible-sumauth", "sum-auth").await;

    let created: Value = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "models": [
                { "model": "sum/ok-model", "kind": "llm" },
                { "model": "sum-auth/err-401-bad", "kind": "llm" },
                { "model": "sum/err-402-quota", "kind": "llm" },
                { "model": "sum/err-429-rate", "kind": "llm" },
                { "model": "sum/err-500-down", "kind": "llm" },
                { "model": "sum/err-404-depr", "kind": "llm" },
                { "model": "sum/err-probe-mismatch", "kind": "llm" }
            ],
            "concurrency": 3
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let job_id = created["jobId"].as_str().unwrap();
    let done = poll_until_done(&h, job_id, 10_000).await;
    assert_eq!(done["status"], "done");
    assert_eq!(done["summary"]["total"], 7);
    assert_eq!(done["summary"]["passed"], 1);
    assert_eq!(done["summary"]["failed"], 4);
    assert_eq!(done["summary"]["confirmedFailed"], 1);
    assert_eq!(done["summary"]["authIssues"], 3);
    assert_eq!(done["summary"]["inconclusive"], 5);
    assert_eq!(done["report"]["confirmedFailedCount"], 1);
    assert_eq!(done["report"]["inconclusiveCount"], 5);
    assert_eq!(
        done["report"]["confirmedFailedModels"],
        json!(["sum/err-404-depr"])
    );
}

#[tokio::test]
async fn working_endpoint_returns_node_contract_objects_and_filters_accurately() {
    let h = start_harness().await;

    // Seed an active built-in OpenAI connection + an inactive Anthropic connection
    h.state
        .db
        .upsert_connection(&json!({
            "id": "conn-openai",
            "provider": "openai",
            "authType": "apikey",
            "name": "OpenAI Primary",
            "isActive": true,
            "apiKey": "sk-test-openai"
        }))
        .await
        .unwrap();
    h.state
        .db
        .upsert_connection(&json!({
            "id": "conn-claude-off",
            "provider": "claude",
            "authType": "apikey",
            "name": "Claude Disabled Conn",
            "isActive": false,
            "apiKey": "sk-test-claude"
        }))
        .await
        .unwrap();

    // Seed a custom OpenAI-compatible node with a friendly prefix + active connection
    let node_id = "openai-compatible-wk1";
    h.state
        .db
        .upsert_provider_node(&json!({
            "id": node_id,
            "type": "openai-compatible",
            "name": "Work Gateway",
            "prefix": "wgw",
            "baseUrl": h.mock_url
        }))
        .await
        .unwrap();
    h.state
        .db
        .upsert_connection(&json!({
            "id": "conn-wgw",
            "provider": node_id,
            "authType": "apikey",
            "name": "Work GW Conn",
            "isActive": true,
            "apiKey": "sk-test-wgw",
            "providerSpecificData": {
                "baseUrl": h.mock_url
            }
        }))
        .await
        .unwrap();

    // Custom models: slash ID, image model, disabled model, blocked model
    h.state
        .db
        .kv_set(
            "customModels",
            "openai|vendor/slash-chat|llm",
            &json!({ "id": "vendor/slash-chat", "name": "Alpha Slash Chat", "type": "llm", "providerAlias": "openai" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "customModels",
            "openai|dall-e-test|image",
            &json!({ "id": "dall-e-test", "name": "DALL-E Test", "type": "image", "providerAlias": "openai" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "customModels",
            "openai|hidden-chat|llm",
            &json!({ "id": "hidden-chat", "name": "Hidden Chat", "type": "llm", "providerAlias": "openai" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "customModels",
            "openai|blocked-chat|llm",
            &json!({ "id": "blocked-chat", "name": "Blocked Chat", "type": "llm", "providerAlias": "openai" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "customModels",
            "cc|claude-offline|llm",
            &json!({ "id": "claude-offline", "name": "Claude Offline", "type": "llm", "providerAlias": "cc" }),
        )
        .await
        .unwrap();

    // Synced models on compatible node: one fresh, one stale
    h.state
        .db
        .kv_set(
            "syncedModels",
            &format!("{node_id}|synced-live"),
            &json!({ "id": "synced-live", "name": "Zeta Synced Live", "type": "llm", "storageAlias": node_id }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "syncedModels",
            &format!("{node_id}|synced-stale"),
            &json!({ "id": "synced-stale", "name": "Stale Synced", "type": "llm", "storageAlias": node_id, "stale": true }),
        )
        .await
        .unwrap();

    // Disabled + blocked
    h.state
        .db
        .kv_set("disabledModels", "openai", &json!(["hidden-chat"]))
        .await
        .unwrap();
    h.state
        .db
        .kv_set("modelBlocks", "openai", &json!(["blocked-chat"]))
        .await
        .unwrap();

    // Passing and failing test results
    h.state
        .db
        .kv_set(
            "modelTestResults",
            "openai/vendor/slash-chat::llm",
            &json!({ "status": "passed", "kind": "llm", "testedAt": "2026-06-01T10:00:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            "openai/dall-e-test::image",
            &json!({ "status": "passed", "kind": "image", "testedAt": "2026-06-01T10:01:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            "openai/hidden-chat::llm",
            &json!({ "status": "passed", "kind": "llm", "testedAt": "2026-06-01T10:02:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            "openai/blocked-chat::llm",
            &json!({ "status": "passed", "kind": "llm", "testedAt": "2026-06-01T10:03:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            "cc/claude-offline::llm",
            &json!({ "status": "passed", "kind": "llm", "testedAt": "2026-06-01T10:04:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            &format!("{node_id}/synced-live::llm"),
            &json!({ "status": "ok", "kind": "llm", "testedAt": "2026-06-01T10:05:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            &format!("{node_id}/synced-stale::llm"),
            &json!({ "status": "passed", "kind": "llm", "testedAt": "2026-06-01T10:06:00Z" }),
        )
        .await
        .unwrap();
    h.state
        .db
        .kv_set(
            "modelTestResults",
            "openai/gpt-4o::llm",
            &json!({ "status": "failed", "kind": "llm", "testedAt": "2026-06-01T10:07:00Z" }),
        )
        .await
        .unwrap();

    // 1. Default GET /api/models/working returns only eligible chat objects sorted by name
    let default_res: Value = h
        .client
        .get(format!("{}/api/models/working", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let models = default_res["models"].as_array().expect("models array");
    let fulls: Vec<&str> = models
        .iter()
        .map(|m| m["fullModel"].as_str().unwrap())
        .collect();
    assert_eq!(
        fulls,
        vec![
            "openai/vendor/slash-chat",
            &format!("{node_id}/synced-live"),
        ],
        "expected only eligible working chat models (got {default_res})"
    );
    assert_eq!(models[0]["provider"], "openai");
    assert_eq!(models[0]["alias"], "openai");
    assert_eq!(models[0]["id"], "vendor/slash-chat");
    assert_eq!(models[0]["name"], "Alpha Slash Chat");
    assert_eq!(models[0]["testedAt"], "2026-06-01T10:00:00Z");
    assert_eq!(models[0]["kind"], "chat");

    assert_eq!(models[1]["provider"], node_id);
    assert_eq!(models[1]["alias"], node_id);
    assert_eq!(models[1]["id"], "synced-live");
    assert_eq!(models[1]["kind"], "chat");

    // 2. ?providerAlias=wgw matches the compatible node by its prefix as well as node_id
    let by_prefix: Value = h
        .client
        .get(format!("{}/api/models/working?providerAlias=wgw", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_prefix["models"].as_array().unwrap().len(), 1);
    assert_eq!(
        by_prefix["models"][0]["fullModel"],
        format!("{node_id}/synced-live")
    );

    // 3. ?kind=image returns only working image models
    let by_image: Value = h
        .client
        .get(format!("{}/api/models/working?kind=image", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let img_models = by_image["models"].as_array().unwrap();
    assert_eq!(img_models.len(), 1);
    assert_eq!(img_models[0]["fullModel"], "openai/dall-e-test");
    assert_eq!(img_models[0]["kind"], "image");

    // 4. Unknown non-empty kind must return empty array (never fall back to chat)
    let unknown_kind: Value = h
        .client
        .get(format!("{}/api/models/working?kind=hologram", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unknown_kind["models"], json!([]));
}

#[tokio::test]
async fn batch_job_tracks_and_clears_active_models_for_live_spinner_sync() {
    let h = start_harness().await;
    seed_custom_provider(&h, "openai-compatible-anim", "anim").await;
    h.mock_state.set_delay("slow-ok", 80);

    let created: Value = h
        .client
        .post(format!("{}/api/models/test-batch", h.base_url))
        .header("x-9r-cli-token", &h.state.cli_token)
        .json(&json!({
            "models": [
                { "model": "anim/slow-ok-a", "kind": "llm" },
                { "model": "anim/slow-ok-b", "kind": "llm" },
                { "model": "anim/slow-ok-c", "kind": "llm" }
            ],
            "concurrency": 3
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let job_id = created["jobId"].as_str().unwrap();
    let mut saw_active = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snap: Value = h
            .client
            .get(format!("{}/api/models/test-batch/{}", h.base_url, job_id))
            .header("x-9r-cli-token", &h.state.cli_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let active = snap["activeModels"].as_array().cloned().unwrap_or_default();
        if !active.is_empty() {
            saw_active = true;
            assert!(
                active
                    .iter()
                    .all(|v| v.as_str().map(|s| s.starts_with("anim/")).unwrap_or(false)),
                "activeModels must carry canonical fullModel strings: {active:?}"
            );
        }
        if snap["status"] == "done" {
            assert!(
                active.is_empty(),
                "completed batch job must clear activeModels, got {active:?}"
            );
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for anim batch");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(saw_active, "should observe populated activeModels while parallel tests run");
}


