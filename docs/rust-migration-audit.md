# Ultraroute Rust Backend Migration — Audit, Parity Matrix, Benchmarks & Deletion Gate

*Updated: `2026-12-31` | Toolchain: `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)` (official `rustup` minimal stable)*

---

## 1. Executive Summary & Node Deletion Gate Decision

**Decision: Node backend (`backend/`) and `fallback.rs` / `NODE_FALLBACK_URL` support are intentionally NOT deleted yet.** While production backend traffic runs in Rust (`NODE_FALLBACK_URL` unset by default in `scripts/start-rust.sh`), four required safety gates remain blocked in this environment (Docker image smoke-test, disposable PostgreSQL pooler migration/write tests, live upstream provider/OAuth probes, and resolution of remaining `501` external-runtime scripts plus `frontend/test/ultraroute-parity.test.js` imports from `backend/`).

A **fresh `release-fast` Rust binary** (`backend-rust/target/release-fast/ultraroute-backend`, `17M`, SHA-256 `2e6a9c4a2c1846a5c79c6023bd6a9522ec878d99c59f621b7f73cceb4e7ba3ab`) was rebuilt cleanly from current source and verified across:
- **`cargo test --profile release-fast`:** **74/74 passed, 0 failed** (`9.98s` runtime; incremental compile `1m 10s`), covering cache bounds/singleflight, PGv3 Supavisor pooler wire simulation, disabled/blocked combo routing, `{ mode, providerId }` diagnosis, confirmed-only auto-disable + `409` stale guard, and `BatchSummary` separation.
- **`scripts/standalone-rust-test.mjs`** *(Node stopped, `NODE_FALLBACK_URL` unset)*: **29/29 passed, 0 failed**
- **`npm run test:frontend`:** **100/100 passed, 0 failed** (`638 ms`, 11 suites including `modelTestStatus.test.js`)
- **`node scripts/check-js.mjs && npm run build:frontend`:** **350 JS/JSX files clean**, `tsc -b && vite build` clean (`7.36s`, 3125 modules)
- **`npm run test:backend`:** **351/351 passed, 0 failed, 2 skipped** (`2609 ms`)
- **`scripts/benchmark-loading-and-cache.mjs`** *(prior `2026-12-29` >6,000-model isolated SQLite workload)*: see Section 6.
- **`scripts/parity-test.mjs`** *(prior run `2026-12-28`, Node vs Rust)*: **33/33 passed, 0 failed**
- **`scripts/benchmark-backends.mjs`** *(prior run `2026-12-28`, fresh `release-fast` vs Node Express 5)*: see Section 4.

### Completed Native Rust Ports
1. **CodeBuddy account/settings/job backend (`backend-rust/src/routes/codebuddy.rs`) — Added This Turn:**
   - Dual SQLite/PostgreSQL helpers added in `backend-rust/src/db.rs`: `list_codebuddy_accounts`, `get_codebuddy_account`, `insert_codebuddy_account`, `delete_codebuddy_account`, `heal_dangling_codebuddy_state`, `get_latest_codebuddy_job`, `dismiss_finished_codebuddy_jobs`, `delete_connection_by_email_and_provider`.
   - `GET /api/automation/codebuddy`: heals dangling `running` accounts/jobs on restart and returns accounts, latest job, and settings (`browserAutomationAvailable: false`).
   - `POST /api/automation/codebuddy`: native `settings`, `auto-generate-email` (reuses `system_tools::ammail_request` with human-like alias + 16-char strong password + collision retry), `add-google` (deduped per email+provider), `bulk-delete`, `bulk-delete-ids` (profile dir removal strictly confined inside `<cwd>/profiles/`), `bulk-add-to-9router` (preserves cookie/oauth/accessToken/userId mappings), `clear-logs`, and `stop`.
   - `GET/POST/DELETE /api/automation/codebuddy/{id}`: sanitized `GET` (never leaks raw password), `add-to-9router`, `delete`.
   - `GET /api/automation/codebuddy/debug-vnc`: serves `/tmp/9router_debug.png` (<10s old) or 1×1 transparent PNG fallback + `{ available, age }`.
   - `POST /api/automation/codebuddy/test-proxy`: pure Rust SSRF-guarded HTTP/HTTPS proxy probe (zero Python); parses all Node proxy formats (`proto://user:pass@host:port`, `proto://host:port:user:pass`, `host:port:user:pass`, `host:port`). Explicitly reports that SOCKS proxy probing is unavailable without the `reqwest/socks` feature.
   - `run` / `run-all`: return honest **`501`** citing missing Camoufox/Playwright browser engine and missing `*_signup.py` scripts (only `cf_token_via_session.py`, `cloudflare_signup.py`, and `test_proxy.py` exist in `backend/src/automation/`).
