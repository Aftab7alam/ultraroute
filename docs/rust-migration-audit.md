# Ultraroute Rust Backend Migration — Audit, Parity Matrix, Benchmarks & Rollback

*Updated: `2026-12-27` | Rust binary: `backend-rust/target/release-fast/ultraroute-backend` (`14M`, `14,526,816` bytes, `rustc 1.101.0`, `release-fast` non-LTO incremental build)*

---

## 1. Phase 1 Audit Summary & Rollback State

- **Node Baseline Scope:** 168 route files in `backend/src/routes/`, 21 executors in `backend/open-sse/executors/`, 12 request translators, 9 response translators.
- **Providers:** 106 total AI providers (102 visible) exported in `backend-rust/config/providers.json`. **`NODE_FALLBACK_PROVIDERS` is empty (`&[]`)** — zero AI providers route through Node fallback.
- **Database Engines:**
  - PostgreSQL (`DATABASE_URL` — Supabase/Supavisor transaction pooler on port `6543` in `.env`, handled with `.statement_cache_capacity(0)` + `.persistent(false)`).
  - SQLite (`DATA_DIR/db/data.sqlite`, shared across Node `node:sqlite` and Rust `sqlx-sqlite` in WAL mode).
- **Schema:** 14 tables (`_meta`, `settings`, `providerConnections`, `providerNodes`, `proxyPools`, `apiKeys`, `combos`, `kv`, `usageHistory`, `usageDaily`, `requestDetails`, `codebuddyAccounts`, `codebuddyJobs`, `ammailOtps`), `schemaVersion: 2`.
- **Auth & Secret Model:** `9r_session` HS256 JWT cookie (`x-9r-session` header fallback, OIDC callback fixed to issue `9r_session`), `x-9r-cli-token` internal machine token, `INITIAL_PASSWORD` env or bcrypt hash in `settings.password`, 5-attempt/60s login lockout, `sk-{machineId}-{keyId}-{crc8}` HMAC-SHA256 API keys.
- **Rollback Preserved:** `backend/`, `frontend/`, `Dockerfile`, `docker-compose.yml`, and root `package.json` `dev`/`start` scripts remain **untouched** and continue serving Node/Express on port `3000`.
- **Standalone Rust Deployment (`Dockerfile.rust` / `docker-compose.rust.yml`):** Serves the unchanged `frontend/dist` SPA from Rust and omits `NODE_FALLBACK_URL` from the default `app-rust` service (`app-node` starts only under `--profile fallback`).

---

## 2. Build Settings Used (`[profile.release-fast]`)

`backend-rust/Cargo.toml` retains `[profile.release]` (`lto = "thin"`, `codegen-units = 1`, `opt-level = 3`) and defines `[profile.release-fast]` for reliable builds inside the 4 GiB RAM / 0-swap container:

- Toolchain: `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)` (`--profile minimal`)
- `[profile.release-fast]`: `inherits = "release"`, `opt-level = 2` (app crate), `lto = false`, `codegen-units = 16`, `debug = false`, `strip = "symbols"`, `incremental = true`
- `[profile.release-fast.package."*"]`: `opt-level = 1` (dependencies)
- Build command: `CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml`
- Result (`2026-12-27`): compiled cleanly in **`3m 51s`** (`14,526,816` bytes stripped binary, 0 errors).

---

## 3. Feature-by-Feature Migration & Security Matrix

Status key: **Implemented** (ported & verified with automated tests), **Partial** (core endpoints ported; specific external/privileged sub-actions return `501` or `403`), **External Runtime (`501`)** (requires Playwright/Chromium/noVNC, `npx wrangler`, or external `cloudflared`/`tailscale` binaries), **Live-Unverified** (mock-tested locally; real external provider credentials not exercised).

