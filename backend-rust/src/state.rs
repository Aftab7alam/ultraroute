use crate::auth::{derive_machine_id, LoginLimiter};
use crate::cache::{CacheConfig, CacheStore};
use crate::config::AppConfig;
use crate::db::{Db, DbDiagnostics};
use crate::registry::ProviderRegistry;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub db: Db,
    pub cache: Arc<CacheStore>,
    pub registry: Arc<ProviderRegistry>,
    pub http_client: reqwest::Client,
    pub stream_client: reqwest::Client,
    pub login_limiter: LoginLimiter,
    pub cli_token: String,
    pub round_robin: Arc<Mutex<HashMap<String, Arc<AtomicUsize>>>>,
    pub diag_cache: Arc<RwLock<Option<(Instant, DbDiagnostics)>>>,
    pub conn_events_tx: broadcast::Sender<Value>,
    pub conn_events_rev: Arc<AtomicUsize>,
    pub usage_events_tx: broadcast::Sender<Value>,
    pub active_batch: Arc<RwLock<Option<Value>>>,
    pub batch_cancel: Arc<RwLock<Option<Arc<AtomicBool>>>>,
    pub batch_paused: Arc<RwLock<Option<Arc<AtomicBool>>>>,
    pub batch_jobs: Arc<RwLock<HashMap<String, Value>>>,
    pub batch_events_tx: broadcast::Sender<(String, String, Value)>,
    pub console_logs: Arc<Mutex<VecDeque<Value>>>,
    pub combo_test_cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub oauth_sessions: Arc<Mutex<HashMap<String, Value>>>,
}

impl AppState {
    pub fn new(config: AppConfig, db: Db) -> Result<Self, String> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(32)
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

        let stream_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(64)
            .build()
            .map_err(|e| format!("Failed to build streaming HTTP client: {e}"))?;

        let cli_token = derive_machine_id("9r-cli-auth");
        let (conn_events_tx, _) = broadcast::channel(256);
        let (usage_events_tx, _) = broadcast::channel(256);
        let (batch_events_tx, _) = broadcast::channel(256);

        Ok(Self {
            config: Arc::new(config),
            db,
            cache: Arc::new(CacheStore::new(CacheConfig::from_env())),
            registry: Arc::new(ProviderRegistry::load_embedded()),
            http_client,
            stream_client,
            login_limiter: LoginLimiter::default(),
            cli_token,
            round_robin: Arc::new(Mutex::new(HashMap::new())),
            diag_cache: Arc::new(RwLock::new(None)),
            conn_events_tx,
            conn_events_rev: Arc::new(AtomicUsize::new(1)),
            usage_events_tx,
            active_batch: Arc::new(RwLock::new(None)),
            batch_cancel: Arc::new(RwLock::new(None)),
            batch_paused: Arc::new(RwLock::new(None)),
            batch_jobs: Arc::new(RwLock::new(HashMap::new())),
            batch_events_tx,
            console_logs: Arc::new(Mutex::new(VecDeque::with_capacity(200))),
            combo_test_cancels: Arc::new(Mutex::new(HashMap::new())),
            oauth_sessions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn invalidate_domains(&self, domains: &[&str]) {
        self.cache.notify_mutation(&self.db, domains).await;
    }

    pub async fn notify_connection_change(
        &self,
        event_type: &str,
        connection_id: Option<&str>,
        provider: Option<&str>,
    ) {
        self.cache
            .notify_mutation(&self.db, &["providers", "models", "v1_models", "combos", "availability"])
            .await;
        self.emit_connection_event(event_type, connection_id, provider);
    }

    pub fn next_rr_index(&self, key: &str, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let counter = {
            let mut map = self.round_robin.lock().unwrap();
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
                .clone()
        };
        counter.fetch_add(1, Ordering::Relaxed) % len
    }

    pub fn emit_connection_event(&self, event_type: &str, connection_id: Option<&str>, provider: Option<&str>) {
        let rev = self.conn_events_rev.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = json!({
            "type": event_type,
            "revision": rev,
            "connectionId": connection_id,
            "provider": provider,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });
        let _ = self.conn_events_tx.send(payload);
    }

    pub fn emit_usage_event(&self, payload: Value) {
        let _ = self.usage_events_tx.send(payload);
    }

    pub fn push_console_log(&self, level: &str, message: &str) {
        if let Ok(mut logs) = self.console_logs.lock() {
            if logs.len() >= 200 {
                logs.pop_front();
            }
            logs.push_back(json!({
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "level": level,
                "message": crate::safety::redact_secrets(message),
            }));
        }
    }
}