2. **Per-connection quota polling (`GET /api/usage/{connectionId}`)** — `backend-rust/src/routes/usage_quota.rs`:
   - Full port across all 16 providers (`github`, `gemini-cli`, `antigravity`, `claude`, `codex`, `kiro`, `qoder`, `qwen`, `iflow`, `ollama`, `glm`/`glm-cn`, `minimax`/`minimax-cn`, `codebuddy`/`cb`, `leonardo`, `weavy`, `cloudflare-ai`) with pre-poll refresh + single force-refresh retry on auth-expired responses.
3. **OAuth loopback callback proxy & xAI manual-code flows** — `backend-rust/src/routes/oauth_proxy.rs`:
   - Loopback-only `127.0.0.1` Axum listeners (`codex:1455`, `xai:56121` + `manual-code`, `antigravity:51121`) supporting Mode A exchange and Mode B legacy `302` redirect.
4. **Cloudflare Workers AI HTTP setup (`POST /api/automation/cloudflare-ai`)** & **Catalog metadata refresh (`POST /api/models/metadata/refresh`)** — `backend-rust/src/routes/cloudflare_and_catalog.rs`:
   - Pure HTTPS Cloudflare Workers AI token provisioning (never echoes secrets) and OpenRouter/models.dev catalog enrichment with 24h KV cache, ETag/`304`, and strict provenance precedence.

### Ammail `auto-deploy` Audit Result
- Inspected `backend/src/routes/automation/ammail/route.ts:234-390`: Node hardcodes `cwd = "/home/data/Project/9router/tempmail"` and spawns `npx wrangler` for D1 list/create, migrations, SQL seed, secret put, and Worker deploy.
- Neither the `tempmail/` Worker source directory (`src/index.js` + D1 migrations) nor `wrangler` CLI exists in this repository or container.
- Rather than faking a deploy or creating orphaned D1 resources, `auto-deploy` returns an honest **`501`** referencing both missing `tempmail/src/index.js + D1 migrations` and external `wrangler`.

### Release Artifact & Deployment Footgun Check
- **Freshly built & tested artifact (`2026-12-31`):**
  - `backend-rust/target/release-fast/ultraroute-backend` — `17M`, SHA-256 `2e6a9c4a2c1846a5c79c6023bd6a9522ec878d99c59f621b7f73cceb4e7ba3ab`
  - Build command: `PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml` (`1m 24s`, `0` errors)
  - Profile: `opt-level = 2`, `lto = false`, `codegen-units = 16`, `debug = false`, `strip = "symbols"`, `incremental = true`, deps `opt-level = 1`
- **Stale `target/release/ultraroute-backend` cleared:** Removed prior stale `target/release/ultraroute-backend` so `scripts/start-rust.sh` launches the freshly compiled `release-fast` binary. Always rebuild `--release` before shipping if using `--release`.
- **Deployment files verified on disk:**
  - `Dockerfile` IS the Rust/Axum multi-stage image (`node:22-alpine` frontend build → `rust:1-slim-bookworm` `cargo build --release --locked` → `debian:bookworm-slim` runner with no Node/Python).
  - `Dockerfile.rust` matches `Dockerfile` (kept for `-f Dockerfile.rust`).
  - `Dockerfile.node` preserves the Node 22 + Express 5 rollback image.
  - `docker-compose.yml` defaults to `Dockerfile`, preserves `9router-v3` project and `9router-v3_9router-data` volume.
  - `railway.toml` points to `Dockerfile` with `/api/health`; `Procfile` runs `sh ./scripts/start-rust.sh`.
  - **`render.yaml` does NOT exist** in this repository (`missing`).

### Blockers Still Preventing Safe Deletion of `backend/` & `fallback.rs`
1. **Docker CLI / daemon unavailable (`docker` absent):** Default `Dockerfile` / `docker-compose.yml` image build and container smoke-test could not be executed.
2. **No disposable local/staging PostgreSQL (`psql`, `pg_isready`, `initdb`, `postgres` absent):** Remote Supabase/Supavisor pooler was intentionally left untouched; only wire-level Supavisor simulator tests ran locally.
3. **No live provider credentials or OAuth accounts:** Real-provider checks for Qoder, Cursor, Kiro, Codex, Antigravity, xAI, Claude, GitHub, GLM, MiniMax, Cloudflare AI, Ammail, relay deployers, search, and TTS remain **live-unverified**.
4. **External-runtime `partial` / `missing` items (`501`):**
   - CodeBuddy `run` / `run-all` (`501`, `missing` runtime): requires Camoufox/Playwright + `*_signup.py` scripts not present in repository.
   - Ammail `auto-deploy` (`501`, `missing` source/CLI): requires external `tempmail/` Worker source + `wrangler` CLI.
   - `POST /api/tunnel/enable`, `tailscale-enable`, `tailscale-install` (`501`, external binary): require standalone `cloudflared` / `tailscale` executables.
   - `POST /api/automation/codebuddy/test-proxy` SOCKS4/SOCKS5: requires `reqwest/socks` feature flag (HTTP/HTTPS proxies work natively in Rust).
