use crate::db::Db;
use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock};

#[derive(Default)]
pub struct DbMetrics {
    pub reads_total: AtomicU64,
    pub writes_total: AtomicU64,
    pub errors_total: AtomicU64,
    pub rows_read: AtomicU64,
    pub bytes_read: AtomicU64,
    pub total_read_us: AtomicU64,
    pub version_checks_total: AtomicU64,
}

impl DbMetrics {
    pub fn record_read(&self, rows: usize, bytes: usize, elapsed: Duration) {
        self.reads_total.fetch_add(1, Ordering::Relaxed);
        self.rows_read.fetch_add(rows as u64, Ordering::Relaxed);
        self.bytes_read.fetch_add(bytes as u64, Ordering::Relaxed);
        self.total_read_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
    }

    pub fn record_write(&self) {
        self.writes_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_error(&self) {
        self.errors_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_version_check(&self) {
        self.version_checks_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "readsTotal": self.reads_total.load(Ordering::Relaxed),
            "writesTotal": self.writes_total.load(Ordering::Relaxed),
            "errorsTotal": self.errors_total.load(Ordering::Relaxed),
            "rowsRead": self.rows_read.load(Ordering::Relaxed),
            "bytesRead": self.bytes_read.load(Ordering::Relaxed),
            "totalReadMs": (self.total_read_us.load(Ordering::Relaxed) as f64 / 1000.0),
            "versionChecksTotal": self.version_checks_total.load(Ordering::Relaxed),
        })
    }
}

#[derive(Clone, Debug)]
pub struct CacheConfig {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub catalog_ttl: Duration,
    pub health_ttl: Duration,
    pub metadata_ttl: Duration,
    pub version_check_interval: Duration,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl CacheConfig {
    pub fn from_env() -> Self {
        let env_usize = |k: &str, default: usize, min: usize, max: usize| -> usize {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(default)
                .clamp(min, max)
        };
        let env_u64 = |k: &str, default: u64, min: u64, max: u64| -> u64 {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(default)
                .clamp(min, max)
        };
        Self {
            max_entries: env_usize("CACHE_MAX_ENTRIES", 1024, 16, 100_000),
            max_bytes: env_usize("CACHE_MAX_BYTES", 64 * 1024 * 1024, 4 * 1024, 512 * 1024 * 1024),
            catalog_ttl: Duration::from_secs(env_u64("CACHE_CATALOG_TTL_SECS", 30, 1, 600)),
            health_ttl: Duration::from_secs(env_u64("CACHE_HEALTH_TTL_SECS", 5, 1, 120)),
            metadata_ttl: Duration::from_secs(env_u64("CACHE_METADATA_TTL_SECS", 60, 1, 1800)),
            version_check_interval: Duration::from_millis(env_u64(
                "CACHE_VERSION_POLL_MS",
                2000,
                50,
                30_000,
            )),
        }
    }
}

#[derive(Clone)]
pub struct CachedItem {
    pub value: Arc<Value>,
    pub bytes: Bytes,
    pub approx_bytes: usize,
    pub domain: &'static str,
    pub expires_at: Instant,
    pub last_used_seq: u64,
    pub generation: u64,
}

impl CachedItem {
    pub fn from_value(value: Value, domain: &'static str, ttl: Duration, seq: u64, generation: u64) -> Self {
        let serialized = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        let approx_bytes = serialized.len().max(64);
        Self {
            value: Arc::new(value),
            bytes: Bytes::from(serialized),
            approx_bytes,
            domain,
            expires_at: Instant::now() + ttl,
            last_used_seq: seq,
            generation,
        }
    }

    pub fn to_json_response(&self) -> Response {
        let mut resp = Response::new(Body::from(self.bytes.clone()));
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        resp
    }
}

struct InflightSlot {
    notify: Notify,
    result: StdMutex<Option<Result<Arc<CachedItem>, String>>>,
}

impl InflightSlot {
    fn new() -> Self {
        Self {
            notify: Notify::new(),
            result: StdMutex::new(None),
        }
    }

