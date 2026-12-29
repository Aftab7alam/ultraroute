use crate::config::AppConfig;
use crate::db::{Db, DbBackend};
use crate::routes::build_router;
use crate::state::AppState;
use reqwest::Client;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::TcpListener;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempServer {
    dir: PathBuf,
    base_url: String,
    state: AppState,
    client: Client,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for TempServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start_test_server() -> TempServer {
    let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "ultraroute-test-{}-{n}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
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
        allow_private_upstreams: false,
        enable_request_logs: false,
        enable_translator: false,
        version: "test".to_string(),
    };
    let db = Db::connect(&cfg).await.expect("connect sqlite");
    let state = AppState::new(cfg, db).expect("build state");
    let app = build_router(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    TempServer {
        dir,
        base_url: format!("http://{addr}"),
        state,
        client: Client::new(),
        shutdown: Some(tx),
    }
}

async fn drop_table(db: &Db, table: &str) {
    let sql = format!("DROP TABLE IF EXISTS {table}");
    match &db.backend {
        DbBackend::Sqlite(pool) => {
            sqlx::query(&sql).execute(pool).await.expect("drop table");
        }
        DbBackend::Postgres(pool) => {
            sqlx::raw_sql(&sql).execute(pool).await.expect("drop table");
        }
    }
}

#[tokio::test]
async fn fail_closed_503_when_db_tables_dropped() {
    let srv = start_test_server().await;
    let tok = srv.state.cli_token.clone();

    // Seed requireApiKey=true so /v1/chat/completions checks auth against DB
    srv.state
        .db
        .save_settings(&json!({ "requireApiKey": true }))
        .await
        .expect("save settings");

    // Drop kv + providerConnections + apiKeys to force real DB errors
    drop_table(&srv.state.db, "kv").await;
    drop_table(&srv.state.db, "providerConnections").await;
    drop_table(&srv.state.db, "apiKeys").await;

    let get_paths = [
        "/api/providers",
        "/api/models/bootstrap",
        "/api/models/synced",
        "/api/models/metadata?ids=openai/gpt-4o",
    ];
    for path in get_paths {
        let res = srv
            .client
            .get(format!("{}{}", srv.base_url, path))
            .header("x-9r-cli-token", &tok)
            .send()
            .await
            .expect("send");
        assert_eq!(
            res.status().as_u16(),
            503,
            "expected 503 fail-closed on {path}, got {}",
            res.status()
        );
    }

    // Proxy endpoints without CLI token must also fail closed 503 when apiKeys table is gone
    for path in ["/v1/models", "/v1/models/image", "/v1beta/models"] {
        let res = srv
            .client
            .get(format!("{}{}", srv.base_url, path))
            .header("authorization", "Bearer sk-missing-check")
            .send()
            .await
            .expect("send");
        assert_eq!(
            res.status().as_u16(),
            503,
            "expected 503 fail-closed on {path}, got {}",
            res.status()
        );
    }

    let chat = srv
        .client
        .post(format!("{}/v1/chat/completions", srv.base_url))
        .header("authorization", "Bearer sk-missing-check")
        .json(&json!({ "model": "openai/gpt-4o", "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await
        .expect("send");
    assert_eq!(
        chat.status().as_u16(),
        503,
        "expected 503 fail-closed on /v1/chat/completions"
    );
}

#[tokio::test]
async fn api_key_revocation_takes_effect_immediately() {
    let srv = start_test_server().await;
    srv.state
        .db
        .save_settings(&json!({ "requireApiKey": true }))
        .await
        .expect("save settings");
    srv.state
        .db
        .insert_api_key("k1", "sk-live-secret-key-1", "test-key", "m1", "2026-01-01T00:00:00Z")
        .await
        .expect("insert key");

    let r1 = srv
        .client
        .get(format!("{}/v1/models", srv.base_url))
        .header("authorization", "Bearer sk-live-secret-key-1")
        .send()
        .await
        .expect("send");
    assert_eq!(r1.status().as_u16(), 200, "active key must be accepted");

    // Warm catalog cache is still populated — deactivate key and verify auth is NEVER cached
    srv.state
        .db
        .update_api_key("k1", "test-key", false)
        .await
        .expect("deactivate key");

    let r2 = srv
        .client
        .get(format!("{}/v1/models", srv.base_url))
        .header("authorization", "Bearer sk-live-secret-key-1")
        .send()
        .await
        .expect("send");
    assert_eq!(r2.status().as_u16(), 401, "revoked key must immediately return 401");
}

#[tokio::test]
async fn no_secret_leakage_across_providers_nodes_bootstrap_and_compatibility() {
    let srv = start_test_server().await;
    let tok = srv.state.cli_token.clone();

    let secrets = [
        "sk-TOP-SECRET-OPENAI-987654321",
        "rt-TOP-SECRET-REFRESH-11223344",
        "at-TOP-SECRET-ACCESS-55667788",
        "idt-TOP-SECRET-IDTOKEN-990011",
        "cookie-TOP-SECRET-VALUE-abc",
        "nested-TOP-SECRET-PSD-xyz",
        "node-TOP-SECRET-KEY-445566",
    ];

    srv.state
        .db
        .upsert_connection(&json!({
            "id": "conn-sec-1",
            "provider": "openai",
            "authType": "apikey",
            "name": "Primary OpenAI",
            "isActive": true,
            "testStatus": "active",
            "apiKey": secrets[0],
            "refreshToken": secrets[1],
            "accessToken": secrets[2],
            "idToken": secrets[3],
            "cookie": secrets[4],
            "providerSpecificData": {
                "apiKey": secrets[5],
                "nestedToken": secrets[5],
                "baseUrl": "https://api.openai.com/v1"
            },
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z"
        }))
        .await
        .expect("upsert conn");

    srv.state
        .db
        .upsert_provider_node(&json!({
            "id": "openai-compatible-node-1",
            "type": "openai-compatible",
            "name": "My Node",
            "prefix": "mynode",
            "baseUrl": "https://example.com/v1",
            "apiKey": secrets[6],
            "secret": secrets[6],
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z"
        }))
        .await
        .expect("upsert node");

    for path in [
        "/api/providers",
        "/api/provider-nodes",
        "/api/models/bootstrap",
        "/api/models/compatibility?fullModel=openai/gpt-4o&kind=llm&hidden=0",
    ] {
        let res = srv
            .client
            .get(format!("{}{}", srv.base_url, path))
            .header("x-9r-cli-token", &tok)
            .send()
            .await
            .expect("send");
        assert_eq!(res.status().as_u16(), 200, "expected 200 on {path}");
        let body_text = res.text().await.expect("body text");
        for secret in secrets {
            assert!(
                !body_text.contains(secret),
                "secret leaked on {path}: found raw secret substring"
            );
        }
    }
}

#[tokio::test]
async fn completeness_contracts_metadata_budget_cooldown_and_invalidation() {
    let srv = start_test_server().await;
    let tok = srv.state.cli_token.clone();

    // Seed connections (one with future modelLock + unavailable testStatus)
    let future_lock = (chrono::Utc::now() + chrono::Duration::minutes(15)).to_rfc3339();
    srv.state
        .db
        .upsert_connection(&json!({
            "id": "conn-oa-1",
            "provider": "openai",
            "authType": "apikey",
            "name": "OpenAI Main",
            "isActive": true,
            "testStatus": "unavailable",
            "apiKey": "sk-oa-secret-test-0001",
            "modelLock_gpt-4o": future_lock,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z"
        }))
        .await
        .expect("upsert oa");

    srv.state
        .db
        .upsert_provider_node(&json!({
            "id": "openai-compatible-demo-1",
            "type": "openai-compatible",
            "name": "Demo Gateway",
            "prefix": "demo",
            "baseUrl": "https://demo.example/v1",
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z"
        }))
        .await
        .expect("upsert node");

    // Mix of Node "alias|model" rows (duplicate bare ID gpt-4o across providers, manual, stale)
    // and Rust array row for custom node.
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openai|gpt-4o",
            &json!({ "id": "gpt-4o", "name": "GPT-4o", "source": "api" }),
        )
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openrouter|gpt-4o",
            &json!({ "id": "gpt-4o", "name": "OR GPT-4o", "source": "api" }),
        )
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openai|manual-keep",
            &json!({ "id": "manual-keep", "name": "Manual Keep", "manual": true, "source": "manual" }),
        )
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openai|stale-drop",
            &json!({ "id": "stale-drop", "name": "Stale Drop", "stale": true }),
        )
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openai|flux-image",
            &json!({ "id": "flux-image", "name": "Flux Image", "type": "image" }),
        )
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "demo",
            &json!([
                { "id": "demo-llm-1", "name": "Demo LLM 1", "context_length": 64000 }
            ]),
        )
        .await
        .expect("kv");

    // Legacy "alias/id" disabled entry + array blocked entry
    srv.state
        .db
        .kv_set("disabledModels", "openai/legacy-disabled", &json!(true))
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openai|legacy-disabled",
            &json!({ "id": "legacy-disabled", "name": "Legacy Disabled" }),
        )
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set("modelBlocks", "openai", &json!(["blocked-1"]))
        .await
        .expect("kv");
    srv.state
        .db
        .kv_set(
            "syncedModels",
            "openai|blocked-1",
            &json!({ "id": "blocked-1", "name": "Blocked One" }),
        )
        .await
        .expect("kv");

    // Seed 20 metadata entries, request only 2
    for i in 0..20 {
        srv.state
            .db
            .kv_set(
                "modelMetadata",
                &format!("openai/meta-model-{i}"),
                &json!({ "contextLength": { "value": 8192 + i, "source": "provider" } }),
            )
            .await
            .expect("kv");
    }

    // 1. /api/models/synced contract
    let synced: Value = srv
        .client
        .get(format!("{}/api/models/synced", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let synced_arr = synced["models"].as_array().expect("models array");
    let full_ids: Vec<&str> = synced_arr
        .iter()
        .filter_map(|m| m["fullModel"].as_str())
        .collect();
    assert!(full_ids.contains(&"openai/gpt-4o"));
    assert!(full_ids.contains(&"openrouter/gpt-4o"));
    assert!(full_ids.contains(&"openai/manual-keep"));
    assert!(!full_ids.contains(&"openai/stale-drop"));
    assert!(full_ids.contains(&"demo/demo-llm-1"));

    // 2. /api/models/disabled?providerAlias=openai returns { ids: [...] }
    let dis: Value = srv
        .client
        .get(format!("{}/api/models/disabled?providerAlias=openai", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert_eq!(dis["ids"], json!(["legacy-disabled"]));

    // 3. /v1/models preserves duplicate bare IDs, filters stale/disabled/blocked, includes kind
    let v1: Value = srv
        .client
        .get(format!("{}/v1/models", srv.base_url))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let v1_ids: Vec<&str> = v1["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(v1_ids.contains(&"openai/gpt-4o"));
    assert!(v1_ids.contains(&"openrouter/gpt-4o"));
    assert!(v1_ids.contains(&"openai/manual-keep"));
    assert!(v1_ids.contains(&"openai/flux-image"));
    assert!(v1_ids.contains(&"demo/demo-llm-1"));
    assert!(!v1_ids.contains(&"openai/stale-drop"));
    assert!(!v1_ids.contains(&"openai/legacy-disabled"));
    assert!(!v1_ids.contains(&"openai/blocked-1"));

    // 4. Metadata selective lookup + warm cache zero DB reads
    let rows_before = srv.state.db.metrics.rows_read.load(Ordering::Relaxed);
    let m1: Value = srv
        .client
        .get(format!(
            "{}/api/models/metadata?ids=openai/meta-model-0,openai/meta-model-1",
            srv.base_url
        ))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let rows_after_miss = srv.state.db.metrics.rows_read.load(Ordering::Relaxed);
    assert!(
        rows_after_miss - rows_before <= 2,
        "expected selective metadata lookup <= 2 rows, got {}",
        rows_after_miss - rows_before
    );
    assert!(m1["metadata"]["openai/meta-model-0"].is_object());
    assert!(m1["metadata"]["openai/meta-model-1"].is_object());

    let reads_before_hit = srv.state.db.metrics.reads_total.load(Ordering::Relaxed);
    let _m2: Value = srv
        .client
        .get(format!(
            "{}/api/models/metadata?ids=openai/meta-model-0,openai/meta-model-1",
            srv.base_url
        ))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let reads_after_hit = srv.state.db.metrics.reads_total.load(Ordering::Relaxed);
    assert_eq!(
        reads_after_hit, reads_before_hit,
        "warm metadata hit must trigger 0 extra DB reads"
    );

    // 5. Availability GET + POST clearCooldown
    let avail: Value = srv
        .client
        .get(format!("{}/api/models/availability", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert!(avail["models"].is_array());
    assert!(avail["availableProviders"].is_array());
    assert!(avail["unavailableCount"].as_u64().unwrap_or(0) >= 1);

    let cleared: Value = srv
        .client
        .post(format!("{}/api/models/availability", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .json(&json!({ "action": "clearCooldown", "provider": "openai", "model": "gpt-4o" }))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert_eq!(cleared["ok"], true);
    assert_eq!(cleared["cleared"], 1);

    let avail_after: Value = srv
        .client
        .get(format!("{}/api/models/availability", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert_eq!(avail_after["unavailableCount"], 0);

    // 6. Mutation invalidations: custom model, alias, disabled toggle, connection toggle
    let add_res = srv
        .client
        .post(format!("{}/api/models/custom", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .json(&json!({ "providerAlias": "openai", "id": "custom-new-1", "type": "llm" }))
        .send()
        .await
        .expect("send");
    assert_eq!(add_res.status().as_u16(), 201);

    let alias_res = srv
        .client
        .put(format!("{}/api/models/alias", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .json(&json!({ "alias": "fast-alias", "model": "openai/custom-new-1" }))
        .send()
        .await
        .expect("send");
    assert_eq!(alias_res.status().as_u16(), 200);

    let v1_after_add: Value = srv
        .client
        .get(format!("{}/v1/models", srv.base_url))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let ids_after_add: Vec<&str> = v1_after_add["data"]
        .as_array()
        .expect("arr")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids_after_add.contains(&"openai/custom-new-1"));
    assert!(ids_after_add.contains(&"fast-alias"));

    let dis_res = srv
        .client
        .post(format!("{}/api/models/disabled", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .json(&json!({ "providerAlias": "openai", "ids": ["custom-new-1"] }))
        .send()
        .await
        .expect("send");
    assert_eq!(dis_res.status().as_u16(), 200);

    let v1_after_dis: Value = srv
        .client
        .get(format!("{}/v1/models", srv.base_url))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let ids_after_dis: Vec<&str> = v1_after_dis["data"]
        .as_array()
        .expect("arr")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(!ids_after_dis.contains(&"openai/custom-new-1"));

    let conn_toggle = srv
        .client
        .put(format!("{}/api/providers/conn-oa-1", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .json(&json!({ "isActive": false }))
        .send()
        .await
        .expect("send");
    assert_eq!(conn_toggle.status().as_u16(), 200);

    let provs_after: Value = srv
        .client
        .get(format!("{}/api/providers", srv.base_url))
        .header("x-9r-cli-token", &tok)
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert_eq!(provs_after["connections"][0]["isActive"], false);
}

#[tokio::test]
async fn concurrent_large_catalog_bootstrap_and_providers_without_secret_leaks() {
    let srv = start_test_server().await;
    let tok = srv.state.cli_token.clone();

    for idx in 0..5 {
        srv.state
            .db
            .upsert_connection(&json!({
                "id": format!("conn-large-{idx}"),
                "provider": "openai",
                "authType": "apikey",
                "name": format!("OpenAI Large {idx}"),
                "apiKey": format!("sk-secret-top-{idx}"),
                "providerSpecificData": {
                    "apiKey": format!("sk-secret-nested-{idx}"),
                    "refreshToken": format!("rt-secret-{idx}")
                },
                "isActive": true,
                "priority": idx + 1,
                "testStatus": "active",
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z"
            }))
            .await
            .expect("seed connection");
    }

    let synced: Vec<Value> = (0..1050)
        .map(|i| {
            json!({
                "id": format!("synced-model-{i:04}"),
                "name": format!("Synced Model {i}"),
                "provider": "openai"
            })
        })
        .collect();
    srv.state
        .db
        .kv_set("syncedModels", "openai", &Value::Array(synced))
        .await
        .expect("seed 1050 synced models");
    srv.state
        .db
        .kv_set("disabledModels", "openai", &json!(["synced-model-0007"]))
        .await
        .expect("seed disabled state");

    let reads_before = srv.state.db.metrics.reads_total.load(Ordering::Relaxed);
    let mut handles = Vec::new();
    for i in 0..24 {
        let client = srv.client.clone();
        let base = srv.base_url.clone();
        let token = tok.clone();
        handles.push(tokio::spawn(async move {
            let endpoint = if i % 2 == 0 {
                "/api/models/bootstrap"
            } else {
                "/api/providers"
            };
            let resp = client
                .get(format!("{base}{endpoint}"))
                .header("x-9r-cli-token", &token)
                .send()
                .await
                .expect("send");
            assert_eq!(resp.status().as_u16(), 200, "expected 200 for {endpoint}");
            let text = resp.text().await.expect("body");
            assert!(
                !text.contains("sk-secret-top-")
                    && !text.contains("sk-secret-nested-")
                    && !text.contains("rt-secret-"),
                "secret material leaked in {endpoint}"
            );
            let body: Value = serde_json::from_str(&text).expect("json");
            (endpoint, body)
        }));
    }

    for h in handles {
        let (endpoint, body) = h.await.expect("join");
        assert_eq!(
            body["connections"].as_array().map(|a| a.len()).unwrap_or(0),
            5,
            "all 5 connections must load for {endpoint}"
        );
        if endpoint == "/api/models/bootstrap" {
            let synced_arr = body["syncedModels"].as_array().expect("synced");
            assert_eq!(synced_arr.len(), 1050, "all 1050 synced models must load");
            assert_eq!(body["disabled"]["openai"][0], "synced-model-0007");
        }
    }

    let reads_after = srv.state.db.metrics.reads_total.load(Ordering::Relaxed);
    assert!(
        reads_after - reads_before <= 8,
        "expected singleflight coalescing to bound DB reads, saw {}",
        reads_after - reads_before
    );
}