5. **Test coupling & deployment files:** `frontend/test/ultraroute-parity.test.js` directly imports `backend/src/lib/models/modelKind.js` and `backend/src/shared/constants/providers.js`; `render.yaml` is `missing`.
6. **Intentional `403` security guards** (not blockers): Cowork/MCP stdio RCE bridge and privileged Antigravity MITM (`/etc/hosts`, root CA, `:443`).
7. **`NODE_FALLBACK_URL` / `fallback.rs` retained** (unset by default in `scripts/start-rust.sh`) until blockers 1–5 clear.

---

## 2. Feature-by-Feature Migration & Verification Matrix

Status legend: `implemented`, `partial`, `missing`, `live-unverified`.

| Feature / Subsystem | Status | Verification | External Deps / Notes |
|---|---|---|---|
| Health, version, locale, init, DB diagnostics, graceful shutdown | `implemented` | Standalone `29/29`, Parity `33/33` | Container rebuild handles app updates |
| Password auth, lockout, `9r_session` cookie & OIDC | `implemented` + `live-unverified` | Parity + Standalone | Live IdP callback untested |
| Settings & API Keys CRUD (`sk-` HMAC format, uncached auth checks) | `implemented` | Parity + Standalone + Rust tests | Fail-closed `503` on DB error |
| Providers, custom nodes (SSRF), bootstrap (`GET`/`POST`), `compatibility`, `sync-models` + SSE | `implemented` | Parity + Standalone + Rust tests | Bounded `CacheStore` + secret stripping |
| Provider batch testing (`POST /api/providers/test-batch` `{ mode, providerId }`, diagnosis) | `implemented` + `live-unverified` | Rust tests (mock upstream) | Structured `diagnosis` + `summary` (`authIssues`, `inconclusive`, `failed`, `passed`) |
| Proxy pools CRUD + test + relay deployers (Cloudflare/Deno/Vercel) | `implemented` + `live-unverified` | Parity + Standalone (mock `201` + DB) | Live relay tokens untested |
| Combos CRUD, DFS cycle detection, direct test, confirmed-only removal (`409` guard), disabled/blocked member skip in proxy | `implemented` | Parity + Standalone + Rust tests | Proxy skips disabled/blocked combo targets without mutating DB combo |
| Model batch testing (`confirmedFailed` vs `inconclusive` vs `authIssues`, pause/resume/cancel/SSE, WAV STT, `409` stale guard, opt-in auto-disable + details) | `implemented` | Rust tests + Frontend `modelTestStatus.test.js` + Parity | `disabledModelDetails` stored atomically; `400` rejects inconclusive auto-disable |
| Proxy (`/v1/*`, `/v1beta/*`), media (`embeddings`, `images`, `speech`, `transcriptions`, `video`), `/api/media-proxy` | `implemented` + `live-unverified` | Parity + Standalone (cancel verified) | Live paid upstreams untested |
| Modular Rust providers (`src/providers/{mod.rs,registry.rs,families/*,auth/*}` — 106 providers) | `implemented` + `live-unverified` | Rust unit/integration + Standalone mock | See `docs/providers-architecture.md`; `NODE_FALLBACK_PROVIDERS = &[]` |
| OAuth PKCE (`claude`, `codex`, `xai`, `antigravity`), loopback proxies (`1455`/`56121`/`51121`) + `xai` `manual-code`, device-code (`qoder`, `qwen`, `github`, `kiro`), PAT/cookie/IDE auto-import | `implemented` + `live-unverified` | Standalone Mode A/B + Unit tests | Live OAuth browser logins unverified |
| Web search (`/v1/search`) & web fetch (`/v1/web/fetch`) | `implemented` + `live-unverified` | Parity SSRF + Standalone | Live upstream search keys untested |
| Usage stats, chart, stream SSE, history, logs, request-details, pricing, tags | `implemented` | Parity + Standalone | None |
| Per-connection quota polling (`GET /api/usage/{connectionId}`) | `implemented` + `live-unverified` | Standalone (9 providers + retry) + Unit | All 16 providers ported |
| Catalog enrichment (`POST /api/models/metadata/refresh`) | `implemented` + `live-unverified` | Standalone (304 cache + precedence) + Unit | Honors `MODEL_CATALOG_ENRICH=off` |
| Cloudflare Workers AI setup (`POST /api/automation/cloudflare-ai`) | `implemented` + `live-unverified` | Standalone mock (no secret echo) | Pure HTTPS (`api.cloudflare.com/client/v4`) |
| Ammail TempMail client, HMAC webhook, OTP DB CRUD (`auto-deploy` → `501`) | `partial` (`auto-deploy` `missing`) | Standalone (`hmac+otp+501=ok`) | Requires external `tempmail/` Worker source + `wrangler` |
| CodeBuddy CRUD, settings, Ammail alias gen, 9router inject, `debug-vnc`, HTTP `test-proxy` (`run`/`run-all` → `501`) | `partial` (`run`/`run-all` `missing`) | Standalone + Unit tests | Browser signup requires Camoufox/Playwright + `*_signup.py`; SOCKS needs `reqwest/socks` |
| Leonardo admin config (`GET/PUT/POST`) | `implemented` | Standalone KV CRUD | None |
| TTS voices (`edge`, `openai`, `deepgram`, `elevenlabs`, `inworld`, `minimax`) | `implemented` + `live-unverified` | Standalone mocks | Live API keys untested |
| Translator console logs, SSE, allowlisted load/save, live replay | `implemented` | Parity + Standalone | `nativeInRust: true` |
| CLI tools statuses & 12 JSON writers + Cowork MCP registry & tools probe | `implemented` | Parity + Standalone | `POST cowork-settings` = `403` |
| MCP stdio SSE bridge | `implemented` (intentional `403`) | Verified in `backend/` & Rust | Intentional RCE safeguard |
| Antigravity MITM (`GET` status, aliases; privileged ops `403`) | `partial` | Parity + Standalone | Host root / CA / `:443` excluded safely |
| Tunnels (`cloudflared`, `tailscale`; `enable`/`install` → `501`) | `partial` (external binary) | Standalone (`enable=501`, `tailscale-install=501`) | Requires standalone executables |
| Static SPA (`frontend/dist`) | `implemented` | Standalone + Parity (`immutable`, safe) | Unchanged visual design; enhanced testing UX |
| `render.yaml` deployment blueprint | `missing` | File check | Only `Dockerfile`, `docker-compose.yml`, `railway.toml`, `Procfile` exist |

