use crate::cache::DbMetrics;
use crate::config::AppConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::pool::PoolConnection;
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteRow};
use sqlx::{Connection, Executor, PgConnection, Postgres, Row};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const LATEST_SCHEMA_VERSION: i64 = 2;

pub const EXPECTED_TABLES: &[&str] = &[
    "_meta",
    "settings",
    "providerConnections",
    "providerNodes",
    "proxyPools",
    "apiKeys",
    "combos",
    "kv",
    "usageHistory",
    "usageDaily",
    "requestDetails",
    "codebuddyAccounts",
    "codebuddyJobs",
    "ammailOtps",
];

#[derive(Clone)]
pub enum DbBackend {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

#[derive(Clone)]
pub struct Db {
    pub backend: DbBackend,
    pub metrics: Arc<DbMetrics>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbDiagnostics {
    pub driver: String,
    pub connected: bool,
    pub schema_version: i64,
    pub migrations: MigrationsInfo,
    pub tables: TablesInfo,
    pub init: InitInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationsInfo {
    pub latest: i64,
    pub pending: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TablesInfo {
    pub expected: usize,
    pub present: usize,
    pub missing: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InitInfo {
    pub ok: bool,
}

/// RAII guard for a checked-out PostgreSQL connection.
///
/// Armed by default: if dropped due to an error, async cancellation, or panic
/// before [`PgConnGuard::disarm`] is called, marks the underlying
/// `PoolConnection` with `close_on_drop()` so a partially-consumed, errored,
/// or in-transaction connection is NEVER returned to the pool or pinged on-release.
struct PgConnGuard {
    conn: Option<PoolConnection<Postgres>>,
    armed: bool,
}

impl PgConnGuard {
    fn new(conn: PoolConnection<Postgres>) -> Self {
        Self {
            conn: Some(conn),
            armed: true,
        }
    }

    fn conn_mut(&mut self) -> &mut PgConnection {
        self.conn
            .as_deref_mut()
            .expect("PgConnGuard connection already taken")
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PgConnGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(mut conn) = self.conn.take() {
                conn.close_on_drop();
            }
        }
    }
}

use std::future::Future;
use std::pin::Pin;

type PgBoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T, sqlx::Error>> + Send + 'a>>;

fn pg_raw_fetch_all<'a>(pool: &'a PgPool, sql: &'a str) -> PgBoxFut<'a, Vec<PgRow>> {
    Box::pin(async move {
        let mut guard = PgConnGuard::new(pool.acquire().await?);
        let rows = guard.conn_mut().fetch_all(sqlx::raw_sql(sql)).await?;
        if Connection::should_flush(guard.conn_mut()) {
            return Err(sqlx::Error::Protocol(
                "PostgreSQL connection has buffered writes after raw query".into(),
            ));
        }
        guard.disarm();
        Ok(rows)
    })
}

fn pg_raw_fetch_optional<'a>(pool: &'a PgPool, sql: &'a str) -> PgBoxFut<'a, Option<PgRow>> {
    Box::pin(async move {
        let rows = pg_raw_fetch_all(pool, sql).await?;
        Ok(rows.into_iter().next())
    })
}

fn pg_raw_execute<'a>(pool: &'a PgPool, sql: &'a str) -> PgBoxFut<'a, u64> {
    Box::pin(async move {
        let mut guard = PgConnGuard::new(pool.acquire().await?);
        let res = guard.conn_mut().execute(sqlx::raw_sql(sql)).await?;
        if Connection::should_flush(guard.conn_mut()) {
            return Err(sqlx::Error::Protocol(
                "PostgreSQL connection has buffered writes after raw execute".into(),
            ));
        }
        guard.disarm();
        Ok(res.rows_affected())
    })
}

/// Explicit PostgreSQL transaction guard (`BEGIN READ ONLY` or `BEGIN` .. `COMMIT`).
///
/// Transaction-mode poolers (e.g., Supavisor) pin a single backend server connection
/// across SQLx's two-step Prepare+Bind extended query protocol while inside a
/// transaction. Armed by default via `PgConnGuard`: any error, async cancellation,
/// or panic drops `PgTx` armed and closes the underlying connection instead of
/// returning it to the pool.
struct PgTx {
    guard: PgConnGuard,
}

impl PgTx {
    fn begin<'a>(pool: &'a PgPool, read_only: bool) -> PgBoxFut<'a, Self> {
        Box::pin(async move {
            let mut guard = PgConnGuard::new(pool.acquire().await?);
            let begin_sql = if read_only {
                "BEGIN READ ONLY"
            } else {
                "BEGIN"
            };
            guard.conn_mut().execute(sqlx::raw_sql(begin_sql)).await?;
            Ok(Self { guard })
        })
    }

    fn conn(&mut self) -> &mut PgConnection {
        self.guard.conn_mut()
    }

    fn commit(mut self) -> PgBoxFut<'static, ()> {
        Box::pin(async move {
            self.guard
                .conn_mut()
                .execute(sqlx::raw_sql("COMMIT"))
                .await?;
            if Connection::should_flush(self.guard.conn_mut()) {
                return Err(sqlx::Error::Protocol(
                    "PostgreSQL connection has buffered writes after COMMIT".into(),
                ));
            }
            self.guard.disarm();
            Ok(())
        })
    }
}

impl Db {
    pub fn driver_name(&self) -> &'static str {
        match &self.backend {
            DbBackend::Sqlite(_) => "sqlx-sqlite",
            DbBackend::Postgres(_) => "postgresql",
        }
    }

    pub fn metrics_snapshot(&self) -> Value {
        self.metrics.snapshot()
    }

