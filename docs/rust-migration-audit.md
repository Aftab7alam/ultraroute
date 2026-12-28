# Ultraroute Rust Backend Migration — Audit, Parity Matrix, Benchmarks & Deletion Gate

*Updated: `2026-12-28` | Prebuilt Rust binary: `backend-rust/target/release-fast/ultraroute-backend` (`14M`, `release-fast`: `opt-level=2` crate / `opt-level=1` deps / `lto=false` / `codegen-units=16`, `strip=symbols`)*

---

## 1. Executive Summary & Node Deletion Gate Decision

**Decision: Node backend (`backend/`) is intentionally NOT deleted yet.**

Although the **default production deployment** (`Dockerfile`, `docker-compose.yml`, `railway.toml`, `Procfile`, `scripts/start-rust.sh`, and `package.json` `"start"`) already boots **Rust/Axum** serving `frontend/dist` with `NODE_FALLBACK_URL` stripped, four verified Rust parity gaps and four environment verification blockers remain:

### Remaining Real Parity Gaps in `backend-rust/`
1. **Per-connection quota polling (`GET /api/usage/{connectionId}`):** `backend-rust/src/routes/search_and_media.rs:992-1022` returns a static stub message (`"Usage quota polling is not enabled for this connection in standalone Rust mode."`). Node (`backend/open-sse/services/usage.js`, `1,604` lines) implements quota fetching + OAuth/cookie credential refresh/retry across 16 providers (`github`, `gemini-cli`, `antigravity`, `claude`, `codex`, `kiro`, `qoder`, `qwen`, `iflow`, `ollama`, `glm`/`glm-cn`, `minimax`/`minimax-cn`, `codebuddy`/`cb`, `leonardo`, `weavy`, `cloudflare-ai`).
2. **OAuth loopback callback proxy & manual-code flows:** `frontend/src/shared/components/OAuthModal.jsx` calls `/api/oauth/{codex,xai,antigravity}/{start-proxy,stop-proxy}` and `/api/oauth/xai/manual-code`. In `backend-rust/src/routes/oauth.rs`, `codex` and `antigravity` remain flagged `requires_node_fallback: true` (`antigravity` `native_in_rust: false`), and `start-proxy`, `stop-proxy`, `poll-status`, and `manual-code` return `501`.
3. **Cloudflare Workers AI HTTP setup (`POST /api/automation/cloudflare-ai`):** Returns `501` in Rust (`system_tools.rs:918`), **correction from earlier audits:** Node's `backend/src/routes/automation/cloudflare-ai/route.ts` (`147` lines) uses pure HTTPS calls to `https://api.cloudflare.com/client/v4` (no Playwright/Python required) and can be ported directly to Rust.
4. **External model catalog enrichment (`POST /api/models/metadata/refresh`):** `backend-rust/src/routes/search_and_media.rs:1024-1048` returns `"Live external catalog enrichment is pending migration; existing cached metadata preserved."` when `MODEL_CATALOG_ENRICH != off`. Node implements `backend/src/lib/models/modelCatalog.js` (`449` lines).
5. **Residual `NODE_FALLBACK_URL` plumbing in Rust source:** `config.rs`, `routes/fallback.rs`, `routes/mod.rs`, `routes/proxy.rs`, `routes/sync_and_translator.rs`, `routes/extra_api.rs`, `routes/models_extra.rs`, and `routes/oauth.rs` still contain fallback references (though `NODE_FALLBACK_PROVIDERS` is `&[]` and `scripts/start-rust.sh` unsets `NODE_FALLBACK_URL`).

### Environment & Verification Blockers Preventing Safe Deletion Today
- **Rust toolchain missing (`cargo` / `rustc`):** Not installed in this container right now (`/home/appuser/.cargo/bin` absent), so `backend-rust/src/` cannot be edited and recompiled here without reinstalling `rustup`.
- **Docker CLI missing (`docker`):** Default `Dockerfile` / `docker-compose.yml` image build and container smoke-test could not be executed in this container.
- **No disposable local/staging PostgreSQL (`psql` / `pg_isready` / `postgres` absent):** `.env` points to a remote Supabase/Supavisor pooler (`port 6543`); destructive write/rollback tests were intentionally not run against it.
- **No live provider credentials or OAuth accounts:** Real-provider checks for Qoder, Cursor, Kiro, Codex, Antigravity, xAI, Ammail, relay deployers, search, and TTS remain **mock-tested only / live-unverified**.