---

## 3. Verification Results (`2026-12-28`, Fresh `release-fast` Artifact)

| Command | Artifact / Profile | Result |
|---|---|---|
| `CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml` | `release-fast` (`76083609...`, `15M`) | **Succeeded in `4m 25s`** (`5` dead-code warnings, `0` errors) |
| `CARGO_BUILD_JOBS=2 cargo test --profile release-fast --manifest-path backend-rust/Cargo.toml` | `release-fast` test binary | **45/45 passed, 0 failed** (`0.01s`) |
| `env -u NODE_FALLBACK_URL RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/standalone-rust-test.mjs` | `release-fast` (`76083609...`) | **28/28 passed, 0 failed** |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/parity-test.mjs` | `release-fast` (`76083609...`) vs Node | **33/33 passed, 0 failed** |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/benchmark-backends.mjs` | `release-fast` (`76083609...`) vs Node | **Succeeded** (`2026-12-28T13:20:52.277Z`) |
| `docker build` / container smoke-test | N/A | **Unverified (`docker` CLI/daemon absent)** |
| Disposable PostgreSQL write/rollback test | N/A | **Unverified (`psql`/`postgres` absent; `.env` pooler `port 6543` untouched)** |

---

## 4. Fresh Benchmarks (`release-fast` `76083609...` vs Node Express 5, `2026-12-28T13:20:52.277Z`)

*Environment: Linux x64, 4 CPUs, Node `v22.24.0`, Rust `release-fast` (`opt-level=2` crate / `opt-level=1` deps / `lto=false` / `codegen-units=16`).*