    pub async fn connect(cfg: &AppConfig) -> Result<Self, String> {
        if let Some(ref db_url) = cfg.database_url {
            let pg_opts = sqlx::postgres::PgConnectOptions::from_str(db_url)
                .map_err(|_| "Invalid PostgreSQL connection URL".to_string())?
                .statement_cache_capacity(0);
            let max_conns: u32 = std::env::var("PG_POOL_MAX")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(8)
                .clamp(1, 32);
            let acquire_timeout_secs: u64 = std::env::var("PG_ACQUIRE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(15)
                .clamp(2, 120);
            let idle_timeout_secs: u64 = std::env::var("PG_IDLE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(60)
                .clamp(5, 3600);
            let max_lifetime_secs: u64 = std::env::var("PG_MAX_LIFETIME_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(900)
                .clamp(30, 7200);
            let pool = PgPoolOptions::new()
                .max_connections(max_conns)
                .acquire_timeout(Duration::from_secs(acquire_timeout_secs))
                .idle_timeout(Some(Duration::from_secs(idle_timeout_secs)))
                .max_lifetime(Some(Duration::from_secs(max_lifetime_secs)))
                .test_before_acquire(true)
                .after_release(|conn, _meta| {
                    Box::pin(async move { Ok(!Connection::should_flush(conn)) })
                })
                .connect_with(pg_opts)
                .await
                .map_err(|_| "Failed to connect to PostgreSQL database".to_string())?;
            let db = Db {
                backend: DbBackend::Postgres(pool),
                metrics: Arc::new(DbMetrics::default()),
            };
            db.ensure_schema().await?;
            tracing::info!(
                max_conns,
                acquire_timeout_secs,
                idle_timeout_secs,
                max_lifetime_secs,
                "DB dialect: PostgreSQL (transaction-pinned + simple-query pooler mode)"
            );
            Ok(db)
        } else {
            if let Some(parent) = cfg.sqlite_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create SQLite directory: {e}"))?;
            }
            let opts = SqliteConnectOptions::from_str(&format!(
                "sqlite://{}",
                cfg.sqlite_path.display()
            ))
            .map_err(|e| format!("Invalid SQLite path: {e}"))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
            let pool = SqlitePoolOptions::new()
                .max_connections(8)
                .acquire_timeout(Duration::from_secs(5))
                .connect_with(opts)
                .await
                .map_err(|e| format!("Failed to open SQLite database: {e}"))?;
            let db = Db {
                backend: DbBackend::Sqlite(pool),
                metrics: Arc::new(DbMetrics::default()),
            };
            db.ensure_schema().await?;
            tracing::info!(path = %cfg.sqlite_path.display(), "DB dialect: SQLite");
            Ok(db)
        }
    }

    /// Additive, non-destructive schema bootstrap matching Node's 14-table layout.
    /// Never drops or alters existing rows.
    pub async fn ensure_schema(&self) -> Result<(), String> {
        let is_pg = matches!(&self.backend, DbBackend::Postgres(_));
        let auto_inc = if is_pg {
            "SERIAL PRIMARY KEY"
        } else {
            "INTEGER PRIMARY KEY AUTOINCREMENT"
        };
        let real_type = if is_pg { "DOUBLE PRECISION" } else { "REAL" };

        let ddl: Vec<String> = vec![
            "CREATE TABLE IF NOT EXISTS _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)".into(),
            "CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK (id = 1), data TEXT NOT NULL)".into(),
            "CREATE TABLE IF NOT EXISTS providerConnections (id TEXT PRIMARY KEY, provider TEXT NOT NULL, authType TEXT NOT NULL, name TEXT, email TEXT, priority INTEGER, isActive INTEGER DEFAULT 1, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)".into(),
            "CREATE INDEX IF NOT EXISTS idx_pc_provider ON providerConnections(provider)".into(),
            "CREATE INDEX IF NOT EXISTS idx_pc_provider_active ON providerConnections(provider, isActive)".into(),
            "CREATE INDEX IF NOT EXISTS idx_pc_priority ON providerConnections(provider, priority)".into(),
            "CREATE TABLE IF NOT EXISTS providerNodes (id TEXT PRIMARY KEY, type TEXT, name TEXT, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)".into(),
            "CREATE INDEX IF NOT EXISTS idx_pn_type ON providerNodes(type)".into(),
            "CREATE TABLE IF NOT EXISTS proxyPools (id TEXT PRIMARY KEY, isActive INTEGER DEFAULT 1, testStatus TEXT, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)".into(),
            "CREATE INDEX IF NOT EXISTS idx_pp_active ON proxyPools(isActive)".into(),
            "CREATE INDEX IF NOT EXISTS idx_pp_status ON proxyPools(testStatus)".into(),
            "CREATE TABLE IF NOT EXISTS apiKeys (id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT, machineId TEXT, isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL)".into(),
            "CREATE INDEX IF NOT EXISTS idx_ak_key ON apiKeys(key)".into(),
            "CREATE TABLE IF NOT EXISTS combos (id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, kind TEXT, models TEXT NOT NULL, strategy TEXT NOT NULL DEFAULT 'priority', stepCount INTEGER NOT NULL DEFAULT 1, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)".into(),
            "CREATE INDEX IF NOT EXISTS idx_combo_name ON combos(name)".into(),
            "CREATE TABLE IF NOT EXISTS kv (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key))".into(),
            "CREATE INDEX IF NOT EXISTS idx_kv_scope ON kv(scope)".into(),
            format!("CREATE TABLE IF NOT EXISTS usageHistory (id {auto_inc}, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, apiKey TEXT, endpoint TEXT, promptTokens INTEGER DEFAULT 0, completionTokens INTEGER DEFAULT 0, cost {real_type} DEFAULT 0, status TEXT, tokens TEXT, meta TEXT)"),
            "CREATE INDEX IF NOT EXISTS idx_uh_ts ON usageHistory(timestamp DESC)".into(),
            "CREATE INDEX IF NOT EXISTS idx_uh_provider ON usageHistory(provider)".into(),
            "CREATE INDEX IF NOT EXISTS idx_uh_model ON usageHistory(model)".into(),
            "CREATE INDEX IF NOT EXISTS idx_uh_conn ON usageHistory(connectionId)".into(),
            "CREATE TABLE IF NOT EXISTS usageDaily (dateKey TEXT PRIMARY KEY, data TEXT NOT NULL)".into(),
            "CREATE TABLE IF NOT EXISTS requestDetails (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, status TEXT, data TEXT NOT NULL)".into(),
            "CREATE INDEX IF NOT EXISTS idx_rd_ts ON requestDetails(timestamp DESC)".into(),
            "CREATE INDEX IF NOT EXISTS idx_rd_provider ON requestDetails(provider)".into(),
            "CREATE INDEX IF NOT EXISTS idx_rd_model ON requestDetails(model)".into(),
            "CREATE INDEX IF NOT EXISTS idx_rd_conn ON requestDetails(connectionId)".into(),
            format!("CREATE TABLE IF NOT EXISTS codebuddyAccounts (id {auto_inc}, email TEXT NOT NULL, password TEXT NOT NULL, profileDir TEXT, ammailAlias TEXT, signupMethod TEXT DEFAULT 'google', apiKey TEXT, apiKeyStatus TEXT DEFAULT 'pending', lastError TEXT, lastRunAt INTEGER, createdAt TEXT NOT NULL, provider TEXT DEFAULT 'codebuddy', canvaEnrolled INTEGER DEFAULT 0, UNIQUE(email, provider))"),
            "CREATE INDEX IF NOT EXISTS idx_cba_email ON codebuddyAccounts(email)".into(),
            "CREATE TABLE IF NOT EXISTS codebuddyJobs (id TEXT PRIMARY KEY, type TEXT NOT NULL, status TEXT DEFAULT 'queued', count INTEGER DEFAULT 0, completed INTEGER DEFAULT 0, success INTEGER DEFAULT 0, failed INTEGER DEFAULT 0, progress INTEGER DEFAULT 0, resultsJson TEXT NOT NULL DEFAULT '[]', createdAt TEXT NOT NULL, startedAt INTEGER, finishedAt INTEGER)".into(),
            format!("CREATE TABLE IF NOT EXISTS ammailOtps (id {auto_inc}, address TEXT NOT NULL, alias TEXT NOT NULL, domain TEXT, sender TEXT, subject TEXT, otpCode TEXT, verifyUrl TEXT, bodyText TEXT, bodyHtml TEXT, messageShortId TEXT, rawEventJson TEXT, receivedAt INTEGER NOT NULL, usedAt INTEGER DEFAULT 0)"),
            "CREATE INDEX IF NOT EXISTS idx_ammail_otps_address_received ON ammailOtps(address, receivedAt DESC)".into(),
            "CREATE INDEX IF NOT EXISTS idx_ammail_otps_used ON ammailOtps(usedAt, receivedAt DESC)".into(),
        ];

        match &self.backend {
            DbBackend::Sqlite(pool) => {
                for stmt in &ddl {
                    sqlx::query(stmt)
                        .execute(pool)
                        .await
                        .map_err(|e| format!("SQLite schema error: {e}"))?;
                }
                let ver: Option<(String,)> =
                    sqlx::query_as("SELECT value FROM _meta WHERE key = 'schemaVersion'")
                        .fetch_optional(pool)
                        .await
                        .map_err(|e| e.to_string())?;
                if ver.is_none() {
                    sqlx::query(
                        "INSERT INTO _meta(key, value) VALUES('schemaVersion', ?1) ON CONFLICT(key) DO NOTHING",
                    )
                    .bind(LATEST_SCHEMA_VERSION.to_string())
                    .execute(pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
            }
            DbBackend::Postgres(pool) => {
                for (idx, stmt) in ddl.iter().enumerate() {
                    pg_raw_execute(pool, stmt).await.map_err(|e| {
                        let code = e
                            .as_database_error()
                            .and_then(|d| d.code())
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|| "unknown".to_string());
                        let head: String = stmt.chars().take(64).collect();
                        format!("PostgreSQL schema initialization error at stmt[{idx}] (code={code}, stmt={head}...)")
                    })?;
                }
                let ver_row = pg_raw_fetch_optional(
                    pool,
                    "SELECT value FROM _meta WHERE key = 'schemaVersion'",
                )
                .await
                .map_err(|e| {
                    let code = e
                        .as_database_error()
                        .and_then(|d| d.code())
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|| "unknown".to_string());
                    let msg = e
                        .as_database_error()
                        .map(|d| d.message().to_string())
                        .unwrap_or_else(|| "db_error".to_string());
                    format!("PostgreSQL meta read error (code={code}, msg={msg})")
                })?;
                let ver: Option<String> = ver_row.and_then(|row| row.try_get::<String, _>(0).ok());
                if ver.is_none() {
                    let version_val = LATEST_SCHEMA_VERSION.to_string();
                    let res: Result<(), sqlx::Error> = async {
                        let mut tx = PgTx::begin(pool, false).await?;
                        sqlx::query(
                            "INSERT INTO _meta(key, value) VALUES('schemaVersion', $1) ON CONFLICT(key) DO NOTHING",
                        )
                        .bind(&version_val)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                        tx.commit().await
                    }
                    .await;
                    res.map_err(|e| {
                        let code = e
                            .as_database_error()
                            .and_then(|d| d.code())
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|| "unknown".to_string());
                        format!("PostgreSQL meta write error (code={code})")
                    })?;
                }
            }
        }
        Ok(())
    }

    pub async fn diagnostics(&self) -> DbDiagnostics {
        let mut diag = DbDiagnostics {
            driver: self.driver_name().to_string(),
            connected: false,
            schema_version: 0,
            migrations: MigrationsInfo {
                latest: LATEST_SCHEMA_VERSION,
                pending: 0,
            },
            tables: TablesInfo {
                expected: EXPECTED_TABLES.len(),
                present: 0,
                missing: vec![],
            },
            init: InitInfo { ok: false },
            error: None,
        };

        let result: Result<(i64, Vec<String>), String> = async {
            match &self.backend {
                DbBackend::Sqlite(pool) => {
                    let ver: i64 = sqlx::query_scalar::<_, String>(
                        "SELECT value FROM _meta WHERE key = 'schemaVersion'",
                    )
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                    let rows: Vec<String> =
                        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                            .fetch_all(pool)
                            .await
                            .map_err(|e| e.to_string())?;
                    Ok((ver, rows))
                }
                DbBackend::Postgres(pool) => {
                    let ver_row = pg_raw_fetch_optional(
                        pool,
                        "SELECT value FROM _meta WHERE key = 'schemaVersion'",
                    )
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "diagnostics version postgres error");
                        "db error".to_string()
                    })?;
                    let ver: i64 = ver_row
                        .and_then(|row| row.try_get::<String, _>(0).ok())
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let rows: Vec<String> = pg_raw_fetch_all(
                        pool,
                        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = current_schema()",
                    )
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "diagnostics tables postgres error");
                        "db error".to_string()
                    })?
                    .into_iter()
                    .filter_map(|row| row.try_get::<String, _>(0).ok())
                    .collect();
                    Ok((ver, rows))
                }
            }
        }
        .await;

        match result {
            Ok((ver, names)) => {
                diag.connected = true;
                diag.schema_version = ver;
                diag.migrations.pending = if ver < LATEST_SCHEMA_VERSION {
                    LATEST_SCHEMA_VERSION - ver
                } else {
                    0
                };
                let set: std::collections::HashSet<String> =
                    names.into_iter().map(|n| n.to_lowercase()).collect();
                let missing: Vec<String> = EXPECTED_TABLES
                    .iter()
                    .filter(|t| !set.contains(&t.to_lowercase()))
                    .map(|t| t.to_string())
                    .collect();
                diag.tables.present = EXPECTED_TABLES.len() - missing.len();
                diag.init.ok = missing.is_empty() && diag.migrations.pending == 0;
                diag.tables.missing = missing;
            }
            Err(_) => {
                diag.connected = false;
                diag.init.ok = false;
                diag.error =
                    Some("Database initialization failed. Check server logs.".to_string());
            }
        }
        diag
    }

    // ─── Multi-Instance Cache Version (_meta.cacheVersion) ─────────────────

    pub async fn get_cache_version(&self) -> Result<u64, String> {
        let t0 = Instant::now();
        self.metrics.record_version_check();
        let raw: Option<String> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query_scalar("SELECT value FROM _meta WHERE key = 'cacheVersion'")
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| {
                        self.metrics.record_error();
                        e.to_string()
                    })?
            }
            DbBackend::Postgres(pool) => pg_raw_fetch_optional(
                pool,
                "SELECT value FROM _meta WHERE key = 'cacheVersion'",
            )
            .await
            .map_err(|e| {
                self.metrics.record_error();
                tracing::warn!(error = %e, "get_cache_version postgres error");
                "Database read error".to_string()
            })?
            .and_then(|row| row.try_get::<String, _>(0).ok()),
        };
        let bytes = raw.as_ref().map(|s| s.len()).unwrap_or(0);
        self.metrics
            .record_read(usize::from(raw.is_some()), bytes, t0.elapsed());
        Ok(raw.and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0))
    }

    pub async fn bump_cache_version(&self) -> Result<u64, String> {
        self.metrics.record_write();
        let raw: String = match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query_scalar(
                    "INSERT INTO _meta(key, value) VALUES('cacheVersion', '1') \
                     ON CONFLICT(key) DO UPDATE SET value = CAST(COALESCE(NULLIF(CAST(_meta.value AS INTEGER), 0), 0) + 1 AS TEXT) \
                     RETURNING value",
                )
                .fetch_one(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?
            }
            DbBackend::Postgres(pool) => {
                let row = pg_raw_fetch_optional(
                    pool,
                    "INSERT INTO _meta(key, value) VALUES('cacheVersion', '1') \
                     ON CONFLICT(key) DO UPDATE SET value = CAST((CASE WHEN _meta.value ~ '^[0-9]+$' THEN _meta.value::BIGINT ELSE 0 END) + 1 AS TEXT) \
                     RETURNING value",
                )
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "bump_cache_version postgres error");
                    "Database write error".to_string()
                })?;
                row.and_then(|r| r.try_get::<String, _>(0).ok())
                    .unwrap_or_else(|| "1".to_string())
            }
        };
        Ok(raw.trim().parse::<u64>().unwrap_or(1))
    }

    // ─── Settings ──────────────────────────────────────────────────────────

    pub async fn get_settings(&self) -> Result<Value, String> {
        let t0 = Instant::now();
        let raw: Option<String> = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query_scalar("SELECT data FROM settings WHERE id = 1")
                .fetch_optional(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?,
            DbBackend::Postgres(pool) => {
                pg_raw_fetch_optional(pool, "SELECT data FROM settings WHERE id = 1")
                    .await
                    .map_err(|e| {
                        self.metrics.record_error();
                        tracing::warn!(error = %e, "get_settings postgres error");
                        "Database read error".to_string()
                    })?
                    .and_then(|row| row.try_get::<String, _>(0).ok())
            }
        };
        let bytes = raw.as_ref().map(|s| s.len()).unwrap_or(0);
        self.metrics
            .record_read(usize::from(raw.is_some()), bytes, t0.elapsed());
        Ok(raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({})))
    }

    pub async fn save_settings(&self, data: &Value) -> Result<(), String> {
        self.metrics.record_write();
        let serialized = serde_json::to_string(data).map_err(|e| e.to_string())?;
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO settings(id, data) VALUES(1, ?1) ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                )
                .bind(&serialized)
                .execute(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query(
                        "INSERT INTO settings(id, data) VALUES(1, $1) ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                    )
                    .bind(&serialized)
                    .persistent(false)
                    .execute(tx.conn())
                    .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "save_settings postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    // ─── KV Store ──────────────────────────────────────────────────────────

    pub async fn kv_get_all(&self, scope: &str) -> Result<Vec<(String, Value)>, String> {
        let t0 = Instant::now();
        let rows: Vec<(String, String)> = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query_as("SELECT key, value FROM kv WHERE scope = ?1")
                .bind(scope)
                .fetch_all(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?,
            DbBackend::Postgres(pool) => {
                let res: Result<Vec<(String, String)>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let out = sqlx::query_as::<_, (String, String)>(
                        "SELECT key, value FROM kv WHERE scope = $1",
                    )
                    .bind(scope)
                    .persistent(false)
                    .fetch_all(tx.conn())
                    .await?;
                    tx.commit().await?;
                    Ok(out)
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_get_all postgres error");
                    "Database read error".to_string()
                })?
            }
        };
        let bytes: usize = rows.iter().map(|(k, v)| k.len() + v.len()).sum();
        self.metrics.record_read(rows.len(), bytes, t0.elapsed());
        Ok(rows
            .into_iter()
            .map(|(k, v)| (k, serde_json::from_str(&v).unwrap_or(Value::String(v))))
            .collect())
    }

    pub async fn kv_get_by_keys(
        &self,
        scope: &str,
        keys: &[String],
    ) -> Result<HashMap<String, Value>, String> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return Ok(out);
        }
        for chunk in keys.chunks(200) {
            let t0 = Instant::now();
            let rows: Vec<(String, String)> = match &self.backend {
                DbBackend::Sqlite(pool) => {
                    let placeholders: Vec<String> =
                        (0..chunk.len()).map(|i| format!("?{}", i + 2)).collect();
                    let sql = format!(
                        "SELECT key, value FROM kv WHERE scope = ?1 AND key IN ({})",
                        placeholders.join(",")
                    );
                    let mut q = sqlx::query_as::<_, (String, String)>(&sql).bind(scope);
                    for k in chunk {
                        q = q.bind(k);
                    }
                    q.fetch_all(pool).await.map_err(|e| {
                        self.metrics.record_error();
                        e.to_string()
                    })?
                }
                DbBackend::Postgres(pool) => {
                    let placeholders: Vec<String> =
                        (0..chunk.len()).map(|i| format!("${}", i + 2)).collect();
                    let sql = format!(
                        "SELECT key, value FROM kv WHERE scope = $1 AND key IN ({})",
                        placeholders.join(",")
                    );
                    let res: Result<Vec<(String, String)>, sqlx::Error> = async {
                        let mut tx = PgTx::begin(pool, true).await?;
                        let mut q = sqlx::query_as::<_, (String, String)>(&sql)
                            .bind(scope)
                            .persistent(false);
                        for k in chunk {
                            q = q.bind(k);
                        }
                        let out = q.fetch_all(tx.conn()).await?;
                        tx.commit().await?;
                        Ok(out)
                    }
                    .await;
                    res.map_err(|e| {
                        self.metrics.record_error();
                        tracing::warn!(error = %e, "kv_get_by_keys postgres error");
                        "Database read error".to_string()
                    })?
                }
            };
            let bytes: usize = rows.iter().map(|(k, v)| k.len() + v.len()).sum();
            self.metrics.record_read(rows.len(), bytes, t0.elapsed());
            for (k, v) in rows {
                let parsed = serde_json::from_str(&v).unwrap_or(Value::String(v));
                out.insert(k, parsed);
            }
        }
        Ok(out)
    }

    pub async fn kv_get_scopes(
        &self,
        scopes: &[&str],
    ) -> Result<std::collections::HashMap<String, Vec<(String, Value)>>, String> {
        let mut out: std::collections::HashMap<String, Vec<(String, Value)>> =
            std::collections::HashMap::new();
        if scopes.is_empty() {
            return Ok(out);
        }
        let t0 = Instant::now();
        let rows: Vec<(String, String, String)> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let placeholders: Vec<String> =
                    (1..=scopes.len()).map(|i| format!("?{i}")).collect();
                let sql = format!(
                    "SELECT scope, key, value FROM kv WHERE scope IN ({})",
                    placeholders.join(",")
                );
                let mut q = sqlx::query_as::<_, (String, String, String)>(&sql);
                for s in scopes {
                    q = q.bind(*s);
                }
                q.fetch_all(pool).await.map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?
            }
            DbBackend::Postgres(pool) => {
                let placeholders: Vec<String> =
                    (1..=scopes.len()).map(|i| format!("${i}")).collect();
                let sql = format!(
                    "SELECT scope, key, value FROM kv WHERE scope IN ({})",
                    placeholders.join(",")
                );
                let res: Result<Vec<(String, String, String)>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let mut q =
                        sqlx::query_as::<_, (String, String, String)>(&sql).persistent(false);
                    for s in scopes {
                        q = q.bind(*s);
                    }
                    let out = q.fetch_all(tx.conn()).await?;
                    tx.commit().await?;
                    Ok(out)
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_get_scopes postgres error");
                    "Database read error".to_string()
                })?
            }
        };
        let bytes: usize = rows.iter().map(|(s, k, v)| s.len() + k.len() + v.len()).sum();
        self.metrics.record_read(rows.len(), bytes, t0.elapsed());
        for (scope, key, val) in rows {
            let parsed = serde_json::from_str(&val).unwrap_or(Value::String(val));
            out.entry(scope).or_default().push((key, parsed));
        }
        Ok(out)
    }

    pub async fn kv_get(&self, scope: &str, key: &str) -> Result<Option<Value>, String> {
        let t0 = Instant::now();
        let raw: Option<String> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query_scalar("SELECT value FROM kv WHERE scope = ?1 AND key = ?2")
                    .bind(scope)
                    .bind(key)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| {
                        self.metrics.record_error();
                        e.to_string()
                    })?
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Option<String>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let out = sqlx::query_scalar(
                        "SELECT value FROM kv WHERE scope = $1 AND key = $2",
                    )
                    .bind(scope)
                    .bind(key)
                    .persistent(false)
                    .fetch_optional(tx.conn())
                    .await?;
                    tx.commit().await?;
                    Ok(out)
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_get postgres error");
                    "Database read error".to_string()
                })?
            }
        };
        let bytes = raw.as_ref().map(|s| s.len()).unwrap_or(0);
        self.metrics
            .record_read(usize::from(raw.is_some()), bytes, t0.elapsed());
        Ok(raw.map(|v| serde_json::from_str(&v).unwrap_or(Value::String(v))))
    }

    pub async fn kv_set(&self, scope: &str, key: &str, value: &Value) -> Result<(), String> {
        self.metrics.record_write();
        let serialized = serde_json::to_string(value).map_err(|e| e.to_string())?;
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO kv(scope, key, value) VALUES(?1, ?2, ?3) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                )
                .bind(scope)
                .bind(key)
                .bind(&serialized)
                .execute(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query(
                        "INSERT INTO kv(scope, key, value) VALUES($1, $2, $3) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                    )
                    .bind(scope)
                    .bind(key)
                    .bind(&serialized)
                    .persistent(false)
                    .execute(tx.conn())
                    .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_set postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn kv_delete(&self, scope: &str, key: &str) -> Result<bool, String> {
        self.metrics.record_write();
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM kv WHERE scope = ?1 AND key = ?2")
                .bind(scope)
                .bind(key)
                .execute(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?
                .rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let res = sqlx::query("DELETE FROM kv WHERE scope = $1 AND key = $2")
                        .bind(scope)
                        .bind(key)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(res.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_delete postgres error");
                    "Database delete error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    /// Persist multiple KV entries in a single transaction to minimize DB round-trips
    /// during batch test result flushing on both SQLite and PostgreSQL/Supavisor.
    pub async fn kv_set_many(&self, scope: &str, entries: &[(String, Value)]) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        self.metrics.record_write();
        let mut encoded = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            let s = serde_json::to_string(v).map_err(|e| e.to_string())?;
            encoded.push((k.as_str(), s));
        }

        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let mut tx = pool.begin().await.map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?;
                for (key, serialized) in &encoded {
                    sqlx::query(
                        "INSERT INTO kv(scope, key, value) VALUES(?1, ?2, ?3) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                    )
                    .bind(scope)
                    .bind(key)
                    .bind(serialized)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| {
                        self.metrics.record_error();
                        e.to_string()
                    })?;
                }
                tx.commit().await.map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    for (key, serialized) in &encoded {
                        sqlx::query(
                            "INSERT INTO kv(scope, key, value) VALUES($1, $2, $3) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                        )
                        .bind(scope)
                        .bind(key)
                        .bind(serialized)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    }
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_set_many postgres error");
                    "Database batch write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn kv_delete_scope(&self, scope: &str) -> Result<u64, String> {
        self.metrics.record_write();
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM kv WHERE scope = ?1")
                .bind(scope)
                .execute(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?
                .rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("DELETE FROM kv WHERE scope = $1")
                        .bind(scope)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "kv_delete_scope postgres error");
                    "Database scope delete error".to_string()
                })?
            }
        };
        Ok(affected)
    }

    // ─── API Keys ──────────────────────────────────────────────────────────

    pub async fn list_api_keys(&self) -> Result<Vec<Value>, String> {
        let sql = "SELECT id, key, name, machineId AS machine_id, isActive AS is_active, createdAt AS created_at FROM apiKeys ORDER BY createdAt ASC";
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query(sql).fetch_all(pool).await.map_err(|e| e.to_string())?;
                Ok(rows.into_iter().map(sqlite_row_to_api_key).collect())
            }
            DbBackend::Postgres(pool) => {
                let rows = pg_raw_fetch_all(pool, sql).await.map_err(|e| {
                    tracing::warn!(error = %e, "list_api_keys postgres error");
                    "Database read error".to_string()
                })?;
                Ok(rows.into_iter().map(pg_row_to_api_key).collect())
            }
        }
    }

    pub async fn get_api_key_by_id(&self, id: &str) -> Result<Option<Value>, String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query("SELECT id, key, name, machineId AS machine_id, isActive AS is_active, createdAt AS created_at FROM apiKeys WHERE id = ?1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(row.map(sqlite_row_to_api_key))
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Option<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query("SELECT id, key, name, machineId AS machine_id, isActive AS is_active, createdAt AS created_at FROM apiKeys WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .fetch_optional(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    tracing::warn!(error = %e, "get_api_key_by_id postgres error");
                    "Database read error".to_string()
                })?;
                Ok(row.map(pg_row_to_api_key))
            }
        }
    }

    pub async fn insert_api_key(&self, id: &str, key: &str, name: &str, machine_id: &str, created_at: &str) -> Result<(), String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO apiKeys(id, key, name, machineId, isActive, createdAt) VALUES(?1, ?2, ?3, ?4, 1, ?5)")
                    .bind(id).bind(key).bind(name).bind(machine_id).bind(created_at)
                    .execute(pool).await.map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("INSERT INTO apiKeys(id, key, name, machineId, isActive, createdAt) VALUES($1, $2, $3, $4, 1, $5)")
                        .bind(id)
                        .bind(key)
                        .bind(name)
                        .bind(machine_id)
                        .bind(created_at)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "insert_api_key postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn update_api_key(&self, id: &str, name: &str, is_active: bool) -> Result<bool, String> {
        let active: i64 = if is_active { 1 } else { 0 };
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("UPDATE apiKeys SET name = ?1, isActive = ?2 WHERE id = ?3")
                .bind(name).bind(active).bind(id).execute(pool).await.map_err(|e| e.to_string())?.rows_affected(),
            DbBackend::Postgres(pool) => {
                let active_i32 = active as i32;
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("UPDATE apiKeys SET name = $1, isActive = $2 WHERE id = $3")
                        .bind(name)
                        .bind(active_i32)
                        .bind(id)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "update_api_key postgres error");
                    "Database write error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    pub async fn delete_api_key(&self, id: &str) -> Result<bool, String> {
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM apiKeys WHERE id = ?1").bind(id).execute(pool).await.map_err(|e| e.to_string())?.rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("DELETE FROM apiKeys WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_api_key postgres error");
                    "Database delete error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    pub async fn validate_api_key(&self, key: &str) -> Result<bool, String> {
        let t0 = Instant::now();
        let row: Option<i64> = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query_scalar("SELECT isActive FROM apiKeys WHERE key = ?1")
                .bind(key)
                .fetch_optional(pool)
                .await
                .map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?,
            DbBackend::Postgres(pool) => {
                let res: Result<Option<i32>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let r = sqlx::query_scalar::<_, i32>("SELECT isActive FROM apiKeys WHERE key = $1")
                        .bind(key)
                        .persistent(false)
                        .fetch_optional(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r)
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "validate_api_key postgres error");
                    "Database read error".to_string()
                })?
                .map(|v| v as i64)
            }
        };
        self.metrics.record_read(usize::from(row.is_some()), 8, t0.elapsed());
        Ok(row == Some(1))
    }

    // ─── Provider Connections ──────────────────────────────────────────────

    pub async fn list_connections(&self) -> Result<Vec<Value>, String> {
        let t0 = Instant::now();
        let sql = "SELECT id, provider, authType AS auth_type, name, email, priority, isActive AS is_active, data, createdAt AS created_at, updatedAt AS updated_at FROM providerConnections ORDER BY COALESCE(priority, 999999) ASC, createdAt ASC";
        let out: Vec<Value> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query(sql).fetch_all(pool).await.map_err(|e| {
                    self.metrics.record_error();
                    e.to_string()
                })?;
                rows.into_iter().map(sqlite_row_to_connection).collect()
            }
            DbBackend::Postgres(pool) => {
                let rows = pg_raw_fetch_all(pool, sql).await.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "list_connections postgres error");
                    "Database read error".to_string()
                })?;
                rows.into_iter().map(pg_row_to_connection).collect()
            }
        };
        let approx_bytes: usize = out.iter().map(|v| v.to_string().len()).sum();
        self.metrics.record_read(out.len(), approx_bytes, t0.elapsed());
        Ok(out)
    }

    pub async fn get_connection_by_id(&self, id: &str) -> Result<Option<Value>, String> {
        let t0 = Instant::now();
        let res = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query("SELECT id, provider, authType AS auth_type, name, email, priority, isActive AS is_active, data, createdAt AS created_at, updatedAt AS updated_at FROM providerConnections WHERE id = ?1")
                    .bind(id).fetch_optional(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?;
                row.map(sqlite_row_to_connection)
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Option<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query("SELECT id, provider, authType AS auth_type, name, email, priority, isActive AS is_active, data, createdAt AS created_at, updatedAt AS updated_at FROM providerConnections WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .fetch_optional(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "get_connection_by_id postgres error");
                    "Database read error".to_string()
                })?;
                row.map(pg_row_to_connection)
            }
        };
        let approx_bytes = res.as_ref().map(|v| v.to_string().len()).unwrap_or(0);
        self.metrics.record_read(usize::from(res.is_some()), approx_bytes, t0.elapsed());
        Ok(res)
    }

    pub async fn upsert_connection(&self, conn: &Value) -> Result<(), String> {
        self.metrics.record_write();
        let id = conn.get("id").and_then(|v| v.as_str()).unwrap_or_default();
        let provider = conn.get("provider").and_then(|v| v.as_str()).unwrap_or_default();
        let auth_type = conn.get("authType").and_then(|v| v.as_str()).unwrap_or("apikey");
        let name = conn.get("name").and_then(|v| v.as_str());
        let email = conn.get("email").and_then(|v| v.as_str());
        let priority = conn.get("priority").and_then(|v| v.as_i64());
        let is_active: i64 = if conn.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true) { 1 } else { 0 };
        let created_at = conn.get("createdAt").and_then(|v| v.as_str()).unwrap_or_default();
        let updated_at = conn.get("updatedAt").and_then(|v| v.as_str()).unwrap_or_default();
        let mut data_obj = conn.clone();
        if let Some(m) = data_obj.as_object_mut() {
            for k in ["id", "provider", "authType", "name", "email", "priority", "isActive", "createdAt", "updatedAt"] {
                m.remove(k);
            }
        }
        let data = serde_json::to_string(&data_obj).map_err(|e| e.to_string())?;

        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO providerConnections(id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(id) DO UPDATE SET provider=excluded.provider, authType=excluded.authType, name=excluded.name, email=excluded.email, priority=excluded.priority, isActive=excluded.isActive, data=excluded.data, updatedAt=excluded.updatedAt")
                    .bind(id).bind(provider).bind(auth_type).bind(name).bind(email).bind(priority).bind(is_active).bind(&data).bind(created_at).bind(updated_at)
                    .execute(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?;
            }
            DbBackend::Postgres(pool) => {
                let priority_i32 = priority.map(|v| v as i32);
                let is_active_i32 = is_active as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("INSERT INTO providerConnections(id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(id) DO UPDATE SET provider=excluded.provider, authType=excluded.authType, name=excluded.name, email=excluded.email, priority=excluded.priority, isActive=excluded.isActive, data=excluded.data, updatedAt=excluded.updatedAt")
                        .bind(id)
                        .bind(provider)
                        .bind(auth_type)
                        .bind(name)
                        .bind(email)
                        .bind(priority_i32)
                        .bind(is_active_i32)
                        .bind(&data)
                        .bind(created_at)
                        .bind(updated_at)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "upsert_connection postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn delete_connection(&self, id: &str) -> Result<bool, String> {
        self.metrics.record_write();
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM providerConnections WHERE id = ?1").bind(id).execute(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?.rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("DELETE FROM providerConnections WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "delete_connection postgres error");
                    "Database delete error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    // ─── Provider Nodes ────────────────────────────────────────────────────

    pub async fn list_provider_nodes(&self) -> Result<Vec<Value>, String> {
        let t0 = Instant::now();
        let sql = "SELECT id, type, name, data, createdAt AS created_at, updatedAt AS updated_at FROM providerNodes ORDER BY createdAt ASC";
        let out: Vec<Value> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query(sql).fetch_all(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?;
                rows.into_iter().map(sqlite_row_to_node).collect()
            }
            DbBackend::Postgres(pool) => {
                let rows = pg_raw_fetch_all(pool, sql).await.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "list_provider_nodes postgres error");
                    "Database read error".to_string()
                })?;
                rows.into_iter().map(pg_row_to_node).collect()
            }
        };
        let approx_bytes: usize = out.iter().map(|v| v.to_string().len()).sum();
        self.metrics.record_read(out.len(), approx_bytes, t0.elapsed());
        Ok(out)
    }

    pub async fn get_provider_node_by_id(&self, id: &str) -> Result<Option<Value>, String> {
        let t0 = Instant::now();
        let res = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query("SELECT id, type, name, data, createdAt AS created_at, updatedAt AS updated_at FROM providerNodes WHERE id = ?1")
                    .bind(id).fetch_optional(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?;
                row.map(sqlite_row_to_node)
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Option<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query("SELECT id, type, name, data, createdAt AS created_at, updatedAt AS updated_at FROM providerNodes WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .fetch_optional(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "get_provider_node_by_id postgres error");
                    "Database read error".to_string()
                })?;
                row.map(pg_row_to_node)
            }
        };
        let approx_bytes = res.as_ref().map(|v| v.to_string().len()).unwrap_or(0);
        self.metrics.record_read(usize::from(res.is_some()), approx_bytes, t0.elapsed());
        Ok(res)
    }

    pub async fn upsert_provider_node(&self, node: &Value) -> Result<(), String> {
        self.metrics.record_write();
        let id = node.get("id").and_then(|v| v.as_str()).unwrap_or_default();
        let node_type = node.get("type").and_then(|v| v.as_str()).unwrap_or("openai-compatible");
        let name = node.get("name").and_then(|v| v.as_str()).unwrap_or_default();
        let created_at = node.get("createdAt").and_then(|v| v.as_str()).unwrap_or_default();
        let updated_at = node.get("updatedAt").and_then(|v| v.as_str()).unwrap_or_default();
        let mut data_obj = node.clone();
        if let Some(m) = data_obj.as_object_mut() {
            for k in ["id", "type", "name", "createdAt", "updatedAt"] {
                m.remove(k);
            }
        }
        let data = serde_json::to_string(&data_obj).map_err(|e| e.to_string())?;
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO providerNodes(id, type, name, data, createdAt, updatedAt) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO UPDATE SET type=excluded.type, name=excluded.name, data=excluded.data, updatedAt=excluded.updatedAt")
                    .bind(id).bind(node_type).bind(name).bind(&data).bind(created_at).bind(updated_at)
                    .execute(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("INSERT INTO providerNodes(id, type, name, data, createdAt, updatedAt) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(id) DO UPDATE SET type=excluded.type, name=excluded.name, data=excluded.data, updatedAt=excluded.updatedAt")
                        .bind(id)
                        .bind(node_type)
                        .bind(name)
                        .bind(&data)
                        .bind(created_at)
                        .bind(updated_at)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "upsert_provider_node postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn delete_provider_node(&self, id: &str) -> Result<bool, String> {
        self.metrics.record_write();
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM providerNodes WHERE id = ?1").bind(id).execute(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?.rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("DELETE FROM providerNodes WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "delete_provider_node postgres error");
                    "Database delete error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    // ─── Combos ────────────────────────────────────────────────────────────

    pub async fn list_combos(&self) -> Result<Vec<Value>, String> {
        let t0 = Instant::now();
        let sql = "SELECT id, name, kind, models, strategy, stepCount AS step_count, createdAt AS created_at, updatedAt AS updated_at FROM combos ORDER BY createdAt ASC";
        let out: Vec<Value> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query(sql).fetch_all(pool).await.map_err(|e| { self.metrics.record_error(); e.to_string() })?;
                rows.into_iter().map(sqlite_row_to_combo).collect()
            }
            DbBackend::Postgres(pool) => {
                let rows = pg_raw_fetch_all(pool, sql).await.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "list_combos postgres error");
                    "Database read error".to_string()
                })?;
                rows.into_iter().map(pg_row_to_combo).collect()
            }
        };
        let approx_bytes: usize = out.iter().map(|v| v.to_string().len()).sum();
        self.metrics.record_read(out.len(), approx_bytes, t0.elapsed());
        Ok(out)
    }

    pub async fn get_combo_by_id(&self, id: &str) -> Result<Option<Value>, String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query("SELECT id, name, kind, models, strategy, stepCount AS step_count, createdAt AS created_at, updatedAt AS updated_at FROM combos WHERE id = ?1")
                    .bind(id).fetch_optional(pool).await.map_err(|e| e.to_string())?;
                Ok(row.map(sqlite_row_to_combo))
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Option<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query("SELECT id, name, kind, models, strategy, stepCount AS step_count, createdAt AS created_at, updatedAt AS updated_at FROM combos WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .fetch_optional(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    tracing::warn!(error = %e, "get_combo_by_id postgres error");
                    "Database read error".to_string()
                })?;
                Ok(row.map(pg_row_to_combo))
            }
        }
    }

    pub async fn get_combo_by_name(&self, name: &str) -> Result<Option<Value>, String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query("SELECT id, name, kind, models, strategy, stepCount AS step_count, createdAt AS created_at, updatedAt AS updated_at FROM combos WHERE name = ?1")
                    .bind(name).fetch_optional(pool).await.map_err(|e| e.to_string())?;
                Ok(row.map(sqlite_row_to_combo))
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Option<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query("SELECT id, name, kind, models, strategy, stepCount AS step_count, createdAt AS created_at, updatedAt AS updated_at FROM combos WHERE name = $1")
                        .bind(name)
                        .persistent(false)
                        .fetch_optional(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    tracing::warn!(error = %e, "get_combo_by_name postgres error");
                    "Database read error".to_string()
                })?;
                Ok(row.map(pg_row_to_combo))
            }
        }
    }

    pub async fn upsert_combo(&self, combo: &Value) -> Result<(), String> {
        let id = combo.get("id").and_then(|v| v.as_str()).unwrap_or_default();
        let name = combo.get("name").and_then(|v| v.as_str()).unwrap_or_default();
        let kind = combo.get("kind").and_then(|v| v.as_str());
        let models = serde_json::to_string(combo.get("models").unwrap_or(&json!([]))).map_err(|e| e.to_string())?;
        let strategy = combo.get("strategy").and_then(|v| v.as_str()).unwrap_or("priority");
        let step_count = combo.get("stepCount").and_then(|v| v.as_i64()).unwrap_or(1).max(1);
        let created_at = combo.get("createdAt").and_then(|v| v.as_str()).unwrap_or_default();
        let updated_at = combo.get("updatedAt").and_then(|v| v.as_str()).unwrap_or_default();

        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO combos(id, name, kind, models, strategy, stepCount, createdAt, updatedAt) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, models=excluded.models, strategy=excluded.strategy, stepCount=excluded.stepCount, updatedAt=excluded.updatedAt")
                    .bind(id).bind(name).bind(kind).bind(&models).bind(strategy).bind(step_count).bind(created_at).bind(updated_at)
                    .execute(pool).await.map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let step_i32 = step_count as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("INSERT INTO combos(id, name, kind, models, strategy, stepCount, createdAt, updatedAt) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, models=excluded.models, strategy=excluded.strategy, stepCount=excluded.stepCount, updatedAt=excluded.updatedAt")
                        .bind(id)
                        .bind(name)
                        .bind(kind)
                        .bind(&models)
                        .bind(strategy)
                        .bind(step_i32)
                        .bind(created_at)
                        .bind(updated_at)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "upsert_combo postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn delete_combo(&self, id: &str) -> Result<bool, String> {
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM combos WHERE id = ?1").bind(id).execute(pool).await.map_err(|e| e.to_string())?.rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("DELETE FROM combos WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_combo postgres error");
                    "Database delete error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    // ─── Usage History & Request Details ───────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub async fn record_usage(
        &self,
        timestamp: &str,
        provider: &str,
        model: &str,
        connection_id: Option<&str>,
        api_key: Option<&str>,
        endpoint: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
        cost: f64,
        status: &str,
        tokens_json: &str,
        meta_json: &str,
    ) -> Result<(), String> {
        // Never persist raw API keys in usage logs — store masked prefix only.
        let masked_key = api_key.map(|k| {
            if k.len() > 10 {
                format!("{}...{}", &k[..6], &k[k.len() - 4..])
            } else {
                "***".to_string()
            }
        });
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO usageHistory(timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens, meta) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")
                    .bind(timestamp).bind(provider).bind(model).bind(connection_id).bind(masked_key.as_deref()).bind(endpoint)
                    .bind(prompt_tokens).bind(completion_tokens).bind(cost).bind(status).bind(tokens_json).bind(meta_json)
                    .execute(pool).await.map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let pt_i32 = prompt_tokens as i32;
                let ct_i32 = completion_tokens as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("INSERT INTO usageHistory(timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens, meta) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)")
                        .bind(timestamp)
                        .bind(provider)
                        .bind(model)
                        .bind(connection_id)
                        .bind(masked_key.as_deref())
                        .bind(endpoint)
                        .bind(pt_i32)
                        .bind(ct_i32)
                        .bind(cost)
                        .bind(status)
                        .bind(tokens_json)
                        .bind(meta_json)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "record_usage postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn list_usage_since(&self, since_iso: Option<&str>, limit: i64) -> Result<Vec<Value>, String> {
        let clamped = limit.clamp(1, 5000);
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = if let Some(since) = since_iso {
                    sqlx::query("SELECT id, timestamp, provider, model, connectionId AS connection_id, endpoint, promptTokens AS prompt_tokens, completionTokens AS completion_tokens, cost, status, tokens, meta FROM usageHistory WHERE timestamp >= ?1 ORDER BY timestamp DESC LIMIT ?2")
                        .bind(since).bind(clamped).fetch_all(pool).await.map_err(|e| e.to_string())?
                } else {
                    sqlx::query("SELECT id, timestamp, provider, model, connectionId AS connection_id, endpoint, promptTokens AS prompt_tokens, completionTokens AS completion_tokens, cost, status, tokens, meta FROM usageHistory ORDER BY timestamp DESC LIMIT ?1")
                        .bind(clamped).fetch_all(pool).await.map_err(|e| e.to_string())?
                };
                Ok(rows.into_iter().map(sqlite_row_to_usage).collect())
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Vec<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let rows = if let Some(since) = since_iso {
                        sqlx::query("SELECT id, timestamp, provider, model, connectionId AS connection_id, endpoint, promptTokens AS prompt_tokens, completionTokens AS completion_tokens, cost, status, tokens, meta FROM usageHistory WHERE timestamp >= $1 ORDER BY timestamp DESC LIMIT $2")
                            .bind(since)
                            .bind(clamped)
                            .persistent(false)
                            .fetch_all(tx.conn())
                            .await?
                    } else {
                        sqlx::query("SELECT id, timestamp, provider, model, connectionId AS connection_id, endpoint, promptTokens AS prompt_tokens, completionTokens AS completion_tokens, cost, status, tokens, meta FROM usageHistory ORDER BY timestamp DESC LIMIT $1")
                            .bind(clamped)
                            .persistent(false)
                            .fetch_all(tx.conn())
                            .await?
                    };
                    tx.commit().await?;
                    Ok(rows)
                }
                .await;
                let rows = res.map_err(|e| {
                    tracing::warn!(error = %e, "list_usage_since postgres error");
                    "Database read error".to_string()
                })?;
                Ok(rows.into_iter().map(pg_row_to_usage).collect())
            }
        }
    }

    pub async fn count_usage_history_for_connection_since(
        &self,
        connection_id: &str,
        since_iso: &str,
    ) -> Result<i64, String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query(
                    "SELECT COUNT(*) AS cnt FROM usageHistory WHERE connectionId = ?1 AND timestamp >= ?2",
                )
                .bind(connection_id)
                .bind(since_iso)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string())?;
                Ok(row.try_get::<i64, _>("cnt").unwrap_or(0))
            }
            DbBackend::Postgres(pool) => {
                let res: Result<PgRow, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query(
                        "SELECT COUNT(*)::BIGINT AS cnt FROM usageHistory WHERE connectionId = $1 AND timestamp >= $2",
                    )
                    .bind(connection_id)
                    .bind(since_iso)
                    .persistent(false)
                    .fetch_one(tx.conn())
                    .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    tracing::warn!(error = %e, "count_usage_history_for_connection_since postgres error");
                    "Database read error".to_string()
                })?;
                Ok(row.try_get::<i64, _>("cnt").unwrap_or(0))
            }
        }
    }

    pub async fn list_request_details(&self, limit: i64) -> Result<Vec<Value>, String> {
        let clamped = limit.clamp(1, 500);
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query("SELECT id, timestamp, provider, model, connectionId AS connection_id, status, data FROM requestDetails ORDER BY timestamp DESC LIMIT ?1")
                    .bind(clamped).fetch_all(pool).await.map_err(|e| e.to_string())?;
                Ok(rows.into_iter().map(sqlite_row_to_req_detail).collect())
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Vec<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let rows = sqlx::query("SELECT id, timestamp, provider, model, connectionId AS connection_id, status, data FROM requestDetails ORDER BY timestamp DESC LIMIT $1")
                        .bind(clamped)
                        .persistent(false)
                        .fetch_all(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(rows)
                }
                .await;
                let rows = res.map_err(|e| {
                    tracing::warn!(error = %e, "list_request_details postgres error");
                    "Database read error".to_string()
                })?;
                Ok(rows.into_iter().map(pg_row_to_req_detail).collect())
            }
        }
    }

    // ─── Proxy Pools ──────────────────────────────────────────────────────────

    pub async fn list_proxy_pools(&self, is_active: Option<bool>) -> Result<Vec<Value>, String> {
        let rows: Vec<Value> = match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rs = sqlx::query("SELECT id, isActive AS is_active, testStatus AS test_status, data, createdAt AS created_at, updatedAt AS updated_at FROM proxyPools ORDER BY createdAt DESC")
                    .fetch_all(pool).await.map_err(|e| e.to_string())?;
                rs.into_iter().map(|r| {
                    let data = r.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
                    let active: i64 = r.try_get("is_active").unwrap_or(1);
                    merge_data_into_obj(json!({
                        "id": r.try_get::<String, _>("id").unwrap_or_default(),
                        "isActive": active == 1,
                        "testStatus": r.try_get::<Option<String>, _>("test_status").ok().flatten(),
                        "createdAt": r.try_get::<String, _>("created_at").unwrap_or_default(),
                        "updatedAt": r.try_get::<String, _>("updated_at").unwrap_or_default(),
                    }), &data)
                }).collect()
            }
            DbBackend::Postgres(pool) => {
                let rs = pg_raw_fetch_all(
                    pool,
                    "SELECT id, isActive AS is_active, testStatus AS test_status, data, createdAt AS created_at, updatedAt AS updated_at FROM proxyPools ORDER BY createdAt DESC",
                )
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "list_proxy_pools postgres error");
                    "Database read error".to_string()
                })?;
                rs.into_iter().map(|r| {
                    let data = r.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
                    let active: i32 = r.try_get("is_active").unwrap_or(1);
                    merge_data_into_obj(json!({
                        "id": r.try_get::<String, _>("id").unwrap_or_default(),
                        "isActive": active == 1,
                        "testStatus": r.try_get::<Option<String>, _>("test_status").ok().flatten(),
                        "createdAt": r.try_get::<String, _>("created_at").unwrap_or_default(),
                        "updatedAt": r.try_get::<String, _>("updated_at").unwrap_or_default(),
                    }), &data)
                }).collect()
            }
        };
        if let Some(want) = is_active {
            Ok(rows
                .into_iter()
                .filter(|v| v.get("isActive").and_then(|b| b.as_bool()).unwrap_or(true) == want)
                .collect())
        } else {
            Ok(rows)
        }
    }

    pub async fn get_proxy_pool_by_id(&self, id: &str) -> Result<Option<Value>, String> {
        let all = self.list_proxy_pools(None).await?;
        Ok(all
            .into_iter()
            .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id)))
    }

    pub async fn upsert_proxy_pool(&self, obj: &Value) -> Result<(), String> {
        let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let is_active = if obj.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true) { 1 } else { 0 };
        let test_status = obj.get("testStatus").and_then(|v| v.as_str());
        let now = chrono::Utc::now().to_rfc3339();
        let created_at = obj.get("createdAt").and_then(|v| v.as_str()).unwrap_or(&now);
        let updated_at = obj.get("updatedAt").and_then(|v| v.as_str()).unwrap_or(&now);
        let data = serde_json::to_string(obj).map_err(|e| e.to_string())?;
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO proxyPools(id, isActive, testStatus, data, createdAt, updatedAt) VALUES(?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(id) DO UPDATE SET isActive = excluded.isActive, testStatus = excluded.testStatus, data = excluded.data, updatedAt = excluded.updatedAt",
                )
                .bind(id)
                .bind(is_active)
                .bind(test_status)
                .bind(&data)
                .bind(created_at)
                .bind(updated_at)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query(
                        "INSERT INTO proxyPools(id, isActive, testStatus, data, createdAt, updatedAt) VALUES($1, $2, $3, $4, $5, $6) ON CONFLICT(id) DO UPDATE SET isActive = excluded.isActive, testStatus = excluded.testStatus, data = excluded.data, updatedAt = excluded.updatedAt",
                    )
                    .bind(id)
                    .bind(is_active)
                    .bind(test_status)
                    .bind(&data)
                    .bind(created_at)
                    .bind(updated_at)
                    .persistent(false)
                    .execute(tx.conn())
                    .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "upsert_proxy_pool postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn delete_proxy_pool(&self, id: &str) -> Result<bool, String> {
        let affected = match &self.backend {
            DbBackend::Sqlite(pool) => sqlx::query("DELETE FROM proxyPools WHERE id = ?1")
                .bind(id)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?
                .rows_affected(),
            DbBackend::Postgres(pool) => {
                let res: Result<u64, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query("DELETE FROM proxyPools WHERE id = $1")
                        .bind(id)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await?;
                    Ok(r.rows_affected())
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_proxy_pool postgres error");
                    "Database delete error".to_string()
                })?
            }
        };
        Ok(affected > 0)
    }

    // ─── Ammail OTPs ──────────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub async fn insert_ammail_otp(
        &self,
        address: &str,
        alias: &str,
        domain: &str,
        sender: &str,
        subject: &str,
        otp_code: &str,
        verify_url: &str,
        body_text: &str,
        body_html: &str,
        message_short_id: &str,
        raw_event_json: &str,
    ) -> Result<(), String> {
        let received_at = chrono::Utc::now().timestamp();
        let raw_truncated: String = raw_event_json.chars().take(32000).collect();
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO ammailOtps (address, alias, domain, sender, subject, otpCode, verifyUrl, bodyText, bodyHtml, messageShortId, rawEventJson, receivedAt, usedAt) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0)",
                )
                .bind(address)
                .bind(alias)
                .bind(domain)
                .bind(sender)
                .bind(subject)
                .bind(otp_code)
                .bind(verify_url)
                .bind(body_text)
                .bind(body_html)
                .bind(message_short_id)
                .bind(&raw_truncated)
                .bind(received_at)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let received_i32 = received_at as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query(
                        "INSERT INTO ammailOtps (address, alias, domain, sender, subject, otpCode, verifyUrl, bodyText, bodyHtml, messageShortId, rawEventJson, receivedAt, usedAt) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 0)",
                    )
                    .bind(address)
                    .bind(alias)
                    .bind(domain)
                    .bind(sender)
                    .bind(subject)
                    .bind(otp_code)
                    .bind(verify_url)
                    .bind(body_text)
                    .bind(body_html)
                    .bind(message_short_id)
                    .bind(&raw_truncated)
                    .bind(received_i32)
                    .persistent(false)
                    .execute(tx.conn())
                    .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "insert_ammail_otp postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn list_ammail_otps(&self, limit: i64) -> Result<Vec<Value>, String> {
        let clamped = limit.clamp(1, 500);
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT id, address, alias, domain, sender, subject, otpCode AS otp_code, verifyUrl AS verify_url, bodyText AS body_text, bodyHtml AS body_html, messageShortId AS message_short_id, receivedAt AS received_at, usedAt AS used_at FROM ammailOtps ORDER BY receivedAt DESC LIMIT ?1",
                )
                .bind(clamped)
                .fetch_all(pool)
                .await
                .map_err(|e| e.to_string())?;
                Ok(rows
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.try_get::<i64, _>("id").unwrap_or(0),
                            "address": r.try_get::<String, _>("address").unwrap_or_default(),
                            "alias": r.try_get::<String, _>("alias").unwrap_or_default(),
                            "domain": r.try_get::<Option<String>, _>("domain").ok().flatten().unwrap_or_default(),
                            "sender": r.try_get::<Option<String>, _>("sender").ok().flatten().unwrap_or_default(),
                            "subject": r.try_get::<Option<String>, _>("subject").ok().flatten().unwrap_or_default(),
                            "otpCode": r.try_get::<Option<String>, _>("otp_code").ok().flatten().unwrap_or_default(),
                            "verifyUrl": r.try_get::<Option<String>, _>("verify_url").ok().flatten().unwrap_or_default(),
                            "bodyText": r.try_get::<Option<String>, _>("body_text").ok().flatten().unwrap_or_default(),
                            "bodyHtml": r.try_get::<Option<String>, _>("body_html").ok().flatten().unwrap_or_default(),
                            "messageShortId": r.try_get::<Option<String>, _>("message_short_id").ok().flatten().unwrap_or_default(),
                            "receivedAt": r.try_get::<i64, _>("received_at").unwrap_or(0),
                            "usedAt": r.try_get::<i64, _>("used_at").unwrap_or(0),
                        })
                    })
                    .collect())
            }
            DbBackend::Postgres(pool) => {
                let res: Result<Vec<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let rows = sqlx::query(
                        "SELECT id, address, alias, domain, sender, subject, otpCode AS otp_code, verifyUrl AS verify_url, bodyText AS body_text, bodyHtml AS body_html, messageShortId AS message_short_id, receivedAt AS received_at, usedAt AS used_at FROM ammailOtps ORDER BY receivedAt DESC LIMIT $1",
                    )
                    .bind(clamped)
                    .persistent(false)
                    .fetch_all(tx.conn())
                    .await?;
                    tx.commit().await?;
                    Ok(rows)
                }
                .await;
                let rows = res.map_err(|e| {
                    tracing::warn!(error = %e, "list_ammail_otps postgres error");
                    "Database read error".to_string()
                })?;
                Ok(rows
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.try_get::<i32, _>("id").unwrap_or(0) as i64,
                            "address": r.try_get::<String, _>("address").unwrap_or_default(),
                            "alias": r.try_get::<String, _>("alias").unwrap_or_default(),
                            "domain": r.try_get::<Option<String>, _>("domain").ok().flatten().unwrap_or_default(),
                            "sender": r.try_get::<Option<String>, _>("sender").ok().flatten().unwrap_or_default(),
                            "subject": r.try_get::<Option<String>, _>("subject").ok().flatten().unwrap_or_default(),
                            "otpCode": r.try_get::<Option<String>, _>("otp_code").ok().flatten().unwrap_or_default(),
                            "verifyUrl": r.try_get::<Option<String>, _>("verify_url").ok().flatten().unwrap_or_default(),
                            "bodyText": r.try_get::<Option<String>, _>("body_text").ok().flatten().unwrap_or_default(),
                            "bodyHtml": r.try_get::<Option<String>, _>("body_html").ok().flatten().unwrap_or_default(),
                            "messageShortId": r.try_get::<Option<String>, _>("message_short_id").ok().flatten().unwrap_or_default(),
                            "receivedAt": r.try_get::<i32, _>("received_at").unwrap_or(0) as i64,
                            "usedAt": r.try_get::<i32, _>("used_at").unwrap_or(0) as i64,
                        })
                    })
                    .collect())
            }
        }
    }

    pub async fn get_ammail_otp(&self, id: i64) -> Result<Option<Value>, String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query(
                    "SELECT id, address, alias, domain, sender, subject, otpCode AS otp_code, verifyUrl AS verify_url, bodyText AS body_text, bodyHtml AS body_html, messageShortId AS message_short_id, receivedAt AS received_at, usedAt AS used_at FROM ammailOtps WHERE id = ?1",
                )
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
                Ok(row.map(|r| {
                    json!({
                        "id": r.try_get::<i64, _>("id").unwrap_or(0),
                        "address": r.try_get::<String, _>("address").unwrap_or_default(),
                        "alias": r.try_get::<String, _>("alias").unwrap_or_default(),
                        "domain": r.try_get::<Option<String>, _>("domain").ok().flatten().unwrap_or_default(),
                        "sender": r.try_get::<Option<String>, _>("sender").ok().flatten().unwrap_or_default(),
                        "subject": r.try_get::<Option<String>, _>("subject").ok().flatten().unwrap_or_default(),
                        "otpCode": r.try_get::<Option<String>, _>("otp_code").ok().flatten().unwrap_or_default(),
                        "verifyUrl": r.try_get::<Option<String>, _>("verify_url").ok().flatten().unwrap_or_default(),
                        "bodyText": r.try_get::<Option<String>, _>("body_text").ok().flatten().unwrap_or_default(),
                        "bodyHtml": r.try_get::<Option<String>, _>("body_html").ok().flatten().unwrap_or_default(),
                        "messageShortId": r.try_get::<Option<String>, _>("message_short_id").ok().flatten().unwrap_or_default(),
                        "receivedAt": r.try_get::<i64, _>("received_at").unwrap_or(0),
                        "usedAt": r.try_get::<i64, _>("used_at").unwrap_or(0),
                    })
                }))
            }
            DbBackend::Postgres(pool) => {
                let id_i32 = id as i32;
                let res: Result<Option<PgRow>, sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let row = sqlx::query(
                        "SELECT id, address, alias, domain, sender, subject, otpCode AS otp_code, verifyUrl AS verify_url, bodyText AS body_text, bodyHtml AS body_html, messageShortId AS message_short_id, receivedAt AS received_at, usedAt AS used_at FROM ammailOtps WHERE id = $1",
                    )
                    .bind(id_i32)
                    .persistent(false)
                    .fetch_optional(tx.conn())
                    .await?;
                    tx.commit().await?;
                    Ok(row)
                }
                .await;
                let row = res.map_err(|e| {
                    tracing::warn!(error = %e, "get_ammail_otp postgres error");
                    "Database read error".to_string()
                })?;
                Ok(row.map(|r| {
                    json!({
                        "id": r.try_get::<i32, _>("id").unwrap_or(0) as i64,
                        "address": r.try_get::<String, _>("address").unwrap_or_default(),
                        "alias": r.try_get::<String, _>("alias").unwrap_or_default(),
                        "domain": r.try_get::<Option<String>, _>("domain").ok().flatten().unwrap_or_default(),
                        "sender": r.try_get::<Option<String>, _>("sender").ok().flatten().unwrap_or_default(),
                        "subject": r.try_get::<Option<String>, _>("subject").ok().flatten().unwrap_or_default(),
                        "otpCode": r.try_get::<Option<String>, _>("otp_code").ok().flatten().unwrap_or_default(),
                        "verifyUrl": r.try_get::<Option<String>, _>("verify_url").ok().flatten().unwrap_or_default(),
                        "bodyText": r.try_get::<Option<String>, _>("body_text").ok().flatten().unwrap_or_default(),
                        "bodyHtml": r.try_get::<Option<String>, _>("body_html").ok().flatten().unwrap_or_default(),
                        "messageShortId": r.try_get::<Option<String>, _>("message_short_id").ok().flatten().unwrap_or_default(),
                        "receivedAt": r.try_get::<i32, _>("received_at").unwrap_or(0) as i64,
                        "usedAt": r.try_get::<i32, _>("used_at").unwrap_or(0) as i64,
                    })
                }))
            }
        }
    }

    pub async fn mark_ammail_otp_used(&self, id: i64) -> Result<i64, String> {
        let now = chrono::Utc::now().timestamp();
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("UPDATE ammailOtps SET usedAt = ?1 WHERE id = ?2")
                    .bind(now)
                    .bind(id)
                    .execute(pool)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let now_i32 = now as i32;
                let id_i32 = id as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("UPDATE ammailOtps SET usedAt = $1 WHERE id = $2")
                        .bind(now_i32)
                        .bind(id_i32)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "mark_ammail_otp_used postgres error");
                    "Database write error".to_string()
                })?;
            }
        }
        Ok(now)
    }

    pub async fn delete_ammail_otp(&self, id: i64) -> Result<(), String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM ammailOtps WHERE id = ?1")
                    .bind(id)
                    .execute(pool)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let id_i32 = id as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("DELETE FROM ammailOtps WHERE id = $1")
                        .bind(id_i32)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_ammail_otp postgres error");
                    "Database delete error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn delete_ammail_otps_bulk(
        &self,
        address: Option<&str>,
        alias: Option<&str>,
        folder: Option<&str>,
    ) -> Result<(), String> {
        let addr_lc = address.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let alias_lc = alias.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let folder_clause = match folder.unwrap_or("") {
            "unread" => Some("usedAt = 0"),
            "read" => Some("usedAt > 0"),
            "otp" => Some("otpCode IS NOT NULL AND otpCode != ''"),
            _ => None,
        };
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let mut conds: Vec<String> = Vec::new();
                let mut idx = 1usize;
                if addr_lc.is_some() {
                    conds.push(format!("LOWER(address) = ?{idx}"));
                    idx += 1;
                }
                if alias_lc.is_some() {
                    conds.push(format!("LOWER(alias) = ?{idx}"));
                }
                if let Some(fc) = folder_clause {
                    conds.push(fc.to_string());
                }
                let sql = if conds.is_empty() {
                    "DELETE FROM ammailOtps".to_string()
                } else {
                    format!("DELETE FROM ammailOtps WHERE {}", conds.join(" AND "))
                };
                let mut q = sqlx::query(&sql);
                if let Some(ref a) = addr_lc {
                    q = q.bind(a);
                }
                if let Some(ref al) = alias_lc {
                    q = q.bind(al);
                }
                q.execute(pool).await.map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let mut conds: Vec<String> = Vec::new();
                let mut idx = 1usize;
                if addr_lc.is_some() {
                    conds.push(format!("LOWER(address) = ${idx}"));
                    idx += 1;
                }
                if alias_lc.is_some() {
                    conds.push(format!("LOWER(alias) = ${idx}"));
                }
                if let Some(fc) = folder_clause {
                    conds.push(fc.to_string());
                }
                let sql = if conds.is_empty() {
                    "DELETE FROM ammailOtps".to_string()
                } else {
                    format!("DELETE FROM ammailOtps WHERE {}", conds.join(" AND "))
                };
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let mut q = sqlx::query(&sql);
                    if let Some(ref a) = addr_lc {
                        q = q.bind(a);
                    }
                    if let Some(ref al) = alias_lc {
                        q = q.bind(al);
                    }
                    q.persistent(false).execute(tx.conn()).await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_ammail_otps_bulk postgres error");
                    "Database delete error".to_string()
                })?;
            }
        }
        Ok(())
    }

    // ─── CodeBuddy Accounts & Jobs ────────────────────────────────────────

    pub async fn delete_connection_by_email_and_provider(
        &self,
        email: &str,
        provider: &str,
    ) -> Result<(), String> {
        let email_lc = email.trim().to_ascii_lowercase();
        if email_lc.is_empty() || provider.trim().is_empty() {
            return Ok(());
        }
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM providerConnections WHERE LOWER(email) = ?1 AND provider = ?2")
                    .bind(&email_lc)
                    .bind(provider.trim())
                    .execute(pool)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("DELETE FROM providerConnections WHERE LOWER(email) = $1 AND provider = $2")
                        .bind(&email_lc)
                        .bind(provider.trim())
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_connection_by_email_and_provider postgres error");
                    "Database delete error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn list_codebuddy_accounts(&self) -> Result<Vec<Value>, String> {
        let sql = "SELECT id, email, password, profileDir AS profile_dir, ammailAlias AS ammail_alias, signupMethod AS signup_method, apiKey AS api_key, apiKeyStatus AS api_key_status, lastError AS last_error, lastRunAt AS last_run_at, createdAt AS created_at, provider, canvaEnrolled AS canva_enrolled FROM codebuddyAccounts ORDER BY id DESC";
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let rows = sqlx::query(sql).fetch_all(pool).await.map_err(|e| e.to_string())?;
                Ok(rows
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.try_get::<i64, _>("id").unwrap_or(0),
                            "email": r.try_get::<String, _>("email").unwrap_or_default(),
                            "password": r.try_get::<String, _>("password").unwrap_or_default(),
                            "profileDir": r.try_get::<Option<String>, _>("profile_dir").ok().flatten(),
                            "ammailAlias": r.try_get::<Option<String>, _>("ammail_alias").ok().flatten(),
                            "signupMethod": r.try_get::<Option<String>, _>("signup_method").ok().flatten().unwrap_or_else(|| "google".into()),
                            "apiKey": r.try_get::<Option<String>, _>("api_key").ok().flatten(),
                            "apiKeyStatus": r.try_get::<Option<String>, _>("api_key_status").ok().flatten().unwrap_or_else(|| "pending".into()),
                            "lastError": r.try_get::<Option<String>, _>("last_error").ok().flatten(),
                            "lastRunAt": r.try_get::<Option<i64>, _>("last_run_at").ok().flatten(),
                            "createdAt": r.try_get::<String, _>("created_at").unwrap_or_default(),
                            "provider": r.try_get::<Option<String>, _>("provider").ok().flatten().unwrap_or_else(|| "codebuddy".into()),
                            "canvaEnrolled": r.try_get::<Option<i64>, _>("canva_enrolled").ok().flatten().unwrap_or(0),
                        })
                    })
                    .collect())
            }
            DbBackend::Postgres(pool) => {
                let rows = pg_raw_fetch_all(pool, sql).await.map_err(|e| {
                    tracing::warn!(error = %e, "list_codebuddy_accounts postgres error");
                    "Database read error".to_string()
                })?;
                Ok(rows
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.try_get::<i32, _>("id").unwrap_or(0) as i64,
                            "email": r.try_get::<String, _>("email").unwrap_or_default(),
                            "password": r.try_get::<String, _>("password").unwrap_or_default(),
                            "profileDir": r.try_get::<Option<String>, _>("profile_dir").ok().flatten(),
                            "ammailAlias": r.try_get::<Option<String>, _>("ammail_alias").ok().flatten(),
                            "signupMethod": r.try_get::<Option<String>, _>("signup_method").ok().flatten().unwrap_or_else(|| "google".into()),
                            "apiKey": r.try_get::<Option<String>, _>("api_key").ok().flatten(),
                            "apiKeyStatus": r.try_get::<Option<String>, _>("api_key_status").ok().flatten().unwrap_or_else(|| "pending".into()),
                            "lastError": r.try_get::<Option<String>, _>("last_error").ok().flatten(),
                            "lastRunAt": r.try_get::<Option<i32>, _>("last_run_at").ok().flatten().map(|v| v as i64),
                            "createdAt": r.try_get::<String, _>("created_at").unwrap_or_default(),
                            "provider": r.try_get::<Option<String>, _>("provider").ok().flatten().unwrap_or_else(|| "codebuddy".into()),
                            "canvaEnrolled": r.try_get::<Option<i32>, _>("canva_enrolled").ok().flatten().unwrap_or(0) as i64,
                        })
                    })
                    .collect())
            }
        }
    }

    pub async fn get_codebuddy_account(&self, id: i64) -> Result<Option<Value>, String> {
        let accounts = self.list_codebuddy_accounts().await?;
        Ok(accounts
            .into_iter()
            .find(|a| a.get("id").and_then(|v| v.as_i64()) == Some(id)))
    }

    pub async fn insert_codebuddy_account(
        &self,
        email: &str,
        password: &str,
        profile_dir: &str,
        signup_method: &str,
        ammail_alias: &str,
        provider: &str,
    ) -> Result<i64, String> {
        let now = chrono::Utc::now().to_rfc3339();
        let email_lc = email.trim().to_ascii_lowercase();
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let res = sqlx::query(
                    "INSERT INTO codebuddyAccounts (email, password, profileDir, ammailAlias, signupMethod, apiKeyStatus, createdAt, provider, canvaEnrolled) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, 0)",
                )
                .bind(&email_lc)
                .bind(password)
                .bind(profile_dir)
                .bind(ammail_alias)
                .bind(signup_method)
                .bind(&now)
                .bind(provider)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
                Ok(res.last_insert_rowid())
            }
            DbBackend::Postgres(pool) => {
                let res: Result<(i32,), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    let r = sqlx::query_as::<_, (i32,)>(
                        "INSERT INTO codebuddyAccounts (email, password, profileDir, ammailAlias, signupMethod, apiKeyStatus, createdAt, provider, canvaEnrolled) VALUES ($1, $2, $3, $4, $5, 'pending', $6, $7, 0) RETURNING id",
                    )
                    .bind(&email_lc)
                    .bind(password)
                    .bind(profile_dir)
                    .bind(ammail_alias)
                    .bind(signup_method)
                    .bind(&now)
                    .bind(provider)
                    .persistent(false)
                    .fetch_one(tx.conn())
                    .await?;
                    tx.commit().await?;
                    Ok(r)
                }
                .await;
                let row = res.map_err(|e| {
                    tracing::warn!(error = %e, "insert_codebuddy_account postgres error");
                    "Database write error".to_string()
                })?;
                Ok(row.0 as i64)
            }
        }
    }

    pub async fn delete_codebuddy_account(&self, id: i64) -> Result<(), String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM codebuddyAccounts WHERE id = ?1")
                    .bind(id)
                    .execute(pool)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                let id_i32 = id as i32;
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = PgTx::begin(pool, false).await?;
                    sqlx::query("DELETE FROM codebuddyAccounts WHERE id = $1")
                        .bind(id_i32)
                        .persistent(false)
                        .execute(tx.conn())
                        .await?;
                    tx.commit().await
                }
                .await;
                res.map_err(|e| {
                    tracing::warn!(error = %e, "delete_codebuddy_account postgres error");
                    "Database delete error".to_string()
                })?;
            }
        }
        Ok(())
    }

    pub async fn heal_dangling_codebuddy_state(&self) -> Result<(), String> {
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE codebuddyAccounts SET apiKeyStatus = 'failed', lastError = 'Job stopped or was interrupted.' WHERE apiKeyStatus = 'running'",
                )
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                pg_raw_execute(
                    pool,
                    "UPDATE codebuddyAccounts SET apiKeyStatus = 'failed', lastError = 'Job stopped or was interrupted.' WHERE apiKeyStatus = 'running'",
                )
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "heal_dangling_codebuddy_state accounts postgres error");
                    "Database update error".to_string()
                })?;
            }
        }

        if let Some(last_job) = self.get_latest_codebuddy_job(true).await? {
            let job_id = last_job.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let status = last_job.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let mut results = last_job
                .get("results")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut modified = false;
            for item in results.iter_mut() {
                if item.get("status").and_then(|v| v.as_str()) == Some("running") {
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("status".into(), Value::String("failed".into()));
                        obj.insert(
                            "error".into(),
                            Value::String("Stopped by the user or a server restart.".into()),
                        );
                        obj.insert("ok".into(), Value::Bool(false));
                        modified = true;
                    }
                }
            }
            if !job_id.is_empty() && (status == "running" || modified) {
                let new_status = if status == "running" { "stopped" } else { status };
                let results_json = serde_json::to_string(&results).unwrap_or_else(|_| "[]".into());
                match &self.backend {
                    DbBackend::Sqlite(pool) => {
                        sqlx::query("UPDATE codebuddyJobs SET status = ?1, resultsJson = ?2 WHERE id = ?3")
                            .bind(new_status)
                            .bind(&results_json)
                            .bind(job_id)
                            .execute(pool)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    DbBackend::Postgres(pool) => {
                        let res: Result<(), sqlx::Error> = async {
                            let mut tx = PgTx::begin(pool, false).await?;
                            sqlx::query("UPDATE codebuddyJobs SET status = $1, resultsJson = $2 WHERE id = $3")
                                .bind(new_status)
                                .bind(&results_json)
                                .bind(job_id)
                                .persistent(false)
                                .execute(tx.conn())
                                .await?;
                            tx.commit().await
                        }
                        .await;
                        res.map_err(|e| {
                            tracing::warn!(error = %e, "heal_dangling_codebuddy_state job postgres error");
                            "Database update error".to_string()
                        })?;
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn get_latest_codebuddy_job(
        &self,
        include_dismissed: bool,
    ) -> Result<Option<Value>, String> {
        let sql = if include_dismissed {
            "SELECT id, status, count, completed, success, failed, progress, resultsJson AS results_json, createdAt AS created_at FROM codebuddyJobs ORDER BY createdAt DESC LIMIT 1"
        } else {
            "SELECT id, status, count, completed, success, failed, progress, resultsJson AS results_json, createdAt AS created_at FROM codebuddyJobs WHERE status != 'dismissed' ORDER BY createdAt DESC LIMIT 1"
        };
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                let row = sqlx::query(sql)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(row.map(|r| {
                    let raw = r
                        .try_get::<Option<String>, _>("results_json")
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| "[]".into());
                    let results: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!([]));
                    json!({
                        "id": r.try_get::<String, _>("id").unwrap_or_default(),
                        "status": r.try_get::<Option<String>, _>("status").ok().flatten().unwrap_or_default(),
                        "count": r.try_get::<Option<i64>, _>("count").ok().flatten().unwrap_or(0),
                        "completed": r.try_get::<Option<i64>, _>("completed").ok().flatten().unwrap_or(0),
                        "success": r.try_get::<Option<i64>, _>("success").ok().flatten().unwrap_or(0),
                        "failed": r.try_get::<Option<i64>, _>("failed").ok().flatten().unwrap_or(0),
                        "progress": r.try_get::<Option<i64>, _>("progress").ok().flatten().unwrap_or(0),
                        "results": results,
                        "createdAt": r.try_get::<String, _>("created_at").unwrap_or_default(),
                    })
                }))
            }
            DbBackend::Postgres(pool) => {
                let row = pg_raw_fetch_optional(pool, sql).await.map_err(|e| {
                    tracing::warn!(error = %e, "get_latest_codebuddy_job postgres error");
                    "Database read error".to_string()
                })?;
                Ok(row.map(|r| {
                    let raw = r
                        .try_get::<Option<String>, _>("results_json")
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| "[]".into());
                    let results: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!([]));
                    json!({
                        "id": r.try_get::<String, _>("id").unwrap_or_default(),
                        "status": r.try_get::<Option<String>, _>("status").ok().flatten().unwrap_or_default(),
                        "count": r.try_get::<Option<i32>, _>("count").ok().flatten().unwrap_or(0) as i64,
                        "completed": r.try_get::<Option<i32>, _>("completed").ok().flatten().unwrap_or(0) as i64,
                        "success": r.try_get::<Option<i32>, _>("success").ok().flatten().unwrap_or(0) as i64,
                        "failed": r.try_get::<Option<i32>, _>("failed").ok().flatten().unwrap_or(0) as i64,
                        "progress": r.try_get::<Option<i32>, _>("progress").ok().flatten().unwrap_or(0) as i64,
                        "results": results,
                        "createdAt": r.try_get::<String, _>("created_at").unwrap_or_default(),
                    })
                }))
            }
        }
    }

    pub async fn dismiss_finished_codebuddy_jobs(&self) -> Result<(), String> {
        let sql = "UPDATE codebuddyJobs SET status = 'dismissed' WHERE status IN ('completed', 'failed', 'stopped', 'error')";
        match &self.backend {
            DbBackend::Sqlite(pool) => {
                sqlx::query(sql).execute(pool).await.map_err(|e| e.to_string())?;
            }
            DbBackend::Postgres(pool) => {
                pg_raw_execute(pool, sql).await.map_err(|e| {
                    tracing::warn!(error = %e, "dismiss_finished_codebuddy_jobs postgres error");
                    "Database update error".to_string()
                })?;
            }
        }
        Ok(())
    }

    /// Loads connections and provider nodes atomically in a single read-only
    /// transaction snapshot on PostgreSQL (or concurrently on SQLite).
    pub async fn load_providers_snapshot(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
        match &self.backend {
            DbBackend::Sqlite(_) => {
                let (conn_res, nodes_res) =
                    tokio::join!(self.list_connections(), self.list_provider_nodes());
                Ok((conn_res?, nodes_res?))
            }
            DbBackend::Postgres(pool) => {
                let t0 = Instant::now();
                let fut: PgBoxFut<'_, (Vec<Value>, Vec<Value>)> = Box::pin(async move {
                    let mut tx = PgTx::begin(pool, true).await?;
                    let conn_sql = "SELECT id, provider, authType AS auth_type, name, email, priority, isActive AS is_active, data, createdAt AS created_at, updatedAt AS updated_at FROM providerConnections ORDER BY COALESCE(priority, 999999) ASC, createdAt ASC";
                    let node_sql = "SELECT id, type, name, data, createdAt AS created_at, updatedAt AS updated_at FROM providerNodes ORDER BY createdAt ASC";
                    let conn_rows = tx.conn().fetch_all(sqlx::raw_sql(conn_sql)).await?;
                    let node_rows = tx.conn().fetch_all(sqlx::raw_sql(node_sql)).await?;
                    tx.commit().await?;
                    let conns: Vec<Value> = conn_rows.into_iter().map(pg_row_to_connection).collect();
                    let nodes: Vec<Value> = node_rows.into_iter().map(pg_row_to_node).collect();
                    Ok((conns, nodes))
                });
                let (connections, nodes) = fut.await.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "load_providers_snapshot postgres error");
                    "Database read error".to_string()
                })?;
                let bytes: usize = connections
                    .iter()
                    .chain(nodes.iter())
                    .map(|v| v.to_string().len())
                    .sum();
                self.metrics
                    .record_read(connections.len() + nodes.len(), bytes, t0.elapsed());
                Ok((connections, nodes))
            }
        }
    }

    /// Loads connections, provider nodes, and the requested KV scopes in a single
    /// pinned read-only transaction snapshot on PostgreSQL (1 pool acquisition,
    /// consistent MVCC snapshot, immune to transaction-pooler connection switching).
    pub async fn load_bootstrap_snapshot(
        &self,
        scopes: &[&str],
    ) -> Result<(Vec<Value>, Vec<Value>, HashMap<String, Vec<(String, Value)>>), String> {
        match &self.backend {
            DbBackend::Sqlite(_) => {
                let (conn_res, nodes_res, scopes_res) = tokio::join!(
                    self.list_connections(),
                    self.list_provider_nodes(),
                    self.kv_get_scopes(scopes),
                );
                Ok((conn_res?, nodes_res?, scopes_res?))
            }
            DbBackend::Postgres(pool) => {
                let t0 = Instant::now();
                let fut: PgBoxFut<'_, (Vec<Value>, Vec<Value>, Vec<(String, String, String)>)> =
                    Box::pin(async move {
                        let mut tx = PgTx::begin(pool, true).await?;
                        let conn_sql = "SELECT id, provider, authType AS auth_type, name, email, priority, isActive AS is_active, data, createdAt AS created_at, updatedAt AS updated_at FROM providerConnections ORDER BY COALESCE(priority, 999999) ASC, createdAt ASC";
                        let node_sql = "SELECT id, type, name, data, createdAt AS created_at, updatedAt AS updated_at FROM providerNodes ORDER BY createdAt ASC";
                        let conn_rows = tx.conn().fetch_all(sqlx::raw_sql(conn_sql)).await?;
                        let node_rows = tx.conn().fetch_all(sqlx::raw_sql(node_sql)).await?;
                        let kv_rows: Vec<(String, String, String)> = if scopes.is_empty() {
                            Vec::new()
                        } else {
                            let placeholders: Vec<String> =
                                (1..=scopes.len()).map(|i| format!("${i}")).collect();
                            let kv_sql = format!(
                                "SELECT scope, key, value FROM kv WHERE scope IN ({})",
                                placeholders.join(",")
                            );
                            let mut q = sqlx::query_as::<_, (String, String, String)>(&kv_sql)
                                .persistent(false);
                            for s in scopes {
                                q = q.bind(*s);
                            }
                            q.fetch_all(tx.conn()).await?
                        };
                        tx.commit().await?;
                        let conns: Vec<Value> = conn_rows.into_iter().map(pg_row_to_connection).collect();
                        let nodes: Vec<Value> = node_rows.into_iter().map(pg_row_to_node).collect();
                        Ok((conns, nodes, kv_rows))
                    });
                let (connections, nodes, kv_rows) = fut.await.map_err(|e| {
                    self.metrics.record_error();
                    tracing::warn!(error = %e, "load_bootstrap_snapshot postgres error");
                    "Database read error".to_string()
                })?;

                let mut kv_bytes = 0usize;
                let kv_count = kv_rows.len();
                let mut scopes_map: HashMap<String, Vec<(String, Value)>> = HashMap::new();
                for (scope, key, val) in kv_rows {
                    kv_bytes += scope.len() + key.len() + val.len();
                    let parsed = serde_json::from_str(&val).unwrap_or(Value::String(val));
                    scopes_map.entry(scope).or_default().push((key, parsed));
                }
                let obj_bytes: usize = connections
                    .iter()
                    .chain(nodes.iter())
                    .map(|v| v.to_string().len())
                    .sum();
                self.metrics.record_read(
                    connections.len() + nodes.len() + kv_count,
                    obj_bytes + kv_bytes,
                    t0.elapsed(),
                );
                Ok((connections, nodes, scopes_map))
            }
        }
    }
}

