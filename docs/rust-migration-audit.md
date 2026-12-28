# Ultraroute Rust Backend Migration — Audit, Parity Matrix, Benchmarks & Deletion Gate

*Updated: `2026-12-28` | Toolchain: `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)` (official `rustup` minimal stable)*

---

## 1. Executive Summary & Node Deletion Gate Decision

**Decision: Node backend (`backend/`) is intentionally NOT deleted yet.**

A **fresh `release-fast` Rust binary** (`backend-rust/target/release-fast/ultraroute-backend`, `15M`, SHA-256 `760836093d1b7c030bfdc4fb133525444e9b5cb5670cd2371dee77118b34ec8b`) was built cleanly from current source in **`4m 25s`** and verified across:
- **`cargo test --profile release-fast`:** **45/45 passed** (`0.01s`)
- **`scripts/standalone-rust-test.mjs`** *(Node stopped, `NODE_FALLBACK_URL` unset)*: **28/28 passed, 0 failed**
- **`scripts/parity-test.mjs`** *(Node vs Rust, SQLite + fallback + SSE + cancellation)*: **33/33 passed, 0 failed**
- **`scripts/benchmark-backends.mjs`** *(fresh `release-fast` vs Node Express 5)*: see Section 4.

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
- **Freshly built & tested artifact:**
  - `backend-rust/target/release-fast/ultraroute-backend` — `15M`, `Dec 28 13:17 UTC`, SHA-256 `760836093d1b7c030bfdc4fb133525444e9b5cb5670cd2371dee77118b34ec8b`
  - Build command: `CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml`
  - Profile: `opt-level = 2`, `lto = false`, `codegen-units = 16`, `debug = false`, `strip = "symbols"`, `incremental = true`, deps `opt-level = 1`
- **Stale artifact warning:** `backend-rust/target/release/ultraroute-backend` (`13M`, `Dec 28 13:03 UTC`, SHA-256 `e3f386592a8ee0b7b9ee627571c834a991167442a8671ff1c3606634b14a9fa2`, mode `0644`) **predates today's `codebuddy.rs` port**. Because `scripts/start-rust.sh` prefers `target/release/` over `target/release-fast/` (and runs `chmod +x` if present), rebuild `--release` or remove the stale `target/release/ultraroute-backend` before invoking `scripts/start-rust.sh`!
- **Deployment files verified on disk:**
  - `Dockerfile` IS the Rust/Axum multi-stage image (`node:22-alpine` frontend build → `rust:1-slim-bookworm` `cargo build --release --locked` → `debian:bookworm-slim` runner with no Node/Python).
  - `Dockerfile.rust` matches `Dockerfile` (kept for `-f Dockerfile.rust`).
  - `Dockerfile.node` preserves the Node 22 + Express 5 rollback image (coincidentally also `2377` bytes).
  - `docker-compose.yml` defaults to `Dockerfile`, preserves `9router-v3` project and `9router-v3_9router-data` volume.
  - `railway.toml` points to `Dockerfile` with `/api/health`; `Procfile` runs `sh ./scripts/start-rust.sh`.
  - **`render.yaml` does NOT exist** in this repository.

### Blockers Still Preventing Safe Deletion of `backend/`
1. **Docker CLI / daemon unavailable (`docker` absent):** Default `Dockerfile` / `docker-compose.yml` image build and container smoke-test could not be executed (`uid=1000`, non-root, no `sudo`).
2. **No disposable local/staging PostgreSQL (`psql`, `pg_isready`, `initdb`, `postgres` absent):** `.env` points to a remote Supabase/Supavisor pooler (`port 6543`); destructive write/rollback tests were intentionally not run against it.
3. **No live provider credentials or OAuth accounts:** Real-provider checks for Qoder, Cursor, Kiro, Codex, Antigravity, xAI, Claude, GitHub, GLM, MiniMax, Cloudflare AI, Ammail, relay deployers, search, and TTS remain **mock-tested only / live-unverified**.
4. **Incomplete external-runtime features (`501`) & missing source:**
   - CodeBuddy `run` / `run-all` (`501`): requires Camoufox/Playwright + missing `*_signup.py` scripts.
   - Ammail `auto-deploy` (`501`): requires missing `tempmail/` Worker source + `npx wrangler` CLI.
   - `POST /api/tunnel/enable`, `tailscale-enable`, `tailscale-install` (`501`): require standalone `cloudflared` / `tailscale` binaries (auto-install intentionally disabled).
   - `POST /api/automation/codebuddy/test-proxy` SOCKS4/SOCKS5: requires `reqwest/socks` feature flag (HTTP/HTTPS proxies work natively in Rust).
5. **`render.yaml` missing** and **stale `target/release/ultraroute-backend`** noted above.
6. **Intentional `403` security guards** (not blockers): Cowork/MCP stdio RCE bridge and privileged Antigravity MITM (`/etc/hosts`, root CA, `:443`).
7. **`NODE_FALLBACK_URL` / `fallback.rs` retained** (unset by default in `scripts/start-rust.sh`) while `backend/` stays for rollback.

---