| Metric / Workload | Node (Express) | Rust (`release-fast`) | Ratio |
|---|---:|---:|---|
| RSS Memory (before / after) | 234.00 / 256.78 MiB | **27.30 / 49.75 MiB** | **5.16× lower peak RSS** (8.57× idle) |
| `GET /api/health` (200 req, c=20) | 1297.3 req/s (p50 14.58ms) | 1236.2 req/s (p50 13.75ms) | 0.95× throughput (lower p50) |
| `GET /v1/models` (200 req, c=20) | 968.1 req/s (p50 20.37ms) | **1885.2 req/s** (p50 8.21ms) | **1.95× throughput** |
| `POST /v1/chat/completions` non-stream (100 req, c=10) | 166.1 req/s (p50 58.73ms) | **643.5 req/s** (p50 14.26ms) | **3.87× throughput** |
| `POST /v1/chat/completions` SSE concurrent (40 req, c=8) | 137.5 req/s (p50 51.55ms) | **584.8 req/s** (p50 12.09ms) | **4.25× throughput** |
| SSE TTFT (sequential samples) | p50 7.21ms, p95 11.05ms, p99 12.43ms | **p50 3.78ms, p95 6.20ms, p99 6.31ms** | **1.91× lower p50** |

---

## 5. Remaining External Dependencies & Next Steps Before Removing `backend/`

- **External runtime executables/services (when features are enabled):**
  - Databases: SQLite (embedded) or external PostgreSQL.
  - Provider APIs, OAuth IdPs, Ammail Worker URL, Cloudflare REST API, OpenRouter / models.dev catalogs.
  - Optional standalone binaries: `cloudflared`, `tailscale` (tunnels); `wrangler` + `tempmail/` source (Ammail deploy); Camoufox/Playwright + `*_signup.py` scripts (browser signup automation).
  - Node.js is required **only** to build `frontend/dist` and run JS test scripts (`scripts/*.mjs`); zero Node/Python subprocesses are invoked by the Rust backend at runtime.
- **Required gates before deleting `backend/` & removing `fallback.rs`:**
  1. Rebuild or delete the stale `backend-rust/target/release/ultraroute-backend` (`e3f38659...`) so `scripts/start-rust.sh` cannot accidentally launch it.
  2. Run `docker build` + container smoke-test (non-root `/data` volume, `NODE_FALLBACK_URL` unset) on a host with Docker.
  3. Run PostgreSQL schema migration, read/write, and rollback tests against a **disposable staging database** (never unknown/prod port `6543`).
  4. Live-smoke-test real provider credentials & OAuth logins (Qoder, Cursor, Kiro, Codex, Antigravity, xAI, Claude, GitHub, GLM, MiniMax, Cloudflare AI, Ammail).
  5. Decide whether to retire or supply external packages for CodeBuddy browser signup (`*_signup.py`) and Ammail `auto-deploy` (`tempmail/` Worker source + `wrangler`), and add `render.yaml` if deploying on Render.

---

## 6. Loading Reliability & Bounded Rust Cache Hardening (`2026-12-29`)

### Key Code Changes Verified
- **Bounded Rust `CacheStore` (`backend-rust/src/cache.rs`):** Enforces max entry (`1024`) and byte (`64 MiB`) caps, LRU eviction, singleflight miss coalescing, deterministic invalidation on mutations, and `_meta.cacheVersion` multi-instance polling. Fixed `version_initialized` bug where a fresh instance starting at `0` skipped invalidating when `_meta.cacheVersion` bumped from `0 → 1`.
- **Fail-closed & No Auth Caching:** All catalog/provider/model endpoints fail closed with `503` on DB errors; API key checks (`check_proxy_auth`), admin auth, and upstream credentials are never cached.
- **Secret Sanitization Hardening (`backend-rust/src/safety.rs`):** Broadened `is_sensitive_connection_key` to normalize `-`/`_` and strip nested/custom `*token` (singular, excluding `maxtoken`/`mintoken`/`budgettoken`/`limittoken`), `*secret`, `*password`, `*passwd`, `*apikey`, `*privatekey`, `*secretkey`, `*cookie(s)`, and `*credential(s)` while preserving safe metadata (`maxTokens`, `tokenType`, `tokenExpiresAt`, `baseUrl`).
- **Additional Hot-Path Fixes Found During Benchmarking:**
  - `GET /v1beta/models` (`extra_api.rs`): cached pre-serialized payload under `models:v1beta` (`v1_models` domain), avoiding 6,355-object JSON allocation/serialization per request.
  - `GET /api/models/compatibility` (`models_extra.rs`): cached non-secret `disabledModels`/`modelBlocks`/`modelTestResults` scopes (`models:compat-scopes`) and sanitized `providers:nodes` while keeping `list_connections()` live (zero raw secrets in cache).
- **Frontend Reliability (`frontend/src/`):** Bounded `cachedJson` LRU (`100` entries + `fetchedAt`), SSE initial `revision` baseline suppression, visibility/expanded gating for `ModelAvailabilityBadge` and combos health polling, error/retry banners without wiping last good data on `providers`, `providers/[id]`, `models`, `ModelSelectModal`, and `model-tester`, and consolidated `bootstrap` loading.