fn sqlite_row_to_api_key(row: SqliteRow) -> Value {
    let active: i64 = row.try_get("is_active").unwrap_or(1);
    json!({
        "id": row.try_get::<String, _>("id").unwrap_or_default(),
        "key": row.try_get::<String, _>("key").unwrap_or_default(),
        "name": row.try_get::<Option<String>, _>("name").ok().flatten(),
        "machineId": row.try_get::<Option<String>, _>("machine_id").ok().flatten(),
        "isActive": active == 1,
        "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
    })
}

fn pg_row_to_api_key(row: PgRow) -> Value {
    let active: i32 = row.try_get("is_active").unwrap_or(1);
    json!({
        "id": row.try_get::<String, _>("id").unwrap_or_default(),
        "key": row.try_get::<String, _>("key").unwrap_or_default(),
        "name": row.try_get::<Option<String>, _>("name").ok().flatten(),
        "machineId": row.try_get::<Option<String>, _>("machine_id").ok().flatten(),
        "isActive": active == 1,
        "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
    })
}

fn merge_data_into_obj(mut base: Value, data_str: &str) -> Value {
    if let (Some(base_map), Ok(Value::Object(extra))) =
        (base.as_object_mut(), serde_json::from_str::<Value>(data_str))
    {
        for (k, v) in extra {
            base_map.entry(k).or_insert(v);
        }
    }
    base
}