    fn finish(&self, res: Result<Arc<CachedItem>, String>) {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(res);
        drop(guard);
        self.notify.notify_waiters();
    }
}

struct InflightLeaderGuard<'a> {
    inflight: &'a StdMutex<HashMap<String, Arc<InflightSlot>>>,
    key: String,
    slot: Arc<InflightSlot>,
    finished: bool,
}

impl<'a> InflightLeaderGuard<'a> {
    fn complete(mut self, outcome: Result<Arc<CachedItem>, String>) {
        self.finished = true;
        {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = map.get(&self.key) {
                if Arc::ptr_eq(current, &self.slot) {
                    map.remove(&self.key);
                }
            }
        }
        self.slot.finish(outcome);
    }
}

impl Drop for InflightLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            {
                let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(current) = map.get(&self.key) {
                    if Arc::ptr_eq(current, &self.slot) {
                        map.remove(&self.key);
                    }
                }
            }
            self.slot
                .finish(Err("Request cancelled or failed while loading".to_string()));
        }
    }
}

struct CacheInner {
    entries: HashMap<String, Arc<CachedItem>>,
    total_bytes: usize,
    seq: u64,
}

#[derive(Default)]
pub struct CacheMetrics {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub coalesced: AtomicU64,
    pub evictions: AtomicU64,
    pub invalidations: AtomicU64,
    pub version_invalidations: AtomicU64,
    pub stale_write_skips: AtomicU64,
}

pub struct CacheStore {
    pub config: CacheConfig,
    inner: RwLock<CacheInner>,
    inflight: StdMutex<HashMap<String, Arc<InflightSlot>>>,
    metrics: CacheMetrics,
    local_generation: AtomicU64,
    known_db_version: AtomicU64,
    version_initialized: AtomicBool,
    last_version_check: StdMutex<Option<Instant>>,
    version_sync_lock: AsyncMutex<()>,
}

impl CacheStore {
    pub fn new(config: CacheConfig) -> Self {
        Self {
            config,
            inner: RwLock::new(CacheInner {
                entries: HashMap::new(),
                total_bytes: 0,
                seq: 0,
            }),
            inflight: StdMutex::new(HashMap::new()),
            metrics: CacheMetrics::default(),
            local_generation: AtomicU64::new(1),
            known_db_version: AtomicU64::new(0),
            version_initialized: AtomicBool::new(false),
            last_version_check: StdMutex::new(None),
            version_sync_lock: AsyncMutex::new(()),
        }
    }

    pub fn generation(&self) -> u64 {
        self.local_generation.load(Ordering::SeqCst)
    }

    pub fn bump_generation_sync(&self) {
        self.local_generation.fetch_add(1, Ordering::SeqCst);
        self.metrics.invalidations.fetch_add(1, Ordering::Relaxed);
    }

    pub async fn invalidate_domains_async(&self, domains: &[&str]) {
        self.local_generation.fetch_add(1, Ordering::SeqCst);
        self.metrics.invalidations.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.inner.write().await;
        Self::remove_domains(&mut guard, domains);
    }

    fn remove_domains(inner: &mut CacheInner, domains: &[&str]) {
        if domains.is_empty() {
            inner.entries.clear();
            inner.total_bytes = 0;
            return;
        }
        let mut removed_bytes = 0usize;
        inner.entries.retain(|_, item| {
            if domains.contains(&item.domain) {
                removed_bytes += item.approx_bytes;
                false
            } else {
                true
            }
        });
        inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
    }

    pub async fn invalidate_all_async(&self) {
        self.local_generation.fetch_add(1, Ordering::SeqCst);
        self.metrics.invalidations.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.inner.write().await;
        guard.entries.clear();
        guard.total_bytes = 0;
    }