---

## 2. Feature-by-Feature Comparison (Node `165` `route.ts` vs Rust `mod.rs`)

All `165` Node `route.ts` paths are accounted for in `backend-rust/src/routes/mod.rs` (the 16 paths not matched verbatim map to parameterized `/api/cli-tools/{tool}` [11 writers] and `/api/tunnel/{action}` [5 actions]).

| Feature / Subsystem | Rust Status | Verification | External Deps / Notes |
|---|---|---|---|
| Health, version, locale, init, DB diagnostics, graceful shutdown | **Implemented** | Standalone `23/23`, Parity `33/33`, Deploy check | Container rebuild handles app updates |
| Password auth, lockout, `9r_session` cookie & OIDC (start/callback/test) | **Implemented** (Live IdP unverified) | Parity + Standalone | Browser callback against live IdP untested |
| Settings & API Keys CRUD (`sk-` HMAC format) | **Implemented** | Parity + Standalone backup/restore | None |
| Providers, custom nodes (SSRF-checked), bulk, validate, models, `sync-models` job queue + SSE + cancel, `test-models`, `weavy/pool` | **Implemented** | Parity + Standalone (`202` job, SSE, `manual: true`) | `sync_and_translator.rs` has unused fallback stub (`mod.rs` routes to `sync_jobs::start_sync_job`) |
| Proxy pools CRUD + test + relay deployers (Cloudflare/Deno/Vercel) | **Implemented** (Live unverified) | Parity + Standalone (mock `201` + DB persist) | Live provider tokens untested |
| Combos CRUD, multi-hop DFS cycle detection, direct testing, confirmed-failure-only removal (no `force`, `409` stale guard), `undoSnapshot` | **Implemented** | Parity + Standalone | Only top-level `deprecated`/`not_found` removable |
| Model testing (single & batch w/ pause/resume/cancel/SSE, auto-test, real 19,244-byte WAV STT multipart probe, chat/image retries, error taxonomy) | **Implemented** | Parity (10 verdicts, redaction) + Standalone | `autoTestScheduler` skipped if `NODE_FALLBACK_URL` set |
| Proxy (`/v1/*`, `/v1beta/*`), media (`embeddings`, `images`, `audio/speech`, multipart `audio/transcriptions`, `video/generations`), `/api/media-proxy` allowlist | **Implemented** | Parity + Standalone (disconnect cancel verified) | Live paid upstreams untested |
| Provider executors & wire translators (106 providers, incl. Qoder COSY & Cursor Connect-RPC protobuf+gzip, Kiro EventStream, Grok/Perplexity/Antigravity) | **Implemented** (Live unverified) | Standalone mock tests + Parity | `NODE_FALLBACK_PROVIDERS = &[]`; live providers unverified |
| OAuth PKCE (`claude`, `xai`), device-code (`qoder`, `qwen`, `github`, `kiro`), PAT (`gitlab`), cookie (`iflow`), IDE auto-imports (`cursor`, `kiro`), token imports (`codex`, `cursor`, `kiro`) | **Partial** (`start-proxy` / `stop-proxy` / `manual-code` missing) | Standalone mocks | `OAuthModal.jsx` calls `/api/oauth/{codex,xai,antigravity}/{start-proxy,stop-proxy}` & `/api/oauth/xai/manual-code` → currently **`501`** in Rust |
| Web search (`/v1/search`, `/api/v1/search`) & web fetch (`/v1/web/fetch`, `/api/v1/web/fetch`) | **Implemented** (Live unverified) | Parity SSRF (`127.0.0.1`, `[::1]`, `169.254.169.254` → `400`) + Standalone | `extra_api.rs::web_search` stub is dead (`mod.rs` wires `search_and_media::web_search`) |
| Usage stats, chart, stream SSE, history, logs, request-details, pricing, tags | **Implemented** | Parity (`totalRequests=13`, chart, SSE) | None |
| **Per-connection quota polling (`GET /api/usage/{connectionId}`)** | **Missing (Stub)** | Verified in `search_and_media.rs:992-1022` | Node supports 16 providers + refresh/retry (`1,604` lines) |
| **Catalog enrichment (`POST /api/models/metadata/refresh`)** | **Missing (Stub)** | Verified in `search_and_media.rs:1024-1048` | Node implements `modelCatalog.js` (`449` lines) |
| **Cloudflare Workers AI setup (`POST /api/automation/cloudflare-ai`)** | **Missing (`501`)** | Verified in `system_tools.rs:918` | Pure HTTPS to `api.cloudflare.com/client/v4` (no Playwright/Python needed) |
| Ammail TempMail HTTP client, HMAC-SHA256 webhook, OTP DB CRUD (`auto-deploy` → `501`) | **Partial** (`auto-deploy` **`501`**) | Standalone (`hmac+otp+501=ok`) | `auto-deploy` requires external `npx wrangler` CLI |
| CodeBuddy automation (`/api/automation/codebuddy*`) | **External Runtime (`501`)** | Standalone (`6/6` returned `501`) | Node spawns `.venv/bin/python` + Camoufox/Playwright + noVNC |
| Leonardo admin config (`GET/PUT/POST`) | **Implemented** | Standalone KV CRUD | None |
| TTS voices (`edge-tts`, `openai`, `deepgram`, `elevenlabs`, `inworld`, `minimax`) | **Implemented** (Live unverified) | Standalone mocks | Live API keys untested |
| Translator console logs, SSE, allowlisted load/save, live replay (`/api/translator/send`) | **Implemented** | Parity + Standalone | None |
| CLI tools statuses & 12 JSON writers + Cowork MCP registry & tools probe | **Implemented** | Parity + Standalone | `POST /api/cli-tools/cowork-settings` = **`403`** (RCE safeguard, matches Node) |
| MCP stdio SSE bridge (`/api/mcp/{plugin}/{sse,message}`) | **Restricted (`403` in Node too)** | Verified in `backend/src/routes/mcp/` | Node itself returns `403 "Cowork is disabled"` (RCE risk) |
| Antigravity MITM (`GET` status, `GET/PUT` aliases when DNS on) | **Partial** (privileged ops **`403`**) | Parity + Standalone | `/etc/hosts`, root CA, `:443` binding require host root |
| Tunnels (`cloudflared`, `tailscale`) | **Implemented** (needs external binary) | Standalone (`enable=501`, `tailscale-install=501`) | Requires standalone `cloudflared` / `tailscale` binaries |
| Static SPA (`frontend/dist`) | **Implemented** | Standalone + Parity (`immutable`, traversal safe) | Unchanged React bundle |