### Measured Local SQLite Benchmark (`scripts/benchmark-loading-and-cache.mjs`)
*Workload: isolated temp SQLite DB with `6,200` synced models (`6,160` active), `6,500` metadata rows, `120` custom models, `150` disabled rows, `40` blocked rows, `60` aliases, `1,800` test results, `40` connections, `5` custom nodes, `15` combos; `1,080` HTTP requests (`296.69 MiB` HTTP response body); `0` errors; `leakedSecret: false`.*

*(Note: the earlier pre-cache raw baseline file `/tmp/bench-loading-before.json` was cleared during a sandbox reset and is not reproduced here. The table below compares the two **freshly measured runs from this session** before and after adding `models:compat-scopes` + `models:v1beta` caching.)*

| Metric (Measured Locally on SQLite) | Run 1 (with initial cache) | Run 2 (+ `compat-scopes` & `v1beta` cache) | Measured Change |
|---|---:|---:|---|
| Total suite elapsed | `4,492.1 ms` | **`3,221.6 ms`** | **-28.3%** |
| CPU time | `00:00:07` | **`00:00:03`** | **-57.1%** |
| Peak RSS (start → end) | `23.98 → 169.79 MiB` | **`29.91 → 158.55 MiB`** | **-6.6% peak** |
| Cache hits / misses | `10,883 / 109` (`99.0%`) | **`10,984 / 111` (`99.0%`)** | `7.27 MiB / 64 MiB` used |
| `db.readsTotal` | `1,371` | **`1,269`** | **-7.4%** *(uncached auth checks dominate remaining reads)* |
| `db.rowsRead` | `131,048` | **`31,293`** | **-76.1%** (`4.19×` fewer rows) |
| `db.bytesRead` | `25.72 MB` | **`11.29 MB`** | **-56.1%** (`2.28×` fewer bytes) |
| `db.totalReadMs` | `11,239.8 ms` | **`1,967.3 ms`** | **5.71× faster** |
| `GET /api/models/compatibility` (50 req, c=10) | `91.5 rps` (p50 `101.20 ms`) | **`843.8 rps` (p50 `10.44 ms`)** | **9.2× RPS / 9.7× lower p50** |
| `GET /v1beta/models` (60 req, c=12) | `58.8 rps` (p50 `193.09 ms`) | **`146.1 rps` (p50 `73.16 ms`)** | **2.5× RPS / 2.6× lower p50** |
| `GET /api/models/bootstrap` (30 req, c=10) | `47.7 rps` (p50 `171.16 ms`) | `45.1 rps` (p50 `189.58 ms`) | Same (`3.64 MiB` JSON response) |
| `GET /api/providers` (100 req, c=15) | `1,431.6 rps` (p50 `10.45 ms`) | **`1,548.4 rps` (p50 `9.14 ms`)** | Warm cache |
| `GET /v1/models` (60 req, c=12) | `342.1 rps` (p50 `26.31 ms`) | **`365.0 rps` (p50 `29.85 ms`)** | Preserves `6,355` models + `5` dup `gpt-4o` |

### Inferred PostgreSQL / Supabase Egress Impact *(NOT Directly Measured)*
- Because PostgreSQL/Supabase was **not** accessible or benchmarked in this environment, remote network egress savings are **inferred** from the measured local row/byte read reduction:
  - Warm catalog reads (`providers`, `nodes`, `synced`, `custom`, `disabled`, `availability`, `metadata`, `combos`, `v1/models`, `v1beta/models`, and `compat-scopes`) now hit Rust memory (`99.0%` cache hit rate) instead of transferring full KV scopes on every request.
  - Under repeated dashboard navigation and `compatibility` polling against a remote Postgres instance, eliminating `~99,755` redundant KV row reads per 50 `compatibility` calls (`-76.1%` total rows read) should reduce Postgres query egress proportionally, while uncached per-request auth/API-key lookups and live `list_connections()` in `compatibility` will continue to incur small bounded round trips by design.

---

## 7. Production Supavisor Transaction-Pooling & Stuck-Loading Root Cause Fix (`2026-12-29`)

### Verified Root Causes
1. **SQLx 0.8.6 Extended Query Split Across Supavisor `ReadyForQuery('I')` (`backend-rust/src/db.rs`):**
   - Inspecting `sqlx-postgres-0.8.6/src/connection/executor.rs` confirmed that even with `.statement_cache_capacity(0)` and `.persistent(false)`, `sqlx::query(...)` enters the Extended Query Protocol in two separate network round-trips (`Parse("") + Describe("") + Sync -> ReadyForQuery('I')`, followed by `Bind("") + Execute + Close + Sync`).
   - Under Supavisor transaction pooling, `ReadyForQuery('I')` detaches and reassigns the underlying PostgreSQL backend slot between `Prepare` and `Bind`. This directly caused the observed production errors: `"bind message supplies 7 parameters, but prepared statement \"\" requires 0"` (from 7-scope `kv_get_scopes`) and `data_row.rs: index out of bounds: the len is 6 but the index is 7` (from `providerNodes` 6-column rows vs `providerConnections` 10-column metadata).