    /// Best-effort multi-instance cache coherence check. Polls `_meta.cacheVersion`
    /// at most once per `version_check_interval` under an async mutex so concurrent
    /// requests never stampede `_meta`.
    pub async fn sync_remote_version(&self, db: &Db) {
        let interval = self.config.version_check_interval;
        if interval.is_zero() {
            return;
        }
        let needs_check = {
            let guard = self
                .last_version_check
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match *guard {
                Some(t) => t.elapsed() >= interval,
                None => true,
            }
        };
        if !needs_check {
            return;
        }

        let _lock = self.version_sync_lock.lock().await;
        // Re-check inside lock so coalesced waiters skip duplicate DB queries.
        {
            let guard = self
                .last_version_check
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(t) = *guard {
                if t.elapsed() < interval {
                    return;
                }
            }
        }
        {
            let mut guard = self
                .last_version_check
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(Instant::now());
        }

        if let Ok(remote_ver) = db.get_cache_version().await {
            let initialized = self.version_initialized.swap(true, Ordering::SeqCst);
            let prev = self.known_db_version.load(Ordering::SeqCst);
            if !initialized {
                self.known_db_version.store(remote_ver, Ordering::SeqCst);
            } else if remote_ver > prev {
                self.known_db_version.store(remote_ver, Ordering::SeqCst);
                self.metrics
                    .version_invalidations
                    .fetch_add(1, Ordering::Relaxed);
                self.invalidate_all_async().await;
            }
        }
    }

    /// Notify local cache AND bump shared DB `_meta.cacheVersion` after a write mutation.
    pub async fn notify_mutation(&self, db: &Db, domains: &[&str]) {
        self.invalidate_domains_async(domains).await;
        if let Ok(new_ver) = db.bump_cache_version().await {
            self.version_initialized.store(true, Ordering::SeqCst);
            self.known_db_version.fetch_max(new_ver, Ordering::SeqCst);
            if let Ok(mut guard) = self.last_version_check.lock() {
                *guard = Some(Instant::now());
            }
        }
    }

    async fn get_fresh(&self, key: &str) -> Option<Arc<CachedItem>> {
        let cur_gen = self.generation();
        let now = Instant::now();
        {
            let guard = self.inner.read().await;
            if let Some(item) = guard.entries.get(key) {
                if item.generation == cur_gen && item.expires_at > now {
                    return Some(item.clone());
                }
            }
        }
        None
    }

    async fn put(&self, key: String, value: Value, domain: &'static str, ttl: Duration, start_gen: u64) -> Arc<CachedItem> {
        let mut guard = self.inner.write().await;
        let cur_gen = self.generation();
        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        let item = Arc::new(CachedItem::from_value(value, domain, ttl, seq, cur_gen));

        // Do not poison cache if a mutation happened while our DB read was running.
        if start_gen != cur_gen {
            self.metrics.stale_write_skips.fetch_add(1, Ordering::Relaxed);
            return item;
        }
        if item.approx_bytes > self.config.max_bytes {
            return item;
        }

        if let Some(existing) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(existing.approx_bytes);
        }

        // First evict expired/stale-generation entries
        let now = Instant::now();
        let mut evicted = 0u64;
        let mut reclaimed = 0usize;
        guard.entries.retain(|_, v| {
            if v.expires_at <= now || v.generation != cur_gen {
                reclaimed += v.approx_bytes;
                evicted += 1;
                false
            } else {
                true
            }
        });
        guard.total_bytes = guard.total_bytes.saturating_sub(reclaimed);