fn sqlite_row_to_connection(row: SqliteRow) -> Value {
    let data = row.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
    let active: i64 = row.try_get("is_active").unwrap_or(1);
    merge_data_into_obj(
        json!({
            "id": row.try_get::<String, _>("id").unwrap_or_default(),
            "provider": row.try_get::<String, _>("provider").unwrap_or_default(),
            "authType": row.try_get::<String, _>("auth_type").unwrap_or_default(),
            "name": row.try_get::<Option<String>, _>("name").ok().flatten(),
            "email": row.try_get::<Option<String>, _>("email").ok().flatten(),
            "priority": row.try_get::<Option<i64>, _>("priority").ok().flatten(),
            "isActive": active == 1,
            "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
            "updatedAt": row.try_get::<String, _>("updated_at").unwrap_or_default(),
        }),
        &data,
    )
}

fn pg_row_to_connection(row: PgRow) -> Value {
    let data = row.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
    let active: i32 = row.try_get("is_active").unwrap_or(1);
    let priority: Option<i32> = row.try_get("priority").ok().flatten();
    merge_data_into_obj(
        json!({
            "id": row.try_get::<String, _>("id").unwrap_or_default(),
            "provider": row.try_get::<String, _>("provider").unwrap_or_default(),
            "authType": row.try_get::<String, _>("auth_type").unwrap_or_default(),
            "name": row.try_get::<Option<String>, _>("name").ok().flatten(),
            "email": row.try_get::<Option<String>, _>("email").ok().flatten(),
            "priority": priority.map(|p| p as i64),
            "isActive": active == 1,
            "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
            "updatedAt": row.try_get::<String, _>("updated_at").unwrap_or_default(),
        }),
        &data,
    )
}