## 2. Feature-by-Feature Comparison (Node `backend/` vs Rust `backend-rust/`)

| Feature / Subsystem | Rust Status | Verification | External Deps / Notes |
|---|---|---|---|
| Health, version, locale, init, DB diagnostics, graceful shutdown | **Implemented** | Standalone `28/28`, Parity `33/33` | Container rebuild handles app updates |
| Password auth, lockout, `9r_session` cookie & OIDC | **Implemented** (Live IdP unverified) | Parity + Standalone | Live IdP callback untested |
| Settings & API Keys CRUD (`sk-` HMAC format) | **Implemented** | Parity + Standalone backup/restore | None |
| Providers, custom nodes (SSRF), bulk, validate, `sync-models` job queue + SSE, `test-models`, `weavy/pool` | **Implemented** | Parity + Standalone | None |
| Proxy pools CRUD + test + relay deployers (Cloudflare/Deno/Vercel) | **Implemented** (Live unverified) | Parity + Standalone (mock `201` + DB) | Live tokens untested |
| Combos CRUD, DFS cycle detection, direct test, confirmed-only removal (`409` stale guard), `undoSnapshot` | **Implemented** | Parity + Standalone | None |
| Model testing (single & batch pause/resume/cancel/SSE, WAV STT, error taxonomy) | **Implemented** | Parity (10 verdicts) + Standalone | None |
| Proxy (`/v1/*`, `/v1beta/*`), media (`embeddings`, `images`, `speech`, `transcriptions`, `video`), `/api/media-proxy` | **Implemented** | Parity + Standalone (cancel verified) | Live paid upstreams untested |
| Provider executors & translators (106 providers, Qoder COSY, Cursor Connect-RPC, Kiro EventStream, Grok/Perplexity/Antigravity) | **Implemented** (Live unverified) | Standalone mock + Parity | `NODE_FALLBACK_PROVIDERS = &[]` |
| OAuth PKCE (`claude`, `codex`, `xai`, `antigravity`), loopback proxies (`1455`/`56121`/`51121`) + `xai` `manual-code`, device-code (`qoder`, `qwen`, `github`, `kiro`), PAT (`gitlab`), cookie (`iflow`), IDE auto-import (`cursor`, `kiro`) | **Implemented** (Live unverified) | Standalone Mode A/B + Unit tests | Live OAuth browser logins unverified |
| Web search (`/v1/search`) & web fetch (`/v1/web/fetch`) | **Implemented** (Live unverified) | Parity SSRF + Standalone | None |
| Usage stats, chart, stream SSE, history, logs, request-details, pricing, tags | **Implemented** | Parity + Standalone | None |
| Per-connection quota polling (`GET /api/usage/{connectionId}`) | **Implemented** (Live unverified) | Standalone (9 providers + retry) + Unit | All 16 providers ported |
| Catalog enrichment (`POST /api/models/metadata/refresh`) | **Implemented** (Live unverified) | Standalone (304 cache + precedence) + Unit | Honors `MODEL_CATALOG_ENRICH=off` |
| Cloudflare Workers AI setup (`POST /api/automation/cloudflare-ai`) | **Implemented** (Live unverified) | Standalone mock (no secret echo) | Pure HTTPS (`api.cloudflare.com/client/v4`) |
| Ammail TempMail client, HMAC webhook, OTP DB CRUD (`auto-deploy` → `501`) | **Partial** (`auto-deploy` **`501`**) | Standalone (`hmac+otp+501=ok`) | Missing `tempmail/` Worker source + `wrangler` |
| CodeBuddy CRUD, settings, Ammail alias gen, 9router inject, `debug-vnc`, HTTP `test-proxy` (`run`/`run-all` → `501`) | **Partial** (`run`/`run-all` **`501`**) | Standalone + Unit tests (zero Python/Node) | Signup requires Camoufox/Playwright + missing `*_signup.py`; SOCKS probe needs `reqwest/socks` |
| Leonardo admin config (`GET/PUT/POST`) | **Implemented** | Standalone KV CRUD | None |
| TTS voices (`edge`, `openai`, `deepgram`, `elevenlabs`, `inworld`, `minimax`) | **Implemented** (Live unverified) | Standalone mocks | Live API keys untested |
| Translator console logs, SSE, allowlisted load/save, live replay | **Implemented** | Parity + Standalone | `nativeInRust: true` |
| CLI tools statuses & 12 JSON writers + Cowork MCP registry & tools probe | **Implemented** | Parity + Standalone | `POST cowork-settings` = **`403`** |
| MCP stdio SSE bridge | **Restricted (`403` in Node too)** | Verified in `backend/` | Intentional RCE safeguard |
| Antigravity MITM (`GET` status, aliases) | **Partial** (privileged ops **`403`**) | Parity + Standalone | Requires host root / CA / `:443` |
| Tunnels (`cloudflared`, `tailscale`) | **Implemented** (external binary) | Standalone (`enable=501`, `tailscale-install=501`) | Requires standalone executables |
| Static SPA (`frontend/dist`) | **Implemented** | Standalone + Parity (`immutable`, safe) | Unchanged React bundle |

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