        // Enforce max_entries and max_bytes via oldest last_used_seq LRU eviction
        while guard.entries.len() >= self.config.max_entries
            || guard.total_bytes + item.approx_bytes > self.config.max_bytes
        {
            let oldest_key = guard
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used_seq)
                .map(|(k, _)| k.clone());
            let Some(k) = oldest_key else {
                break;
            };
            if let Some(removed) = guard.entries.remove(&k) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.approx_bytes);
                evicted += 1;
            }
        }
        if evicted > 0 {
            self.metrics.evictions.fetch_add(evicted, Ordering::Relaxed);
        }

        guard.total_bytes += item.approx_bytes;
        guard.entries.insert(key, item.clone());
        item
    }

    pub async fn get_or_load<F, Fut>(
        &self,
        db: &Db,
        key: &str,
        domain: &'static str,
        ttl: Duration,
        loader: F,
    ) -> Result<Arc<CachedItem>, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        self.sync_remote_version(db).await;

        if let Some(hit) = self.get_fresh(key).await {
            self.metrics.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }

        enum Role {
            Leader(Arc<InflightSlot>),
            Follower(Arc<InflightSlot>),
        }

        let role = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(key) {
                Role::Follower(existing.clone())
            } else {
                let slot = Arc::new(InflightSlot::new());
                map.insert(key.to_string(), slot.clone());
                Role::Leader(slot)
            }
        };

        match role {
            Role::Follower(slot) => {
                self.metrics.coalesced.fetch_add(1, Ordering::Relaxed);
                loop {
                    let notified = slot.notify.notified();
                    if let Some(res) = slot
                        .result
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .cloned()
                    {
                        return res;
                    }
                    notified.await;
                }
            }
            Role::Leader(slot) => {
                self.metrics.misses.fetch_add(1, Ordering::Relaxed);
                let guard = InflightLeaderGuard {
                    inflight: &self.inflight,
                    key: key.to_string(),
                    slot,
                    finished: false,
                };
                let start_gen = self.generation();
                let outcome = match loader().await {
                    Ok(val) => {
                        let cached = self.put(key.to_string(), val, domain, ttl, start_gen).await;
                        Ok(cached)
                    }
                    Err(e) => Err(e),
                };
                guard.complete(outcome.clone());
                outcome
            }
        }
    }

    /// Bounded per-ID cached lookup for `modelMetadata`. Only missing IDs hit DB via
    /// targeted `kv_get_by_keys("modelMetadata", &missing_ids)`.
    pub async fn get_metadata_by_ids(
        &self,
        db: &Db,
        ids: &[String],
    ) -> Result<HashMap<String, Value>, String> {
        self.sync_remote_version(db).await;

        let mut out = HashMap::with_capacity(ids.len());
        let mut missing = Vec::new();
        let cur_gen = self.generation();
        let now = Instant::now();

        {
            let guard = self.inner.read().await;
            for id in ids {
                let key = format!("meta:{id}");
                if let Some(item) = guard.entries.get(&key) {
                    if item.generation == cur_gen && item.expires_at > now {
                        self.metrics.hits.fetch_add(1, Ordering::Relaxed);
                        out.insert(id.clone(), (*item.value).clone());
                        continue;
                    }
                }
                missing.push(id.clone());
            }
        }

        if missing.is_empty() {
            return Ok(out);
        }

        // Singleflight per sorted missing batch key? Better: coalesce individual DB lookup on batch if needed,
        // or direct targeted batch read + store each id individually under lock!
        self.metrics
            .misses
            .fetch_add(missing.len() as u64, Ordering::Relaxed);
        let start_gen = self.generation();
        let fetched = db.kv_get_by_keys("modelMetadata", &missing).await?;
        for id in missing {
            let val = fetched.get(&id).cloned().unwrap_or(Value::Null);
            let stored = self
                .put(
                    format!("meta:{id}"),
                    val.clone(),
                    "metadata",
                    self.config.metadata_ttl,
                    start_gen,
                )
                .await;
            out.insert(id, (*stored.value).clone());
        }
        Ok(out)
    }

    pub async fn stats_snapshot(&self) -> Value {
        let guard = self.inner.read().await;
        json!({
            "hits": self.metrics.hits.load(Ordering::Relaxed),
            "misses": self.metrics.misses.load(Ordering::Relaxed),
            "coalesced": self.metrics.coalesced.load(Ordering::Relaxed),
            "evictions": self.metrics.evictions.load(Ordering::Relaxed),
            "invalidations": self.metrics.invalidations.load(Ordering::Relaxed),
            "versionInvalidations": self.metrics.version_invalidations.load(Ordering::Relaxed),
            "staleWriteSkips": self.metrics.stale_write_skips.load(Ordering::Relaxed),
            "entries": guard.entries.len(),
            "bytes": guard.total_bytes,
            "maxEntries": self.config.max_entries,
            "maxBytes": self.config.max_bytes,
            "knownDbVersion": self.known_db_version.load(Ordering::SeqCst),
            "localGeneration": self.generation(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("ur-cache-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn test_db() -> (TestDir, Db) {
        let dir = TestDir::new();
        let mut cfg = AppConfig::from_env();
        cfg.database_url = None;
        cfg.data_dir = dir.0.clone();
        cfg.sqlite_path = dir.0.join("db").join("data.sqlite");
        cfg.frontend_dist = PathBuf::from("./dist");
        let db = Db::connect(&cfg).await.unwrap();
        (dir, db)
    }

    #[tokio::test]
    async fn cache_enforces_max_entries_and_max_bytes_eviction() {
        let (_dir, db) = test_db().await;
        let cache = CacheStore::new(CacheConfig {
            max_entries: 3,
            max_bytes: 512,
            catalog_ttl: Duration::from_secs(30),
            health_ttl: Duration::from_secs(5),
            metadata_ttl: Duration::from_secs(60),
            version_check_interval: Duration::ZERO,
        });

        for i in 0..5 {
            let k = format!("k{i}");
            let _ = cache
                .get_or_load(&db, &k, "models", Duration::from_secs(30), || async move {
                    Ok(json!({ "idx": i, "pad": "0123456789abcdef0123456789abcdef" }))
                })
                .await
                .unwrap();
        }
        let stats = cache.stats_snapshot().await;
        assert!(stats["entries"].as_u64().unwrap() <= 3);
        assert!(stats["bytes"].as_u64().unwrap() <= 512);
        assert!(stats["evictions"].as_u64().unwrap() >= 2);
    }

    #[tokio::test]
    async fn cache_coalesces_concurrent_misses_singleflight() {
        let (_dir, db) = test_db().await;
        let cache = Arc::new(CacheStore::new(CacheConfig {
            version_check_interval: Duration::ZERO,
            ..Default::default()
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..25 {
            let c = cache.clone();
            let d = db.clone();
            let cnt = calls.clone();
            tasks.push(tokio::spawn(async move {
                c.get_or_load(&d, "bootstrap", "models", Duration::from_secs(30), || async move {
                    cnt.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    Ok(json!({ "ok": true }))
                })
                .await
                .unwrap()
            }));
        }
        for t in tasks {
            let item = t.await.unwrap();
            assert_eq!(item.value["ok"], true);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let stats = cache.stats_snapshot().await;
        assert_eq!(stats["misses"].as_u64().unwrap(), 1);
        assert_eq!(stats["coalesced"].as_u64().unwrap(), 24);
    }

    #[tokio::test]
    async fn cache_ttl_and_invalidation_during_inflight_prevent_stale_writes() {
        let (_dir, db) = test_db().await;
        let cache = Arc::new(CacheStore::new(CacheConfig {
            version_check_interval: Duration::ZERO,
            ..Default::default()
        }));

        // TTL expiry
        let _ = cache
            .get_or_load(&db, "short", "health", Duration::from_millis(20), || async {
                Ok(json!({ "v": 1 }))
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(35)).await;
        let second = cache
            .get_or_load(&db, "short", "health", Duration::from_secs(10), || async {
                Ok(json!({ "v": 2 }))
            })
            .await
            .unwrap();
        assert_eq!(second.value["v"], 2);

        // Concurrent invalidation while loader is mid-flight skips inserting stale value
        let c1 = cache.clone();
        let d1 = db.clone();
        let reader = tokio::spawn(async move {
            c1.get_or_load(&d1, "race", "models", Duration::from_secs(30), || async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                Ok(json!({ "version": "old" }))
            })
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        cache.notify_mutation(&db, &["models"]).await;
        let stale_item = reader.await.unwrap();
        assert_eq!(stale_item.value["version"], "old");

        // Next read MUST reload instead of serving the invalidated in-flight value
        let fresh = cache
            .get_or_load(&db, "race", "models", Duration::from_secs(30), || async {
                Ok(json!({ "version": "new" }))
            })
            .await
            .unwrap();
        assert_eq!(fresh.value["version"], "new");
    }

    #[tokio::test]
    async fn cache_multi_instance_meta_version_invalidates_second_cache() {
        let (_dir, db) = test_db().await;
        let cfg = CacheConfig {
            version_check_interval: Duration::from_millis(10),
            ..Default::default()
        };
        let cache_a = CacheStore::new(cfg.clone());
        let cache_b = CacheStore::new(cfg);

        // Seed cache_b when version = 0
        let v1 = cache_b
            .get_or_load(&db, "cat", "models", Duration::from_secs(60), || async {
                Ok(json!({ "ver": 1 }))
            })
            .await
            .unwrap();
        assert_eq!(v1.value["ver"], 1);

        // Instance A mutates and bumps shared DB _meta.cacheVersion
        cache_a.notify_mutation(&db, &["models"]).await;

        tokio::time::sleep(Duration::from_millis(20)).await;
        // Instance B observes bumped _meta.cacheVersion and reloads
        let v2 = cache_b
            .get_or_load(&db, "cat", "models", Duration::from_secs(60), || async {
                Ok(json!({ "ver": 2 }))
            })
            .await
            .unwrap();
        assert_eq!(v2.value["ver"], 2);
    }

    #[tokio::test]
    async fn cache_leader_cancellation_wakes_followers_and_allows_retry() {
        let (_dir, db) = test_db().await;
        let cache = Arc::new(CacheStore::new(CacheConfig {
            version_check_interval: Duration::ZERO,
            ..Default::default()
        }));

        let c_leader = cache.clone();
        let d_leader = db.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let started_tx = started.clone();
        let leader = tokio::spawn(async move {
            c_leader
                .get_or_load(&d_leader, "bootstrap", "models", Duration::from_secs(30), || async move {
                    started_tx.notify_one();
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok(json!({ "ok": true }))
                })
                .await
        });

        started.notified().await;

        let c_follower = cache.clone();
        let d_follower = db.clone();
        let follower = tokio::spawn(async move {
            c_follower
                .get_or_load(&d_follower, "bootstrap", "models", Duration::from_secs(30), || async {
                    Ok(json!({ "should_not_run_as_follower": true }))
                })
                .await
        });

        // Give follower a moment to register on the inflight slot, then abort the leader.
        tokio::time::sleep(Duration::from_millis(15)).await;
        leader.abort();
        let _ = leader.await;

        let follower_res = tokio::time::timeout(Duration::from_secs(2), follower)
            .await
            .expect("follower must not hang when leader cancels")
            .expect("follower task join");
        assert!(follower_res.is_err(), "follower must receive error on leader cancellation");

        // Subsequent call must reload cleanly and succeed (nothing stale cached).
        let recovered = cache
            .get_or_load(&db, "bootstrap", "models", Duration::from_secs(30), || async {
                Ok(json!({ "recovered": true }))
            })
            .await
            .expect("recovery load should succeed");
        assert_eq!(recovered.value["recovered"], true);
    }

    #[tokio::test]
    async fn cache_leader_panic_does_not_poison_inflight_or_waiters() {
        let (_dir, db) = test_db().await;
        let cache = Arc::new(CacheStore::new(CacheConfig {
            version_check_interval: Duration::ZERO,
            ..Default::default()
        }));

        let c_leader = cache.clone();
        let d_leader = db.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let started_tx = started.clone();
        let leader = tokio::spawn(async move {
            c_leader
                .get_or_load(&d_leader, "bootstrap", "models", Duration::from_secs(30), || async move {
                    started_tx.notify_one();
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    panic!("simulated data_row panic");
                })
                .await
        });

        started.notified().await;

        let c_follower = cache.clone();
        let d_follower = db.clone();
        let follower = tokio::spawn(async move {
            c_follower
                .get_or_load(&d_follower, "bootstrap", "models", Duration::from_secs(30), || async {
                    Ok(json!({ "unexpected": true }))
                })
                .await
        });

        let leader_join = leader.await;
        assert!(leader_join.is_err(), "leader task panicked");

        let follower_res = tokio::time::timeout(Duration::from_secs(2), follower)
            .await
            .expect("follower must not hang after leader panic")
            .expect("follower task join");
        assert!(follower_res.is_err(), "follower must receive error on leader panic");

        // Cache mutexes and inflight map remain healthy for next load.
        let recovered = cache
            .get_or_load(&db, "bootstrap", "models", Duration::from_secs(30), || async {
                Ok(json!({ "ok": 1 }))
            })
            .await
            .expect("post-panic load should succeed");
        assert_eq!(recovered.value["ok"], 1);
    }
}