2. **Singleflight Leader Cancellation/Panic Stall (`backend-rust/src/cache.rs`):**
   - `CacheStore::get_or_load` had no RAII cleanup guard on the inflight leader. If a leader future panicked or was dropped/cancelled mid-flight, its `InflightSlot` remained inside `self.inflight` with `result == None`, stranding waiting/subsequent callers indefinitely.
3. **Frontend Missing Request Timeouts (`frontend/src/shared/utils/cachedJson.js`, `frontend/src/pages/models/page.jsx`):**
   - Unbounded `fetch()` calls inside `cachedJson` and the models metadata effect lacked `AbortController` timeouts, leaving the Models page stuck on `"Loading models…"` when a backend request stalled.

### Fixes Implemented
- **PostgreSQL Pooler & Connection Non-Reuse (`backend-rust/src/db.rs`):**
  - Added `PgConnGuard` (RAII `PoolConnection<Postgres>`, armed by default → calls `close_on_drop()` if dropped on error, cancellation, or panic before `disarm()`).
  - Routed all 0-parameter PostgreSQL queries through `pg_raw_fetch_all` / `pg_raw_fetch_optional` / `pg_raw_execute` using `sqlx::raw_sql` (PGv3 Simple Query protocol, single round-trip) + `Connection::should_flush` checks.
  - Routed all parameterized PostgreSQL reads and writes through `PgTx::begin(pool, read_only)` (`BEGIN READ ONLY` / `BEGIN` .. `COMMIT`) so Supavisor pins a single backend session across `Prepare` and `Bind`, with zero blind write retries when outcome is unknown.
  - Configured `PgPoolOptions` with `idle_timeout(60s)`, `max_lifetime(900s)`, `test_before_acquire(true)`, and `after_release(|conn, _| !Connection::should_flush(conn))`.
  - Added `Db::load_providers_snapshot` and `Db::load_bootstrap_snapshot` to execute provider connections, provider nodes, and bootstrap KV scopes in a single pinned read-only transaction snapshot on PostgreSQL (used by `GET /api/providers` and `GET /api/models/bootstrap`).
- **Singleflight Cancel & Panic Resilience (`backend-rust/src/cache.rs`):**
  - Added `InflightLeaderGuard` to wake all waiting followers with an explicit error and evict the `Arc::ptr_eq` slot on cancellation or panic, plus poison-tolerant mutex locking (`.unwrap_or_else(|e| e.into_inner())`). Never caches failed/partial loads.
- **Frontend Timeout & Retry Recovery (`frontend/src/shared/utils/cachedJson.js`, `frontend/src/pages/models/page.jsx`):**
  - Added `AbortController` timeout (`20s` default) to `cachedJson` (clears `inflight`, skips caching on abort/error, surfaces `"Request timed out — please retry"`) and `15s` cleanup timeout to visible-page `/api/models/metadata` fetches.

### Verified Checks (`2026-12-29`)
| Check | Command / Scope | Result |
|---|---|---|
| Rust unit & integration suite | `CARGO_BUILD_JOBS=2 cargo test --profile release-fast --manifest-path backend-rust/Cargo.toml` | **61/61 passed, 0 failed** (`0.41s`), including Supavisor PGv3 wire simulation (slot-rotation mismatch reproduction, 20-task concurrent 7-scope bootstrap + 1,100 models + 10-col connections, cancelled/errored connection non-reuse, write non-retry), cache leader cancel/panic safety, and HTTP 24-way concurrent large-catalog bootstrap/providers |
| Rust release-fast binary build | `CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml` | **Succeeded** (`backend-rust/target/release-fast/ultraroute-backend`, 0 errors) |
| Standalone Rust binary suite | `env -u NODE_FALLBACK_URL RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/standalone-rust-test.mjs` | **29/29 passed, 0 failed** |
| Frontend JS lint, tests & build | `node scripts/check-js.mjs && npm run test:frontend && npm run build:frontend` | **93/93 tests passed, 0 failed**, Vite production bundle built cleanly (includes `cachedJson` timeout & 503 retry recovery tests) |
| Backend Node contract suite | `npm run test:backend` | **351/351 passed, 0 failed, 2 skipped** |