---

## 3. Frontend API & `localhost` Audit

- **Contract mismatches found:**
  1. `frontend/src/shared/components/OAuthModal.jsx` calls `/api/oauth/{codex,xai,antigravity}/{start-proxy,stop-proxy}` and `/api/oauth/xai/manual-code` (currently `501` in Rust).
  2. `frontend/src/shared/constants/config.js` contains unused keys `users: "/api/users"` and `payments: "/api/payments"` (no routes exist in Node or Rust).
- **`localhost` / `127.0.0.1` occurrences in `frontend/src/`:**
  - Intentionally local: OAuth IDE loopback callbacks (`OAuthModal.jsx`, `callback/page.jsx`, `GitLabAuthModal.jsx`, `KiroSocialOAuthModal.jsx`), CLI tool local config writers (`cli-tools/*`), local provider placeholders (`Ollama`, `SearXNG`, proxy pools), and remote-host detection (`EndpointPageClient.jsx`).
  - Minor fallback: `frontend/src/shared/constants/config.js:51` falls back to ``http://localhost:${UPDATER_CONFIG.appPort}`` when `window` is unavailable.
- **No direct runtime imports from `backend/` or `open-sse/`** exist in `frontend/src/` (only comments noting mirrored logic).

---

## 4. Verification Results (`2026-12-28`)

| Command | Result |
|---|---|
| `env -u NODE_FALLBACK_URL RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/standalone-rust-test.mjs` *(Node stopped, `NODE_FALLBACK_URL` unset)* | **23/23 passed, 0 failed** |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/parity-test.mjs` | **33/33 passed, 0 failed** |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/benchmark-backends.mjs` | **Succeeded, 0 errors** (table below) |
| `cargo test` / `cargo build` | **Skipped (`cargo`/`rustc` not installed in container)** |
| `docker build` / container smoke-test | **Skipped (`docker` CLI not installed in container)** |
| Disposable PostgreSQL write/rollback test | **Skipped (no local PG/Docker; `.env` targets remote pooler `port 6543`)** |

---

## 5. Measured Benchmarks (`2026-12-28T10:56:22.058Z`, `release-fast` vs Node)