fn sqlite_row_to_node(row: SqliteRow) -> Value {
    let data = row.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
    merge_data_into_obj(
        json!({
            "id": row.try_get::<String, _>("id").unwrap_or_default(),
            "type": row.try_get::<Option<String>, _>("type").ok().flatten(),
            "name": row.try_get::<Option<String>, _>("name").ok().flatten(),
            "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
            "updatedAt": row.try_get::<String, _>("updated_at").unwrap_or_default(),
        }),
        &data,
    )
}

fn pg_row_to_node(row: PgRow) -> Value {
    let data = row.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
    merge_data_into_obj(
        json!({
            "id": row.try_get::<String, _>("id").unwrap_or_default(),
            "type": row.try_get::<Option<String>, _>("type").ok().flatten(),
            "name": row.try_get::<Option<String>, _>("name").ok().flatten(),
            "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
            "updatedAt": row.try_get::<String, _>("updated_at").unwrap_or_default(),
        }),
        &data,
    )
}

fn sqlite_row_to_combo(row: SqliteRow) -> Value {
    let models_raw = row.try_get::<String, _>("models").unwrap_or_else(|_| "[]".into());
    let models: Value = serde_json::from_str(&models_raw).unwrap_or_else(|_| json!([]));
    let step: i64 = row.try_get("step_count").unwrap_or(1);
    json!({
        "id": row.try_get::<String, _>("id").unwrap_or_default(),
        "name": row.try_get::<String, _>("name").unwrap_or_default(),
        "kind": row.try_get::<Option<String>, _>("kind").ok().flatten(),
        "models": models,
        "strategy": row.try_get::<String, _>("strategy").unwrap_or_else(|_| "priority".into()),
        "stepCount": step.max(1),
        "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
        "updatedAt": row.try_get::<String, _>("updated_at").unwrap_or_default(),
    })
}