### Explicitly Not Tested in This Environment
- **Docker image build & container run (`docker build` / `docker-compose`):** `docker` is absent in this container.
- **Live Supavisor + PostgreSQL runtime:** `psql`, `postgres`, and `pg_isready` are absent in this container, and the remote PostgreSQL pooler configured in `.env` was intentionally left untouched. PostgreSQL/Supavisor transaction-pooling behavior was verified via the deterministic in-process PGv3 transaction-pooler wire simulator in `backend-rust/src/db.rs` (`pg_pooler_tests`).

---

## 8. Provider Architecture, Testing Parity & Disabled-Model Safeguards (`2026-12-31`)

### Key Changes Verified
1. **Modular Rust Provider Organization (`backend-rust/src/providers/`, `docs/providers-architecture.md`):**
   - Split monolithic `providers.rs` into `registry.rs`, `families/{openai_compatible,anthropic,gemini}.rs`, and `auth/{oauth_flows,signed_clients,cookie_web}.rs`, wired cleanly through `providers/mod.rs` and `executors.rs`.
2. **Proxy Disabled/Blocked Model Enforcement (`backend-rust/src/routes/proxy.rs`):**
   - `resolve_targets()` filters individually disabled or blocked combo member models out of request execution paths without altering stored combo definitions (`403` when all members are blocked, `404` when all remaining members are disabled).
3. **Backend Testing & Auto-Disable Hardening (`batch_test.rs`, `providers_extra.rs`, `models_extra.rs`, `models.rs`, `model_test.rs`):**
   - `BatchSummary` & final job reports distinguish `confirmedFailed` vs `inconclusive` vs `authIssues`, and `AutoFinishContext` snapshots `provider_conn_revisions` to skip auto-disable (`staleSkippedProviders`) if connections change mid-run.
   - `POST /api/providers/test-batch` now honors `{ mode, providerId }` (`provider | oauth | free | apikey | compatible | all`) and emits structured per-connection `diagnosis` + `summary` (`total`, `passed`, `failed`, `authIssues`, `inconclusive`).
   - `disabledModelDetails` (`reason`, `errorCode`, `errorMessage`, `disabledAt`, `source`) persists atomically via `kv_set_many` and returns across `/api/models/bootstrap`, `/api/models`, and `/api/models/disabled`; `POST /api/models/disabled` enforces `409` on `expectedConnections` revision mismatch and `400` on inconclusive/auth/rate-limit/5xx candidates.
4. **Testing & Disabled-Model UX (`frontend/src/shared/utils/modelTestStatus.js`, `models/page.jsx`, `providers/*`, `ModelBatchTest.jsx`, `AutoTestPanel.jsx`, `model-tester/page.jsx`):**
   - Unified 6 accessible semantic states (`passed` green/`check_circle`, `confirmed_failed` red/`cancel`, `auth_quota` amber/`warning`, `inconclusive` indigo/`help` or `schedule` — never red, `untested`/`disabled` grey, `testing` blue with `motion-safe:animate-spin` active-only).
   - Added paid-probe `ConfirmModal`, explicit scope badges, separate `Retry failed` + `Retry inconclusive`, inline `Retry` actions on errors, opt-in `"Automatically disable confirmed failed models"` with durable persistence + `409` stale guard + Undo banner, and Disabled Models view displaying reason, timestamp, and `Re-enable`.

### Measured Verification Results (`2026-12-31`)

| Check | Command | Measured Result |
|---|---|---|
| Frontend unit suite | `npm run test:frontend` | **100/100 passed, 0 failed** (`638 ms`, 11 suites incl. `modelTestStatus.test.js`) |
| Frontend lint & bundle | `node scripts/check-js.mjs && npm run build:frontend` | **350 files clean**, `tsc -b && vite build` clean (`7.36s`, 3,125 modules) |
| Rust unit & integration suite | `PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS=2 cargo test --profile release-fast --manifest-path backend-rust/Cargo.toml` | **74/74 passed, 0 failed** (`9.98s` run; `1m 10s` build) |
| Rust release-fast binary build | `PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml` | **Succeeded in `1m 24s`** (`17M`, SHA-256 `2e6a9c4a...`) |
| Standalone Rust binary suite | `env -u NODE_FALLBACK_URL RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/standalone-rust-test.mjs` | **29/29 passed, 0 failed** |
| Backend contract suite | `npm run test:backend` | **351/351 passed, 0 failed, 2 skipped** (`2,609 ms`) |
| Live Docker / PostgreSQL / live probes | N/A | **Live-unverified** (`docker`/`psql` absent; no live upstream credentials) |