| Feature / Subsystem | Node Implementation | Rust Status | Automated Tests (`2026-12-27`) | DB / Config | Notes / External Requirements |
|---|---|---|---|---|---|
| Health, version, locale, init, DB diagnostics, `version/update`, graceful shutdown | `routes/health`, `version`, `locale`, `init`, `settings/database` | **Implemented** | Standalone (`23/23`) + Parity (`33/33`) + prior read-only PG check (`14/14` tables) | Dual SQLite/PG | Container rebuild handles app updates |
| Auth (login, logout, lockout, cookies) & OIDC (discovery, PKCE S256, callback `9r_session`, test) | `routes/auth/*` | **Implemented** (OIDC live IdP unverified) | Parity (`401`/`200` + `9r_session`) + Standalone (`POST /api/auth/oidc/test`) | `settings.password`, `INITIAL_PASSWORD`, OIDC settings | Full browser redirect flow against live IdP untested |
| Settings, require-login & API Keys CRUD (`sk-` HMAC format) | `routes/settings/*`, `routes/keys/*` | **Implemented** | Parity (redacted secrets) + Standalone SQLite backup/restore | `settings`, `apiKeys` | None |
| Provider connections, custom nodes (SSRF-checked `baseUrl`), health, SSE events, client view, bulk import, validate, models, `sync-models` job queue + SSE + cancel, `test-models`, `GET /api/providers/weavy/pool` | `routes/providers/*`, `routes/provider-nodes/*` | **Implemented** | Parity + Standalone (`weavy/pool` pool stats, `202` sync job, SSE, `saved=2`, `manual: true` preserved, SSRF URL rejection) | `providerConnections`, `providerNodes`, `kv` | SSRF validation blocks private/loopback/link-local hosts on provider/node URLs unless `ALLOW_PRIVATE_UPSTREAMS` |
| Proxy pools CRUD + test + relay deployers (`cloudflare-deploy`, `deno-deploy`, `vercel-deploy`) | `routes/proxy-pools/*` | **Implemented** (Live-Unverified) | Parity CRUD + Standalone (`400` validation + `201` mock deploy & DB persistence for all 3 platforms) | `proxyPools` | Live Cloudflare/Deno/Vercel API tokens untested |
| Combos CRUD, strategies, health, recursive multi-hop DFS expansion (`expand_combo_targets` w/ `isNested`/`viaCombo`/cycle detection), paid-probe guard, strict confirmed-failure removal (no `force` bypass, `409` stale guard), `undoSnapshot` | `routes/combos/*` | **Implemented** | Parity + Standalone (`cycle=400`, `stale=409`, `force=400`, `invalid_response` protected, only top-level `deprecated`/`not_found` removable, `undoSnapshot`) | `combos`, `kv:comboTestResults` | Multi-hop nested sub-targets blocked from auto-removal; stale results trigger `409` |
| Model testing (single & batch w/ pause/resume/cancel/SSE + `autoTestScheduler`), real 19,244-byte WAV STT multipart probe, chat (`max_tokens` → `max_completion_tokens`) & image size retry, HTML/error payload rejection, exact verdict ordering (`not_configured` before `404`), metadata, capabilities, compatibility, bootstrap | `routes/models/*` | **Implemented** | Unit (`34/34` incl. `classify_http_status` & WAV probe) + Parity (8 verdicts, redaction, batch SSE/pause/resume/cancel, unprobed=`null`) + Standalone (multipart WAV STT upload to `/v1/audio/transcriptions` honoring `x-9r-preferred-connection`) | `kv` tables | `autoTestScheduler` disabled when `NODE_FALLBACK_URL` is set |
| OpenAI, Anthropic, Responses & Gemini proxy (`/v1/*`, `/v1beta/*`) & media (`embeddings`, `images`, `audio/speech`, multipart `audio/transcriptions`, `video/generations`), `/api/media-proxy` allowlist | `routes/v1/*`, `routes/media-proxy` | **Implemented** | Parity (`emb`, `img`, `tts`, `vid`, abort on disconnect) + Standalone (multipart WAV `transcriptions` w/ `x-9r-preferred-connection` + `media-proxy` `400`/`403`) | Dual SQLite/PG | Live paid upstreams untested |
| Wire translators (OpenAI ↔ Anthropic, Gemini, Responses, CommandCode, Qoder, Kiro, Grok Web, Perplexity Web, Antigravity `v1internal`, Cursor Connect-RPC protobuf + gzip/zlib/raw-deflate) | `open-sse/translator/*`, `executors/*`, `utils/cursorProtobuf.js` | **Implemented** | Unit (`34/34`) + Parity + Standalone native mock tests (including chunk-boundary gzip Cursor frame with text + thinking + tool call) | None | Live-provider quirks untested |
| All 106 provider executors including `qoder` (COSY RSA PKCS#1 v1.5 + AES-128-CBC + MD5 + `/algo/api/v2/model/list` 1h cache) & `cursor` (Connect-RPC + Jyh cipher checksum) | `open-sse/executors/*`, `lib/qoder/*`, `utils/cursorChecksum.js` | **Implemented** (Live-Unverified) | Unit (`test_qoder_cosy_headers_with_real_pubkey_and_md5`, `test_cursor_checksum_and_protobuf_request`, `test_proprietary_executors_fallback_status`) + Standalone COSY & Cursor Connect-RPC mocks | `providerConnections` | **Live-Unverified** against real `api3.qoder.sh` / `api2.cursor.sh` / provider APIs |
| OAuth registry, PKCE S256, GitLab PAT, iFlow cookie, token imports (`codex`, `cursor`, `kiro`), Qoder PKCE device-code/poll, Kiro AWS SSO device-code/poll & social OAuth, Cursor `state.vscdb` auto-import, Kiro `~/.aws/sso/cache` auto-import | `routes/oauth/*`, `lib/oauth/services/*` | **Implemented** (Live-Unverified) | Unit + Parity + Standalone (temp SQLite `state.vscdb`, temp `kiro-auth-token.json`, mock Qoder poll, mock Kiro OIDC & social exchange) | `providerConnections`, `oauth_sessions` | Live provider OAuth roundtrips untested |
| Web fetch (`/v1/web/fetch`, `/api/v1/web/fetch`) & Web search (`/v1/search`, `/api/v1/search`) | `routes/v1/web/fetch`, `search` | **Implemented** | Parity SSRF guard (`127.0.0.1`, `[::1]`, `169.254.169.254` → `400`) + Standalone (`/api/v1/web/fetch` 200 HTML/title + SSRF, `tavily`, `searxng`) | `providerConnections` | Redirects disabled, 10s timeout, 2 MiB body cap |
| Usage stats, chart, stream SSE, history, logs, request-details, `usage/{connectionId}`, pricing, tags | `routes/usage/*`, `pricing`, `tags` | **Implemented** | Parity (`totalRequests=13`, chart, SSE) | `usageHistory`, `kv` | Standalone quota polling inactive |
| Translator console logs, SSE stream, allowlisted `load`/`save`, live replay `POST /api/translator/send` | `routes/translator/*` | **Implemented** | Parity (`../package.json`=`400`) + Standalone (`translator/send`=`200`) | In-memory + `logs/translator/` | None |
| CLI tools statuses, 12 JSON config writers, Cowork MCP registry (1h cache) & tools probe (SSRF-guarded), `cowork-settings` (`POST` disabled `403`) | `routes/cli-tools/*` | **Implemented** | Parity (`all-statuses`) + Standalone (`claude-settings` backup/restore, MCP registry filter, JSON+SSE tool probe, `cowork-settings` `GET=200`/`POST=403`) | Local `$HOME` JSON files | `POST /api/cli-tools/cowork-settings` intentionally returns `403 "Cowork is disabled"` (RCE safeguard) |
| Antigravity MITM (`GET` status, `GET/PUT` aliases gated on DNS enabled) | `routes/cli-tools/antigravity-mitm/*` | **Partial** (privileged ops **`403`**) | Parity (`GET /alias=200`) + Standalone (`GET=200`, `POST=403`, `PUT /alias=403` when DNS off) | `kv:mitmAlias`, `kv:mitm/dnsStatus` | Modifying `/etc/hosts`, OS root CA, or `:443` requires host root and honestly returns `403` |
| Tunnels (`cloudflared`, `tailscale`) | `routes/tunnel/*` | **Implemented** (requires external binary) | Standalone (`status` `runtime: "rust"`, `tailscale-check=200`, `enable=501` when binary absent, `tailscale-install=501`) | External binaries | Direct `tokio::process::Command` (zero shell); `tailscale-install` disabled (`501`) |
| Ammail TempMail client & webhook (`settings`, `list-domains`, `test-connection`, `inbox-create/delete`, `webhook-register/test`, constant-time HMAC-SHA256 webhook verification, OTP extraction & SQLite/PG persistence, `/otps/{id}`, `auto-deploy` → `501`) | `routes/automation/ammail*` | **Implemented / Partial** (`auto-deploy` **`501`**) | Standalone (`settings`, `test-connection`, `inbox-create`, `inbox-delete`, HMAC webhook verify + OTP DB CRUD, `GET /otps/{id}` mark-used, `POST delete`, `auto-deploy=501`) | `settings`, `ammailOtps` | `auto-deploy` requires external `npx wrangler` CLI (`501`) |
| TTS voices (`/api/media-providers/tts/{voices,deepgram/voices,elevenlabs/voices,inworld/voices,minimax/voices}`, `/v1/audio/voices`) & MCP SSE bridge | `routes/media-providers/tts/*`, `mcp/*` | **Implemented / Partial** | Standalone (`edge-tts`, `openai`, `deepgram`, `elevenlabs`, `inworld`, `minimax`, `mcp initialize=200`) | `providerConnections`, in-memory | Full MCP plugin tool execution not ported |
| Leonardo admin config (`GET/PUT/POST`: `add-model`, `update-model`, `delete-model`) | `routes/automation/leonardo` | **Implemented** | Standalone (`add` → `update` → `get` → `delete` KV roundtrip) | `kv:leonardo/admin_config` | None |
| Browser automation (`cloudflare-ai`, `codebuddy`, `/api/automation/codebuddy/*`) | `routes/automation/*` | **External Runtime (`501`)** | Standalone (`codebuddy/*=501`, `cloudflare-ai=501`) | `codebuddyAccounts`, `codebuddyJobs` | Requires Playwright/Chromium/noVNC external runtime |
| Static SPA (`frontend/dist`) | Express static | **Implemented** | Standalone + Parity (`/` `200`, hashed assets `immutable`, traversal safe) | None | Unchanged React frontend bundle |
| Hybrid Strangler-Fig fallback proxy | `routes/fallback.rs` | **Implemented** (opt-in only) | Parity (`/api/__unrouted_fallback_probe__` proxied, loop guard `508`) | `NODE_FALLBACK_URL` | Disabled in standalone Rust mode |

---

## 4. Verification Commands & Exact Results (`2026-12-27`)

| Command | Result |
|---|---|
| `CARGO_BUILD_JOBS=2 cargo test --manifest-path backend-rust/Cargo.toml` | **34/34 passed, 0 failed** (`0.01s`) — includes `classify_http_status` ordering, WAV probe, Qoder COSY headers/MD5, Cursor Connect-RPC checksum & protobuf |
| `CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml` | **Succeeded in `3m 51s`** (`14,526,816` bytes stripped binary, 0 errors) |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/standalone-rust-test.mjs` *(Node stopped, `NODE_FALLBACK_URL` unset)* | **23/23 passed, 0 failed** — covers Ammail HMAC-SHA256 webhook + OTP DB persistence & `auto-deploy=501`, `weavy/pool`, 4 TTS voice providers (`deepgram`, `elevenlabs`, `inworld`, `minimax`), `/api/v1/web/fetch`, multipart WAV STT probe, combo cycle + confirmed-failure-only removal (`force=400`, `stale=409`, `invalid_response` protected), Qoder COSY + device poll, Cursor Connect-RPC gzip frame, Cursor/Kiro auto-imports, Kiro OIDC/social, proxy pool deployers, Cowork/MITM `403`s, `codebuddy/*` `501`s, SQLite backup/restore/rollback |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/parity-test.mjs` | **33/33 passed, 0 failed** — identical DB seeded by Node, verified across auth/cookie/redaction, SSRF guards, all media endpoints, STT multipart WAV upload + `x-9r-preferred-connection`, 8 model-test verdicts, combo removal safety, usage/chart/SSE, translator paths, and fallback `508` loop guard |
| `RUST_BIN=backend-rust/target/release-fast/ultraroute-backend node scripts/benchmark-backends.mjs` | **Succeeded, 0 errors** across all workloads (results below) |

---

## 5. Measured Benchmarks (Node vs Rust, `release-fast`)

Measured on `2026-12-27T14:22:10.841Z` (`linux x64`, 4 CPUs, Node `v22.24.0`, Rust `release-fast`: `opt-level=2` crate / `opt-level=1` deps / `lto=false` / `codegen-units=16`, identical temp SQLite DB & local mock upstream, `0` errors on all workloads):

| Metric / Workload | Node (Express) | Rust (Axum, `release-fast`) | Observed Difference |
|---|---:|---:|---|
| RSS Memory (before / after) | 233.75 / 253.98 MiB | **24.61 / 48.15 MiB** | **5.27× lower peak RSS** (9.50× lower idle) |
| CPU Time (`ps cputime`) | `00:00:04` | `00:00:00` (<1s rounded) | Lower CPU usage |
| `GET /api/health` (200 req, c=20) | **1552.6 req/s** (p50 12.42ms, p95 18.72ms, p99 22.57ms) | 1332.6 req/s (p50 14.58ms, p95 21.82ms, p99 35.72ms) | Node slightly higher on trivial JSON (`1.17×`) |
| `GET /v1/models` (200 req, c=20) | 1124.1 req/s (p50 17.08ms, p95 23.75ms, p99 28.66ms) | **1987.8 req/s** (p50 7.08ms, p95 27.98ms, p99 31.46ms) | **1.77× throughput**, 2.41× lower p50 |
| `POST /v1/chat/completions` non-stream (100 req, c=10) | 193.5 req/s (p50 49.91ms, p95 61.84ms, p99 78.51ms) | **768.9 req/s** (p50 11.14ms, p95 29.30ms, p99 32.67ms) | **3.97× throughput**, 4.48× lower p50 |
| `POST /v1/chat/completions` SSE concurrent (40 req, c=8) | 155.8 req/s (p50 44.13ms, p95 72.23ms, p99 76.46ms) | **656.2 req/s** (p50 11.44ms, p95 16.09ms, p99 17.15ms) | **4.21× throughput**, 3.86× lower p50 |
| SSE TTFT (30 sequential samples) | p50 5.89ms, p95 11.04ms, p99 11.86ms | **p50 3.52ms, p95 6.91ms**, p99 23.39ms | **1.67× lower p50**, 1.60× lower p95 (higher single p99 tail sample) |

*Caveat:* Benchmarks measure **local gateway overhead** against a mock upstream. Production latency is dominated by upstream AI provider response times.

---

## 6. Database Compatibility, Backup & Rollback

### SQLite (Verified End-to-End + Rollback)
- Node (`node:sqlite`, `schemaVersion: 2`, 14 tables) creates/seeds DB; Rust (`sqlx-sqlite`) opens the exact same file cleanly (`33/33` parity).
- **Backup/restore/rollback verified (`scripts/standalone-rust-test.mjs`):** stopped Rust, copied `DATA_DIR/db/*`, restarted and inserted `rollback-sentinel` API key (`2` keys total), stopped Rust, restored backup files, restarted Rust → `baseline-key` present, `rollback-sentinel` gone (`1` key restored).

### PostgreSQL (Partial — Read-Only Previously Verified; Staging Writes Unverified)
- Prior read-only check verified connectivity to the Supabase/Supavisor pooler (port `6543`, `schemaVersion: 2`, `14/14` tables).
- `statement_cache_capacity(0)` + `.persistent(false)` + parameterized `$1..$N` queries are configured across `backend-rust/src/db.rs` (including `ammailOtps` CRUD).
- **Not yet verified:** Staging PostgreSQL **write** tests and concurrent load tests remain unverified because this container has no local Postgres/Docker runtime (`which psql pg_isready postgres docker` → none installed) and `.env`'s `DATABASE_URL` targets the live pooler on port `6543` (never write-tested destructively).

### Default Deployment & Rollback Procedure
- **Default Production Cutover (Active):** `Dockerfile`, `docker-compose.yml`, `railway.toml`, `Procfile`, `scripts/start-rust.sh`, and `package.json` (`"start"`) launch the Rust/Axum backend serving `frontend/dist` directly, with `NODE_FALLBACK_URL` unset and no Node/Express or Python runtime required.
- **Volume Continuity (`9router-v3_9router-data`):** `docker-compose.yml` preserves `name: 9router-v3` and `volumes: 9router-data:` (`9router-v3_9router-data`) so existing Node Compose deployments keep their `/data` volume seamlessly. `docker-compose.rust.yml` keeps `name: ultraroute-rust` (`ultraroute-rust_9router-data`) with explicit volume migration instructions in `DEPLOYMENT.md`.
- **Node Rollback Preserved:** `backend/`, `Dockerfile.node`, `docker-compose.node.yml` (sharing `9router-v3_9router-data`), and `npm run start:node` remain intact for immediate rollback (`docker compose down && docker compose -f docker-compose.node.yml up -d --build`).
- **Hybrid Opt-In:** `docker compose -f docker-compose.rust.yml --profile fallback up -d --build` (requires explicitly setting `NODE_FALLBACK_URL=http://app-node:3001`).

---

## 7. Remaining Honest `501` / `403` Items & Verification Caveats

1. **External runtimes / executables (`501`):**
   - `codebuddy` (`/api/automation/codebuddy*`) and `cloudflare-ai` (`/api/automation/cloudflare-ai`) automation (`501`): require external Playwright/Chromium/noVNC runtime.
   - `POST /api/automation/ammail` with `action: "auto-deploy"` (`501`): requires external `npx wrangler` CLI deployment.
   - `POST /api/tunnel/enable` and `tailscale-enable` (`501` when `cloudflared`/`tailscale` binaries are absent); `tailscale-install` intentionally returns `501` (no automated package installation).
2. **Intentionally restricted security boundaries (`403`):**
   - `POST /api/cli-tools/cowork-settings` (`403 "Cowork is disabled"`, matching Node RCE safeguard).
   - `POST/PATCH/DELETE /api/cli-tools/antigravity-mitm` (`403`, privileged `/etc/hosts`, root CA, `:443` operations).
   - `PUT /api/cli-tools/antigravity-mitm/alias` (`403` when MITM DNS is disabled).
3. **Unverified external targets in this environment:**
   - **Live-provider credentials:** Qoder COSY, Cursor Connect-RPC, Kiro OIDC/social, Ammail live API, OIDC IdP browser login, Cloudflare/Deno/Vercel deployers, TTS voices, and web search/fetch were verified against **local mocks** (live provider credentials not exercised).
   - **Disposable staging PostgreSQL writes:** SQLite schema parity and backup/restore/rollback passed (`23/23` standalone, `33/33` parity). Staging PostgreSQL write/load tests were skipped because no local Postgres/Docker daemon exists in this container and `.env` targets a remote pooler (`port 6543`).
   - **Container runtime build (`docker build`):** `docker` CLI is not installed in this container, so `Dockerfile` / `Dockerfile.node` / `docker-compose*.yml` syntax and volume continuity were verified by inspection while `scripts/start-rust.sh` (`Procfile` / `npm start`) + Rust binary + `npm run start:node` rollback were verified directly on host Linux.