fn pg_row_to_combo(row: PgRow) -> Value {
    let models_raw = row.try_get::<String, _>("models").unwrap_or_else(|_| "[]".into());
    let models: Value = serde_json::from_str(&models_raw).unwrap_or_else(|_| json!([]));
    let step: i32 = row.try_get("step_count").unwrap_or(1);
    json!({
        "id": row.try_get::<String, _>("id").unwrap_or_default(),
        "name": row.try_get::<String, _>("name").unwrap_or_default(),
        "kind": row.try_get::<Option<String>, _>("kind").ok().flatten(),
        "models": models,
        "strategy": row.try_get::<String, _>("strategy").unwrap_or_else(|_| "priority".into()),
        "stepCount": (step as i64).max(1),
        "createdAt": row.try_get::<String, _>("created_at").unwrap_or_default(),
        "updatedAt": row.try_get::<String, _>("updated_at").unwrap_or_default(),
    })
}

fn sqlite_row_to_usage(row: SqliteRow) -> Value {
    let tokens_raw = row.try_get::<Option<String>, _>("tokens").ok().flatten().unwrap_or_else(|| "{}".into());
    let meta_raw = row.try_get::<Option<String>, _>("meta").ok().flatten().unwrap_or_else(|| "{}".into());
    json!({
        "id": row.try_get::<i64, _>("id").unwrap_or(0),
        "timestamp": row.try_get::<String, _>("timestamp").unwrap_or_default(),
        "provider": row.try_get::<Option<String>, _>("provider").ok().flatten(),
        "model": row.try_get::<Option<String>, _>("model").ok().flatten(),
        "connectionId": row.try_get::<Option<String>, _>("connection_id").ok().flatten(),
        "endpoint": row.try_get::<Option<String>, _>("endpoint").ok().flatten(),
        "promptTokens": row.try_get::<i64, _>("prompt_tokens").unwrap_or(0),
        "completionTokens": row.try_get::<i64, _>("completion_tokens").unwrap_or(0),
        "cost": row.try_get::<f64, _>("cost").unwrap_or(0.0),
        "status": row.try_get::<Option<String>, _>("status").ok().flatten(),
        "tokens": serde_json::from_str::<Value>(&tokens_raw).unwrap_or_else(|_| json!({})),
        "meta": serde_json::from_str::<Value>(&meta_raw).unwrap_or_else(|_| json!({})),
    })
}

fn pg_row_to_usage(row: PgRow) -> Value {
    let tokens_raw = row.try_get::<Option<String>, _>("tokens").ok().flatten().unwrap_or_else(|| "{}".into());
    let meta_raw = row.try_get::<Option<String>, _>("meta").ok().flatten().unwrap_or_else(|| "{}".into());
    json!({
        "id": row.try_get::<i32, _>("id").unwrap_or(0),
        "timestamp": row.try_get::<String, _>("timestamp").unwrap_or_default(),
        "provider": row.try_get::<Option<String>, _>("provider").ok().flatten(),
        "model": row.try_get::<Option<String>, _>("model").ok().flatten(),
        "connectionId": row.try_get::<Option<String>, _>("connection_id").ok().flatten(),
        "endpoint": row.try_get::<Option<String>, _>("endpoint").ok().flatten(),
        "promptTokens": row.try_get::<i32, _>("prompt_tokens").unwrap_or(0) as i64,
        "completionTokens": row.try_get::<i32, _>("completion_tokens").unwrap_or(0) as i64,
        "cost": row.try_get::<f64, _>("cost").unwrap_or(0.0),
        "status": row.try_get::<Option<String>, _>("status").ok().flatten(),
        "tokens": serde_json::from_str::<Value>(&tokens_raw).unwrap_or_else(|_| json!({})),
        "meta": serde_json::from_str::<Value>(&meta_raw).unwrap_or_else(|_| json!({})),
    })
}

fn sqlite_row_to_req_detail(row: SqliteRow) -> Value {
    let data = row.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
    merge_data_into_obj(
        json!({
            "id": row.try_get::<String, _>("id").unwrap_or_default(),
            "timestamp": row.try_get::<String, _>("timestamp").unwrap_or_default(),
            "provider": row.try_get::<Option<String>, _>("provider").ok().flatten(),
            "model": row.try_get::<Option<String>, _>("model").ok().flatten(),
            "connectionId": row.try_get::<Option<String>, _>("connection_id").ok().flatten(),
            "status": row.try_get::<Option<String>, _>("status").ok().flatten(),
        }),
        &data,
    )
}

fn pg_row_to_req_detail(row: PgRow) -> Value {
    let data = row.try_get::<String, _>("data").unwrap_or_else(|_| "{}".into());
    merge_data_into_obj(
        json!({
            "id": row.try_get::<String, _>("id").unwrap_or_default(),
            "timestamp": row.try_get::<String, _>("timestamp").unwrap_or_default(),
            "provider": row.try_get::<Option<String>, _>("provider").ok().flatten(),
            "model": row.try_get::<Option<String>, _>("model").ok().flatten(),
            "connectionId": row.try_get::<Option<String>, _>("connection_id").ok().flatten(),
            "status": row.try_get::<Option<String>, _>("status").ok().flatten(),
        }),
        &data,
    )
}