Environment: `linux x64`, 4 CPUs, Node `v22.24.0`, Rust `release-fast` (`opt-level=2` crate / `opt-level=1` deps / `lto=false` / `codegen-units=16`), identical temp SQLite DB & local mock upstream, `0` errors:

| Metric / Workload | Node (Express) | Rust (Axum, `release-fast`) | Ratio |
|---|---:|---:|---|
| RSS Memory (before / after) | 227.70 / 253.31 MiB | **22.91 / 41.77 MiB** | **6.06× lower peak RSS** (9.94× lower idle) |
| CPU Time (`ps cputime`) | `00:00:04` | `00:00:00` (<1s rounded) | Lower CPU |
| `GET /api/health` (200 req, c=20) | 1290.5 req/s (p50 11.84ms, p95 36.82ms, p99 73.00ms) | **1409.2 req/s** (p50 12.84ms, p95 22.97ms, p99 32.74ms) | **1.09× throughput** |
| `GET /v1/models` (200 req, c=20) | 1135.0 req/s (p50 17.69ms, p95 21.10ms, p99 24.27ms) | **2765.8 req/s** (p50 6.73ms, p95 11.74ms, p99 12.91ms) | **2.44× throughput**, 2.63× lower p50 |
| `POST /v1/chat/completions` non-stream (100 req, c=10) | 199.0 req/s (p50 48.63ms, p95 62.51ms, p99 65.63ms) | **697.8 req/s** (p50 13.33ms, p95 21.18ms, p99 24.87ms) | **3.51× throughput**, 3.65× lower p50 |
| `POST /v1/chat/completions` SSE concurrent (40 req, c=8) | 151.3 req/s (p50 48.74ms, p95 59.17ms, p99 62.98ms) | **525.7 req/s** (p50 12.73ms, p95 25.31ms, p99 26.01ms) | **3.47× throughput**, 3.83× lower p50 |
| SSE TTFT (30 sequential samples) | p50 6.65ms, p95 8.31ms, p99 9.71ms | **p50 3.37ms, p95 4.31ms, p99 7.40ms** | **1.97× lower p50**, 1.93× lower p95 |

---

## 6. Database Safety, Volume Continuity & Deletion Plan

- **SQLite (Verified):** Shared 14-table `schemaVersion: 2` layout; Node↔Rust read/write parity (`33/33`) and Rust backup/restore/rollback (`2 → 1` keys) pass.
- **PostgreSQL (Read-only prior check only):** `.statement_cache_capacity(0)` + `.persistent(false)` + parameterized queries configured in `backend-rust/src/db.rs`. Staging write/load tests remain **unverified**.
- **Volume Continuity:** Default `docker-compose.yml` (Rust) and `docker-compose.node.yml` (Node rollback) both preserve project `9router-v3` and volume `9router-v3_9router-data`.

### Prepared Deletion List (Do NOT Execute Until Gaps & Tests Pass)
**Remove once parity + staging PG + Docker + live OAuth smoke checks pass:**
- `backend/` (all Node/Express source, `open-sse/`, `bin/`, `test/`, `package.json`, `tsconfig.json`, `dist/`)
- `Dockerfile.node`, `docker-compose.node.yml`, `docker-compose.rust.yml` (hybrid fallback file)
- `backend-rust/src/routes/fallback.rs` and `NODE_FALLBACK_URL` references in `config.rs`, `routes/mod.rs`, `proxy.rs`, `sync_and_translator.rs`, `extra_api.rs`, `models_extra.rs`, `oauth.rs`
- `scripts/parity-test.mjs`, `scripts/check-js.mjs`, `scripts/benchmark-backends.mjs` (or convert to Rust-only checks)
- Root `package.json` workspaces `"backend"`, `"backend/open-sse"` and scripts `dev` (Node), `build:fast`, `build:node`, `start:node`, `test:backend`, `lint:js`

**Retain for frontend build/tests & legal compliance:**
- `frontend/` (React/TypeScript UI, `vite.config.ts`, `package.json`, `frontend/test/`)
- `backend-rust/` (Rust production backend & `config/providers.json`)
- `Dockerfile`, `docker-compose.yml`, `railway.toml`, `Procfile`, `scripts/start-rust.sh`, `scripts/standalone-rust-test.mjs`
- `LICENSE`, `README.md`, `DEPLOYMENT.md`, `docs/deployment-linux.md`, `docs/rust-migration-audit.md`, `.env.example`, `.dockerignore`