#[cfg(test)]
mod pg_pooler_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const OID_INT4: u32 = 23;
    const OID_TEXT: u32 = 25;

    #[derive(Clone)]
    struct PreparedStmt {
        kind: QueryKind,
        param_count: usize,
        columns: Vec<(String, u32, i16)>,
    }

    #[derive(Clone, Copy)]
    enum QueryKind {
        Connections,
        ProviderNodes,
        KvScopes,
        KvAll,
        KvWrite,
        CacheVersionRead,
        CacheVersionBump,
        SettingsRead,
        Empty,
        Begin,
        Commit,
        Rollback,
        OtherDml,
    }

    struct BackendSlot {
        unnamed: Option<PreparedStmt>,
    }

    struct PoolerState {
        slots: StdMutex<Vec<BackendSlot>>,
        slot_cursor: AtomicUsize,
        connections: Vec<Vec<Option<Vec<u8>>>>,
        nodes: Vec<Vec<Option<Vec<u8>>>>,
        kv_rows: Vec<(String, String, String)>,
        kv_write_attempts: AtomicUsize,
        fail_next_kv_write: AtomicBool,
        delay_next_query_ms: AtomicU64,
        fail_delayed_query: AtomicBool,
        errored_conn_reuses: AtomicUsize,
        total_client_conns: AtomicUsize,
    }

    impl PoolerState {
        fn new(slot_count: usize, synced_model_count: usize) -> Arc<Self> {
            let mut slots = Vec::with_capacity(slot_count);
            for _ in 0..slot_count {
                slots.push(BackendSlot { unnamed: None });
            }
            let connections = vec![
                vec![
                    Some(b"conn-1".to_vec()),
                    Some(b"openai".to_vec()),
                    Some(b"apikey".to_vec()),
                    Some(b"Primary OpenAI".to_vec()),
                    Some(b"ops@example.com".to_vec()),
                    Some(b"1".to_vec()),
                    Some(b"1".to_vec()),
                    Some(br#"{"apiKey":"sk-test-secret-01","testStatus":"active"}"#.to_vec()),
                    Some(b"2026-01-01T00:00:00Z".to_vec()),
                    Some(b"2026-01-01T00:00:00Z".to_vec()),
                ],
                vec![
                    Some(b"conn-2".to_vec()),
                    Some(b"openai-compatible-node-1".to_vec()),
                    Some(b"apikey".to_vec()),
                    Some(b"Custom GW".to_vec()),
                    None,
                    None,
                    Some(b"1".to_vec()),
                    Some(br#"{"apiKey":"sk-test-secret-02","testStatus":"active"}"#.to_vec()),
                    Some(b"2026-01-01T00:00:00Z".to_vec()),
                    Some(b"2026-01-01T00:00:00Z".to_vec()),
                ],
            ];
            let nodes = vec![vec![
                Some(b"openai-compatible-node-1".to_vec()),
                Some(b"openai-compatible".to_vec()),
                Some(b"Demo Node".to_vec()),
                Some(br#"{"prefix":"demo","baseUrl":"https://demo.example/v1"}"#.to_vec()),
                Some(b"2026-01-01T00:00:00Z".to_vec()),
                Some(b"2026-01-01T00:00:00Z".to_vec()),
            ]];

            let mut kv_rows = vec![
                (
                    "customModels".to_string(),
                    "openai|custom-1".to_string(),
                    r#"{"id":"custom-1","name":"Custom 1","providerAlias":"openai"}"#.to_string(),
                ),
                (
                    "modelAliases".to_string(),
                    "fast".to_string(),
                    r#""openai/custom-1""#.to_string(),
                ),
                (
                    "disabledModels".to_string(),
                    "openai".to_string(),
                    r#"["disabled-model-1"]"#.to_string(),
                ),
                (
                    "modelBlocks".to_string(),
                    "openai".to_string(),
                    r#"["blocked-model-1"]"#.to_string(),
                ),
                (
                    "modelTestResults".to_string(),
                    "openai/custom-1::llm".to_string(),
                    r#"{"kind":"llm","status":"ok","latencyMs":42}"#.to_string(),
                ),
                (
                    "modelMetadata".to_string(),
                    "openai/custom-1".to_string(),
                    r#"{"capabilities":{"tools":{"supported":true,"source":"probe"}}}"#
                        .to_string(),
                ),
            ];
            for i in 0..synced_model_count {
                kv_rows.push((
                    "syncedModels".to_string(),
                    format!("openai|model-{i}"),
                    format!(r#"{{"id":"model-{i}","name":"Model {i}","type":"llm"}}"#),
                ));
            }

            Arc::new(Self {
                slots: StdMutex::new(slots),
                slot_cursor: AtomicUsize::new(0),
                connections,
                nodes,
                kv_rows,
                kv_write_attempts: AtomicUsize::new(0),
                fail_next_kv_write: AtomicBool::new(false),
                delay_next_query_ms: AtomicU64::new(0),
                fail_delayed_query: AtomicBool::new(false),
                errored_conn_reuses: AtomicUsize::new(0),
                total_client_conns: AtomicUsize::new(0),
            })
        }

        fn next_slot(&self) -> usize {
            let len = self.slots.lock().unwrap().len();
            self.slot_cursor.fetch_add(1, Ordering::SeqCst) % len
        }
    }

    fn pg_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(tag);
        out.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn pg_auth_ok() -> Vec<u8> {
        pg_frame(b'R', &0i32.to_be_bytes())
    }

    fn pg_param_status(k: &str, v: &str) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(k.as_bytes());
        p.push(0);
        p.extend_from_slice(v.as_bytes());
        p.push(0);
        pg_frame(b'S', &p)
    }

    fn pg_backend_key_data(pid: i32, secret: i32) -> Vec<u8> {
        let mut p = Vec::with_capacity(8);
        p.extend_from_slice(&pid.to_be_bytes());
        p.extend_from_slice(&secret.to_be_bytes());
        pg_frame(b'K', &p)
    }

    fn pg_ready(status: u8) -> Vec<u8> {
        pg_frame(b'Z', &[status])
    }

    fn pg_cmd_complete(tag: &str) -> Vec<u8> {
        let mut p = tag.as_bytes().to_vec();
        p.push(0);
        pg_frame(b'C', &p)
    }

    fn pg_param_desc(count: usize) -> Vec<u8> {
        let mut p = Vec::with_capacity(2 + count * 4);
        p.extend_from_slice(&(count as i16).to_be_bytes());
        for _ in 0..count {
            p.extend_from_slice(&OID_TEXT.to_be_bytes());
        }
        pg_frame(b't', &p)
    }

    fn pg_row_desc(cols: &[(String, u32, i16)]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(cols.len() as i16).to_be_bytes());
        for (name, oid, fmt) in cols {
            p.extend_from_slice(name.as_bytes());
            p.push(0);
            p.extend_from_slice(&0u32.to_be_bytes()); // table oid
            p.extend_from_slice(&0i16.to_be_bytes()); // attr num
            p.extend_from_slice(&oid.to_be_bytes()); // type oid
            let typlen: i16 = if *oid == OID_INT4 { 4 } else { -1 };
            p.extend_from_slice(&typlen.to_be_bytes());
            p.extend_from_slice(&(-1i32).to_be_bytes()); // type mod
            p.extend_from_slice(&fmt.to_be_bytes());
        }
        pg_frame(b'T', &p)
    }

    fn pg_data_row(cols: &[Option<Vec<u8>>]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(cols.len() as i16).to_be_bytes());
        for c in cols {
            match c {
                None => p.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    p.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    p.extend_from_slice(bytes);
                }
            }
        }
        pg_frame(b'D', &p)
    }

    fn pg_error(code: &str, msg: &str) -> Vec<u8> {
        let mut p = Vec::new();
        p.push(b'S');
        p.extend_from_slice(b"ERROR\0");
        p.push(b'C');
        p.extend_from_slice(code.as_bytes());
        p.push(0);
        p.push(b'M');
        p.extend_from_slice(msg.as_bytes());
        p.push(0);
        p.push(0);
        pg_frame(b'E', &p)
    }

    fn classify_sql(sql: &str, fmt: i16) -> PreparedStmt {
        let s = sql.trim();
        let lower = s.to_ascii_lowercase();
        if lower.is_empty() || lower == ";" || lower.starts_with("/*") {
            return PreparedStmt {
                kind: QueryKind::Empty,
                param_count: 0,
                columns: vec![],
            };
        }
        if lower.starts_with("begin") {
            return PreparedStmt {
                kind: QueryKind::Begin,
                param_count: 0,
                columns: vec![],
            };
        }
        if lower == "commit" {
            return PreparedStmt {
                kind: QueryKind::Commit,
                param_count: 0,
                columns: vec![],
            };
        }
        if lower == "rollback" {
            return PreparedStmt {
                kind: QueryKind::Rollback,
                param_count: 0,
                columns: vec![],
            };
        }
        if lower.contains("from providerconnections") {
            return PreparedStmt {
                kind: QueryKind::Connections,
                param_count: if lower.contains("$1") { 1 } else { 0 },
                columns: [
                    ("id", OID_TEXT),
                    ("provider", OID_TEXT),
                    ("auth_type", OID_TEXT),
                    ("name", OID_TEXT),
                    ("email", OID_TEXT),
                    ("priority", OID_INT4),
                    ("is_active", OID_INT4),
                    ("data", OID_TEXT),
                    ("created_at", OID_TEXT),
                    ("updated_at", OID_TEXT),
                ]
                .into_iter()
                .map(|(n, o)| (n.to_string(), o, fmt))
                .collect(),
            };
        }
        if lower.contains("from providernodes") {
            return PreparedStmt {
                kind: QueryKind::ProviderNodes,
                param_count: if lower.contains("$1") { 1 } else { 0 },
                columns: [
                    ("id", OID_TEXT),
                    ("type", OID_TEXT),
                    ("name", OID_TEXT),
                    ("data", OID_TEXT),
                    ("created_at", OID_TEXT),
                    ("updated_at", OID_TEXT),
                ]
                .into_iter()
                .map(|(n, o)| (n.to_string(), o, fmt))
                .collect(),
            };
        }
        if lower.contains("from kv where scope in") {
            let mut max_p = 0usize;
            for n in 1..=20 {
                if lower.contains(&format!("${n}")) {
                    max_p = n;
                }
            }
            return PreparedStmt {
                kind: QueryKind::KvScopes,
                param_count: max_p,
                columns: [
                    ("scope", OID_TEXT),
                    ("key", OID_TEXT),
                    ("value", OID_TEXT),
                ]
                .into_iter()
                .map(|(n, o)| (n.to_string(), o, fmt))
                .collect(),
            };
        }
        if lower.contains("from kv where scope =") {
            return PreparedStmt {
                kind: QueryKind::KvAll,
                param_count: 1,
                columns: [("key", OID_TEXT), ("value", OID_TEXT)]
                    .into_iter()
                    .map(|(n, o)| (n.to_string(), o, fmt))
                    .collect(),
            };
        }
        if lower.starts_with("insert into kv") {
            return PreparedStmt {
                kind: QueryKind::KvWrite,
                param_count: 3,
                columns: vec![],
            };
        }
        if lower.contains("cacheversion") && lower.starts_with("select") {
            return PreparedStmt {
                kind: QueryKind::CacheVersionRead,
                param_count: 0,
                columns: vec![("value".to_string(), OID_TEXT, fmt)],
            };
        }
        if lower.contains("cacheversion") && lower.starts_with("insert") {
            return PreparedStmt {
                kind: QueryKind::CacheVersionBump,
                param_count: 0,
                columns: vec![("value".to_string(), OID_TEXT, fmt)],
            };
        }
        if lower.contains("from settings") {
            return PreparedStmt {
                kind: QueryKind::SettingsRead,
                param_count: 0,
                columns: vec![("data".to_string(), OID_TEXT, fmt)],
            };
        }
        PreparedStmt {
            kind: QueryKind::OtherDml,
            param_count: 0,
            columns: vec![],
        }
    }

    fn encode_col_for_fmt(val: &Option<Vec<u8>>, oid: u32, fmt: i16) -> Option<Vec<u8>> {
        let Some(bytes) = val else {
            return None;
        };
        if fmt == 1 && oid == OID_INT4 {
            let s = std::str::from_utf8(bytes).unwrap_or("0");
            let n: i32 = s.parse().unwrap_or(0);
            return Some(n.to_be_bytes().to_vec());
        }
        Some(bytes.clone())
    }

    fn emit_rows_for_stmt(
        state: &PoolerState,
        stmt: &PreparedStmt,
        result_fmts: &[i16],
        param_strs: &[String],
    ) -> Vec<Vec<u8>> {
        let fmt_for = |idx: usize| -> i16 {
            if result_fmts.is_empty() {
                stmt.columns.get(idx).map(|c| c.2).unwrap_or(0)
            } else if result_fmts.len() == 1 {
                result_fmts[0]
            } else {
                *result_fmts.get(idx).unwrap_or(&0)
            }
        };
        let mut frames = Vec::new();
        match stmt.kind {
            QueryKind::Empty => {
                frames.push(pg_frame(b'I', &[]));
            }
            QueryKind::Begin => frames.push(pg_cmd_complete("BEGIN")),
            QueryKind::Commit => frames.push(pg_cmd_complete("COMMIT")),
            QueryKind::Rollback => frames.push(pg_cmd_complete("ROLLBACK")),
            QueryKind::Connections => {
                let mut count = 0;
                for row in &state.connections {
                    let encoded: Vec<Option<Vec<u8>>> = row
                        .iter()
                        .enumerate()
                        .map(|(i, c)| encode_col_for_fmt(c, stmt.columns[i].1, fmt_for(i)))
                        .collect();
                    frames.push(pg_data_row(&encoded));
                    count += 1;
                }
                frames.push(pg_cmd_complete(&format!("SELECT {count}")));
            }
            QueryKind::ProviderNodes => {
                let mut count = 0;
                for row in &state.nodes {
                    let encoded: Vec<Option<Vec<u8>>> = row
                        .iter()
                        .enumerate()
                        .map(|(i, c)| encode_col_for_fmt(c, stmt.columns[i].1, fmt_for(i)))
                        .collect();
                    frames.push(pg_data_row(&encoded));
                    count += 1;
                }
                frames.push(pg_cmd_complete(&format!("SELECT {count}")));
            }
            QueryKind::KvScopes => {
                let mut count = 0;
                for (s, k, v) in &state.kv_rows {
                    if param_strs.is_empty() || param_strs.iter().any(|p| p == s) {
                        frames.push(pg_data_row(&[
                            Some(s.as_bytes().to_vec()),
                            Some(k.as_bytes().to_vec()),
                            Some(v.as_bytes().to_vec()),
                        ]));
                        count += 1;
                    }
                }
                frames.push(pg_cmd_complete(&format!("SELECT {count}")));
            }
            QueryKind::KvAll => {
                let want = param_strs.first().map(String::as_str).unwrap_or("");
                let mut count = 0;
                for (s, k, v) in &state.kv_rows {
                    if s == want {
                        frames.push(pg_data_row(&[
                            Some(k.as_bytes().to_vec()),
                            Some(v.as_bytes().to_vec()),
                        ]));
                        count += 1;
                    }
                }
                frames.push(pg_cmd_complete(&format!("SELECT {count}")));
            }
            QueryKind::KvWrite => {
                frames.push(pg_cmd_complete("INSERT 0 1"));
            }
            QueryKind::CacheVersionRead | QueryKind::CacheVersionBump => {
                frames.push(pg_data_row(&[Some(b"1".to_vec())]));
                frames.push(pg_cmd_complete("SELECT 1"));
            }
            QueryKind::SettingsRead => {
                frames.push(pg_data_row(&[Some(b"{}".to_vec())]));
                frames.push(pg_cmd_complete("SELECT 1"));
            }
            QueryKind::OtherDml => {
                frames.push(pg_cmd_complete("OK"));
            }
        }
        frames
    }

    fn read_cstr(buf: &[u8], pos: &mut usize) -> String {
        let start = *pos;
        while *pos < buf.len() && buf[*pos] != 0 {
            *pos += 1;
        }
        let s = String::from_utf8_lossy(&buf[start..*pos]).to_string();
        if *pos < buf.len() {
            *pos += 1;
        }
        s
    }

    async fn handle_client(mut sock: TcpStream, state: Arc<PoolerState>) {
        state.total_client_conns.fetch_add(1, Ordering::SeqCst);
        // 1. Startup (and optional SSLRequest refusal)
        loop {
            let mut len_buf = [0u8; 4];
            if sock.read_exact(&mut len_buf).await.is_err() {
                return;
            }
            let len = i32::from_be_bytes(len_buf) as usize;
            if len < 8 || len > 65536 {
                return;
            }
            let mut body = vec![0u8; len - 4];
            if sock.read_exact(&mut body).await.is_err() {
                return;
            }
            let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            if code == 80877103 {
                if sock.write_all(b"N").await.is_err() {
                    return;
                }
                continue;
            }
            break;
        }

        let mut startup_reply = Vec::new();
        startup_reply.extend_from_slice(&pg_auth_ok());
        startup_reply.extend_from_slice(&pg_param_status("server_version", "15.4"));
        startup_reply.extend_from_slice(&pg_param_status("client_encoding", "UTF8"));
        startup_reply.extend_from_slice(&pg_param_status("DateStyle", "ISO, MDY"));
        startup_reply.extend_from_slice(&pg_param_status("TimeZone", "UTC"));
        startup_reply.extend_from_slice(&pg_backend_key_data(101, 202));
        startup_reply.extend_from_slice(&pg_ready(b'I'));
        if sock.write_all(&startup_reply).await.is_err() {
            return;
        }

        let mut tx_status: u8 = b'I';
        let mut pinned_slot = state.next_slot();
        let mut active_portal: Option<(PreparedStmt, Vec<i16>, Vec<String>)> = None;
        let mut had_error_on_conn = false;

        loop {
            let mut hdr = [0u8; 5];
            if sock.read_exact(&mut hdr).await.is_err() {
                return;
            }
            let tag = hdr[0];
            if tag == b'X' {
                return;
            }
            let msg_len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
            if msg_len < 4 || msg_len > 1024 * 1024 {
                return;
            }
            let mut payload = vec![0u8; msg_len - 4];
            if sock.read_exact(&mut payload).await.is_err() {
                return;
            }

            if had_error_on_conn && tag != b'S' && tag != b'X' {
                // Only pings or non-sync queries indicate dirty reuse after error
                if tag == b'Q' || tag == b'P' || tag == b'B' {
                    state.errored_conn_reuses.fetch_add(1, Ordering::SeqCst);
                }
            }

            match tag {
                b'Q' => {
                    // Simple Query protocol
                    let mut pos = 0;
                    let sql = read_cstr(&payload, &mut pos);
                    let stmt = classify_sql(&sql, 0);
                    let delay = state.delay_next_query_ms.swap(0, Ordering::SeqCst);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        if state.fail_delayed_query.swap(false, Ordering::SeqCst) {
                            had_error_on_conn = true;
                            let mut out = pg_error("57014", "injected delayed query failure");
                            out.extend_from_slice(&pg_ready(tx_status));
                            let _ = sock.write_all(&out).await;
                            continue;
                        }
                    }

                    let mut out = Vec::new();
                    match stmt.kind {
                        QueryKind::Begin => {
                            tx_status = b'T';
                            out.extend_from_slice(&pg_cmd_complete("BEGIN"));
                        }
                        QueryKind::Commit => {
                            tx_status = b'I';
                            out.extend_from_slice(&pg_cmd_complete("COMMIT"));
                        }
                        QueryKind::Rollback => {
                            tx_status = b'I';
                            out.extend_from_slice(&pg_cmd_complete("ROLLBACK"));
                        }
                        QueryKind::Empty => {
                            out.extend_from_slice(&pg_frame(b'I', &[]));
                        }
                        _ => {
                            if !stmt.columns.is_empty() {
                                out.extend_from_slice(&pg_row_desc(&stmt.columns));
                            }
                            for f in emit_rows_for_stmt(&state, &stmt, &[], &[]) {
                                out.extend_from_slice(&f);
                            }
                        }
                    }
                    out.extend_from_slice(&pg_ready(tx_status));
                    if sock.write_all(&out).await.is_err() {
                        return;
                    }
                    if tx_status == b'I' {
                        pinned_slot = state.next_slot();
                    }
                }
                b'P' => {
                    // Parse(stmt_name, sql, param_oids...)
                    let mut pos = 0;
                    let _stmt_name = read_cstr(&payload, &mut pos);
                    let sql = read_cstr(&payload, &mut pos);
                    let stmt = classify_sql(&sql, 0);
                    {
                        let mut slots = state.slots.lock().unwrap();
                        slots[pinned_slot].unnamed = Some(stmt);
                    }
                    if sock.write_all(&pg_frame(b'1', &[])).await.is_err() {
                        return;
                    }
                }
                b'D' => {
                    // Describe('S'|'P', name)
                    let desc_stmt = {
                        let slots = state.slots.lock().unwrap();
                        slots[pinned_slot].unnamed.clone()
                    };
                    let mut out = Vec::new();
                    if let Some(st) = desc_stmt {
                        out.extend_from_slice(&pg_param_desc(st.param_count));
                        if st.columns.is_empty() {
                            out.extend_from_slice(&pg_frame(b'n', &[]));
                        } else {
                            out.extend_from_slice(&pg_row_desc(&st.columns));
                        }
                    } else {
                        out.extend_from_slice(&pg_param_desc(0));
                        out.extend_from_slice(&pg_frame(b'n', &[]));
                    }
                    if sock.write_all(&out).await.is_err() {
                        return;
                    }
                }
                b'B' => {
                    // Bind(portal, stmt, fmt_count, fmts..., param_count, params..., res_fmt_count, res_fmts...)
                    let mut pos = 0;
                    let _portal = read_cstr(&payload, &mut pos);
                    let _stmt_name = read_cstr(&payload, &mut pos);
                    let pfmt_count =
                        i16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                    pos += 2 + pfmt_count * 2;
                    let pval_count =
                        i16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                    pos += 2;
                    let mut param_strs = Vec::with_capacity(pval_count);
                    for _ in 0..pval_count {
                        let plen = i32::from_be_bytes([
                            payload[pos],
                            payload[pos + 1],
                            payload[pos + 2],
                            payload[pos + 3],
                        ]);
                        pos += 4;
                        if plen >= 0 {
                            let u = plen as usize;
                            param_strs.push(
                                String::from_utf8_lossy(&payload[pos..pos + u]).to_string(),
                            );
                            pos += u;
                        }
                    }
                    let rfmt_count =
                        i16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                    pos += 2;
                    let mut result_fmts = Vec::with_capacity(rfmt_count);
                    for _ in 0..rfmt_count {
                        let rf = i16::from_be_bytes([payload[pos], payload[pos + 1]]);
                        pos += 2;
                        result_fmts.push(rf);
                    }

                    let bound_stmt = {
                        let slots = state.slots.lock().unwrap();
                        slots[pinned_slot].unnamed.clone()
                    };
                    let Some(st) = bound_stmt else {
                        had_error_on_conn = true;
                        let _ = sock
                            .write_all(&pg_error(
                                "26000",
                                "prepared statement \"\" does not exist",
                            ))
                            .await;
                        continue;
                    };
                    if st.param_count != pval_count {
                        had_error_on_conn = true;
                        let msg = format!(
                            "bind message supplies {pval_count} parameters, but prepared statement \"\" requires {}",
                            st.param_count
                        );
                        let _ = sock.write_all(&pg_error("08P01", &msg)).await;
                        continue;
                    }
                    if matches!(st.kind, QueryKind::KvWrite) {
                        state.kv_write_attempts.fetch_add(1, Ordering::SeqCst);
                        if state.fail_next_kv_write.swap(false, Ordering::SeqCst) {
                            had_error_on_conn = true;
                            let _ = sock
                                .write_all(&pg_error("40001", "injected write failure"))
                                .await;
                            continue;
                        }
                    }
                    active_portal = Some((st, result_fmts, param_strs));
                    if sock.write_all(&pg_frame(b'2', &[])).await.is_err() {
                        return;
                    }
                }
                b'E' => {
                    if let Some((st, rfmts, params)) = active_portal.take() {
                        let mut out = Vec::new();
                        for f in emit_rows_for_stmt(&state, &st, &rfmts, &params) {
                            out.extend_from_slice(&f);
                        }
                        if sock.write_all(&out).await.is_err() {
                            return;
                        }
                    } else {
                        let _ = sock.write_all(&pg_cmd_complete("SELECT 0")).await;
                    }
                }
                b'C' => {
                    if sock.write_all(&pg_frame(b'3', &[])).await.is_err() {
                        return;
                    }
                }
                b'S' => {
                    if sock.write_all(&pg_ready(tx_status)).await.is_err() {
                        return;
                    }
                    // Supavisor transaction pooling detaches and swaps backend slot
                    // at ReadyForQuery('I') whenever NOT inside an active transaction!
                    if tx_status == b'I' {
                        pinned_slot = state.next_slot();
                    }
                }
                _ => {
                    let _ = sock.write_all(&pg_ready(tx_status)).await;
                }
            }
        }
    }

    async fn spawn_pooler(
        slot_count: usize,
        synced_model_count: usize,
    ) -> (String, Arc<PoolerState>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let state = PoolerState::new(slot_count, synced_model_count);
        let st_clone = state.clone();
        let handle = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let s = st_clone.clone();
                tokio::spawn(async move {
                    handle_client(sock, s).await;
                });
            }
        });
        let url = format!("postgresql://postgres:testpass@{addr}/postgres?sslmode=disable");
        (url, state, handle)
    }

    async fn connect_raw_pg_pool(url: &str, max_conns: u32) -> PgPool {
        let opts = sqlx::postgres::PgConnectOptions::from_str(url)
            .unwrap()
            .statement_cache_capacity(0);
        PgPoolOptions::new()
            .max_connections(max_conns)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Some(Duration::from_secs(60)))
            .max_lifetime(Some(Duration::from_secs(900)))
            .test_before_acquire(true)
            .after_release(|conn, _| Box::pin(async move { Ok(!Connection::should_flush(conn)) }))
            .connect_with(opts)
            .await
            .expect("connect pool")
    }

    #[tokio::test]
    async fn unpinned_split_queries_reproduce_supavisor_param_mismatch() {
        let (url, state, server) = spawn_pooler(2, 10).await;
        // Pre-seed all backend slots with a 0-param unnamed prepared statement (as left
        // behind by another concurrent client query in Supavisor transaction pooling).
        {
            let mut slots = state.slots.lock().unwrap();
            for s in slots.iter_mut() {
                s.unnamed = Some(PreparedStmt {
                    kind: QueryKind::ProviderNodes,
                    param_count: 0,
                    columns: vec![
                        ("id".into(), OID_TEXT, -1),
                        ("type".into(), OID_TEXT, -1),
                        ("name".into(), OID_TEXT, -1),
                        ("data".into(), OID_TEXT, -1),
                        ("created_at".into(), OID_TEXT, -1),
                        ("updated_at".into(), OID_TEXT, -1),
                    ],
                });
            }
        }
        let pool = connect_raw_pg_pool(&url, 1).await;

        // Unpinned 7-param query emits Parse("") -> ReadyForQuery('I') (Supavisor rotates slot)
        // -> Bind("") hits the other slot's 0-param unnamed statement -> exact production error!
        let err = sqlx::query_as::<_, (String, String, String)>(
            "SELECT scope, key, value FROM kv WHERE scope IN ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind("customModels")
        .bind("syncedModels")
        .bind("modelAliases")
        .bind("disabledModels")
        .bind("modelBlocks")
        .bind("modelTestResults")
        .bind("modelMetadata")
        .persistent(false)
        .fetch_all(&pool)
        .await
        .expect_err("unpinned 7-param extended query must fail under Supavisor slot rotation");
        let msg = err.to_string();
        assert!(
            msg.contains("bind message supplies 7 parameters, but prepared statement \"\" requires 0"),
            "expected Supavisor bind parameter mismatch error, got: {msg}"
        );

        // Meanwhile, our transaction-pinned + simple-query Db::load_bootstrap_snapshot succeeds!
        let db = Db {
            backend: DbBackend::Postgres(pool),
            metrics: Arc::new(DbMetrics::default()),
        };
        let (conns, nodes, scopes) = db
            .load_bootstrap_snapshot(&[
                "customModels",
                "syncedModels",
                "modelAliases",
                "disabledModels",
                "modelBlocks",
                "modelTestResults",
                "modelMetadata",
            ])
            .await
            .expect("pinned bootstrap must succeed under Supavisor");
        assert_eq!(conns.len(), 2);
        assert_eq!(nodes.len(), 1);
        assert_eq!(scopes.get("syncedModels").map(|v| v.len()).unwrap_or(0), 10);
        server.abort();
    }

    #[tokio::test]
    async fn supavisor_concurrent_bootstrap_and_providers_succeed_with_large_catalog() {
        const SCOPES: [&str; 7] = [
            "customModels",
            "syncedModels",
            "modelAliases",
            "disabledModels",
            "modelBlocks",
            "modelTestResults",
            "modelMetadata",
        ];
        // 1,100 synced models + 2 connections (10 cols) + 1 custom node (6 cols)
        let (url, _state, server) = spawn_pooler(3, 1100).await;
        let pool = connect_raw_pg_pool(&url, 8).await;
        let db = Db {
            backend: DbBackend::Postgres(pool),
            metrics: Arc::new(DbMetrics::default()),
        };

        // Hammer concurrently across 20 tasks (mix of bootstrap snapshot, providers snapshot,
        // direct list_connections, list_provider_nodes, and kv_get_scopes)
        let mut tasks = Vec::new();
        for i in 0..20 {
            let d = db.clone();
            tasks.push(tokio::spawn(async move {
                match i % 3 {
                    0 => {
                        let (conns, nodes, scopes) =
                            d.load_bootstrap_snapshot(&SCOPES).await.expect("bootstrap");
                        assert_eq!(conns.len(), 2);
                        assert_eq!(nodes.len(), 1);
                        assert_eq!(
                            scopes.get("syncedModels").map(|v| v.len()).unwrap_or(0),
                            1100
                        );
                        assert_eq!(
                            conns[0]["apiKey"].as_str(),
                            Some("sk-test-secret-01"),
                            "10-col connection data must decode accurately"
                        );
                    }
                    1 => {
                        let (conns, nodes) =
                            d.load_providers_snapshot().await.expect("providers");
                        assert_eq!(conns.len(), 2);
                        assert_eq!(nodes.len(), 1);
                        assert_eq!(nodes[0]["name"].as_str(), Some("Demo Node"));
                    }
                    _ => {
                        let (c, n, s) = tokio::join!(
                            d.list_connections(),
                            d.list_provider_nodes(),
                            d.kv_get_scopes(&SCOPES),
                        );
                        assert_eq!(c.expect("conns").len(), 2);
                        assert_eq!(n.expect("nodes").len(), 1);
                        assert_eq!(s.expect("scopes").get("syncedModels").unwrap().len(), 1100);
                    }
                }
            }));
        }
        for t in tasks {
            t.await.expect("task completed without panic");
        }
        server.abort();
    }

    #[tokio::test]
    async fn errored_or_cancelled_pg_connection_is_closed_and_never_reused() {
        let (url, state, server) = spawn_pooler(2, 5).await;
        let pool = connect_raw_pg_pool(&url, 1).await;
        let db = Db {
            backend: DbBackend::Postgres(pool),
            metrics: Arc::new(DbMetrics::default()),
        };

        // Case A: Mid-flight future cancellation drops PgConnGuard armed -> closes conn instead of returning it
        state.delay_next_query_ms.store(80, Ordering::SeqCst);
        let cancelled = tokio::select! {
            _ = db.list_connections() => false,
            _ = tokio::time::sleep(Duration::from_millis(15)) => true,
        };
        assert!(cancelled, "query should be cancelled mid-flight");

        // Next call must open a fresh healthy connection and succeed
        let conns = db
            .list_connections()
            .await
            .expect("fresh connection after cancellation must succeed");
        assert_eq!(conns.len(), 2);

        // Case B: Server error mid-query (write) -> closes dirty connection, never reuses, never retries write
        state.fail_next_kv_write.store(true, Ordering::SeqCst);
        let write_res = db
            .kv_set("modelAliases", "k1", &json!("openai/gpt-4o"))
            .await;
        assert!(write_res.is_err(), "failed write must surface Err");
        assert_eq!(
            state.kv_write_attempts.load(Ordering::SeqCst),
            1,
            "writes must NEVER be blindly retried when outcome is unknown"
        );

        let after_err = db
            .load_providers_snapshot()
            .await
            .expect("subsequent read after errored conn must use fresh connection and succeed");
        assert_eq!(after_err.0.len(), 2);
        assert_eq!(
            state.errored_conn_reuses.load(Ordering::SeqCst),
            0,
            "errored connection must be closed, never reused for another query"
        );
        assert!(
            state.total_client_conns.load(Ordering::SeqCst) >= 3,
            "expected pool to establish fresh connections after cancellation and error"
        );
        server.abort();
    }

    #[tokio::test]
    async fn tight_session_pooler_cap_handles_concurrent_burst_and_acquire_timeout_recovery() {
        // Simulate a tight session-mode pooler budget (e.g. PG_POOL_MAX=2) under higher concurrency
        let (url, state, server) = spawn_pooler(2, 25).await;
        let tight_pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_millis(250))
            .connect_with(
                sqlx::postgres::PgConnectOptions::from_str(&url)
                    .expect("valid pg url")
                    .statement_cache_capacity(0),
            )
            .await
            .expect("tight pool connect");

        let db = Db {
            backend: DbBackend::Postgres(tight_pool.clone()),
            metrics: Arc::new(DbMetrics::default()),
        };

        // 1. Burst of 16 concurrent reads sharing 2 pool connections succeeds cleanly
        let mut burst = Vec::new();
        for _ in 0..16 {
            let d = db.clone();
            burst.push(tokio::spawn(async move {
                let (conns, nodes) = d.load_providers_snapshot().await.expect("providers read");
                assert_eq!(conns.len(), 2);
                assert_eq!(nodes.len(), 1);
            }));
        }
        for t in burst {
            t.await.expect("burst task succeeded");
        }

        // 2. Exhaustion + timeout + clean recovery: hold both pool connections longer than acquire_timeout
        let c1 = tight_pool.acquire().await.expect("acquire slot 1");
        let c2 = tight_pool.acquire().await.expect("acquire slot 2");
        let exhausted = db.list_connections().await;
        assert!(
            exhausted.is_err(),
            "3rd concurrent caller must surface bounded timeout when PG_POOL_MAX is exhausted"
        );
        drop(c1);
        drop(c2);

        // Once pool slots are released, subsequent queries recover immediately without wedging
        let recovered = db
            .list_connections()
            .await
            .expect("pool must recover cleanly once connections are returned");
        assert_eq!(recovered.len(), 2);
        assert_eq!(state.errored_conn_reuses.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

