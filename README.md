# Ultraroute

> A self-hosted AI gateway: one endpoint, many providers, automatic fallback.

**Ultraroute** is an AI routing gateway and dashboard focused on trustworthy per-kind model testing, direct combo diagnostics, safe failed-model cleanup, persistent storage, and portable deployment.

## Project lineage

1. [decolua/9router](https://github.com/decolua/9router) — original routing engine and provider integrations.
2. [ahwanulm/9router-v2](https://github.com/ahwanulm/9router-v2) — Express backend and Vite/React frontend rewrite.
3. **9Router V3 by codestorm** — portable deployment, persistent storage, and dashboard reliability.
4. **Ultraroute** — Rust/Axum production backend, trustworthy per-kind probes, direct combo testing, safe failed-model review/removal with Select All/Deselect All and Undo, provider-to-model disable cascade, and full Ultraroute branding.

## Features

- **Rust/Axum production runtime** — single compiled binary (`ultraroute-backend`) serves both `/api`/`/v1`/`/v1beta` and the built React dashboard (`frontend/dist`) with low memory overhead (~25–50 MiB RSS) and no Node/Python runtime dependency. Node/Express remains available as a documented rollback (`Dockerfile.node`, `docker-compose.node.yml`, `npm run start:node`).
- **OpenAI, Anthropic, Responses & Gemini compatible APIs** — chat, images, audio (TTS/STT), video, embeddings, web search/fetch: `GET /api/health`, `GET /v1/models`, `POST /v1/chat/completions`, `POST /v1/messages`, `POST /v1/responses`, and more.
- **Multi-provider routing** — 106 provider integrations with automatic fallback, key rotation, and per-model cooldowns across OAuth, API-key, cookie, no-auth free tier, and custom OpenAI/Anthropic-compatible nodes.
- **Model discovery** — live per-connection model lists, static catalogs, custom models, and aliases with deduplication and non-truncating sync jobs.
- **Trustworthy per-kind model testing** — dedicated probes for chat, image, video, TTS, STT (real WAV upload), embeddings, and web search with strict content-type validation, concurrent single tests, and chunked **Test All** batch runs.
- **Working / Error / Hidden / Disabled filters** — consistent backend + frontend eligibility definition (`working` = latest test passed, not hidden, not blocked).
- **Provider-to-model disable cascade** — disabling a provider automatically disables its models; re-enabling restores cleanly.
- **Combos with direct testing & safe cleanup** — named multi-model fallback or round-robin chains with multi-hop cycle detection, direct combo tests, confirmed-failure-only removal, **Select All / Deselect All** review modal, paid-probe confirmation, and one-click Undo.
- **Playground & Model Tester** — searchable provider/model pickers, streaming chat with per-message attribution, and dedicated testers for image, video, TTS, STT, and embeddings.
- **SQLite or PostgreSQL** — set `DATABASE_URL` for PostgreSQL; otherwise SQLite is used automatically. Additive schema migrations run on boot (`schemaVersion: 2`, 14 tables).

## Supported providers and model discovery

Providers are configured in `backend-rust/config/providers.json` (and `frontend/src/shared/config/providerModels.js` for the UI) plus dashboard connections stored in the database.

| Provider kind | Examples | Model list source |
|---|---|---|
| OAuth coding tools | Gemini CLI, Codex, Kiro, Qoder, Cursor, Copilot | Live upstream `models` endpoints with token refresh |
| API-key gateways | OpenRouter, DeepSeek, Groq, xAI, NVIDIA NIM, OpenCode Zen, Agnes AI, API Airforce, B.AI, Kenari, FreeModel, OrcaRouter, AnyAPI, Plugsky, ElectronHub, LLM.kiwi | Live OpenAI-shaped `/models` (+ static catalog fallback) |
| No-auth free tier | OpenCode Free | Public Zen `/v1/models` (+ curated static list) |
| Custom nodes | OpenAI/Anthropic-compatible base URLs | Live `<baseUrl>/models` |

## SQLite and PostgreSQL support

- Default: SQLite at `${DATA_DIR}/db/data.sqlite` (dev default `~/.9router-v3`, Docker default `/data`).
- Set `DATABASE_URL=postgresql://USER:PASS@HOST:5432/dbname` to store **all** application data in PostgreSQL. If PostgreSQL is unreachable, the server fails fast instead of silently falling back.
- Additive schema migrations run automatically on every boot across both SQLite and PostgreSQL.

> **Compatibility note:** Existing local directory defaults (`~/.9router-v3`), Compose project/volume names (`9router-v3_9router-data`), internal API headers (`x-9r-*`), default localhost key (`sk_9router`), and CLI config keys are preserved intentionally so upgrades from older Node deployments keep user data intact.

## Prerequisites

- **Docker deployment (recommended):** Docker 24+ (multi-stage `Dockerfile` builds `frontend/dist` and `ultraroute-backend` automatically).
- **Local non-Docker builds:** Rust (`cargo` / `rustc`) for `backend-rust/`, plus Node.js 20+ and npm for building `frontend/dist` and running development tests.
- **Optional external tools:** `cloudflared` / `tailscale` binaries for tunnel endpoints.

## Environment variables

```bash
cp .env.example .env   # then edit INITIAL_PASSWORD + secrets
```

Key variables (`.env.example` lists all):

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `INITIAL_PASSWORD` | first boot | — | Dashboard password until changed in-app |
| `PORT` | no | `3000` | Server listen port (PaaS platforms inject it) |
| `DATA_DIR` | no | `~/.9router-v3` (local) / `/data` (Docker) | SQLite dir, logs, runtime files |
| `FRONTEND_DIST` | Docker `/app/frontend/dist` | `./frontend/dist` (via `start-rust.sh`) | Built React SPA directory |
| `JWT_SECRET` / `API_KEY_SECRET` | recommended | auto-generated into `DATA_DIR` | Session and API-key signing |
| `DATABASE_URL` | no | — | Enables PostgreSQL when set |
| `AUTH_COOKIE_SECURE` | no | `false` | Set `true` only when serving HTTPS directly |
| `REQUIRE_API_KEY` | no | `false` | Require an API key for `/v1` traffic |

## Running locally

### Rust production runtime (default)

```bash
npm install --no-audit --no-fund
cp .env.example .env   # set INITIAL_PASSWORD

npm run build          # builds frontend/dist + release Rust binary
npm start              # launches Rust via ./scripts/start-rust.sh on PORT (default 3000)
```

### Node development / rollback

```bash
npm run dev            # builds frontend + Node backend and starts Express on port 3000
npm run start:node     # runs the preserved Node/Express backend (rollback)
```

## Docker deployment (Rust default)

```bash
docker build -t ultraroute .
docker run -d --name ultraroute --env-file .env -p 3000:3000 \
  -v 9router-v3_9router-data:/data --restart unless-stopped ultraroute
# or declaratively (preserves existing 9router-v3_9router-data volume):
docker compose up -d --build
curl http://localhost:3000/api/health
```

The default image uses `node:22-alpine` and `rust:1-slim-bookworm` at build time and runs on `debian:bookworm-slim` as non-root `appuser` with a `HEALTHCHECK` on `/api/health` (`0.0.0.0:$PORT`, no Node or Python at runtime).

To roll back to Node/Express using the same data volume (after backing up `/data`):

```bash
docker compose down
docker compose -f docker-compose.node.yml up -d --build
```

See [`DEPLOYMENT.md`](./DEPLOYMENT.md) for Render, Railway, VPS, volume migration, and backup/rollback details.

## Render / Railway deployment

- **Railway:** Create a service from the repository (`railway.toml` configures `DOCKERFILE` build from `Dockerfile` and `/api/health` health checks), set variables from `.env.example` (leave `PORT` platform-injected), and attach a `/data` volume or PostgreSQL plugin (`DATABASE_URL`).
- **Render:** Deploy as a **Docker** web service from this repository. Set variables from `.env.example` (leave `PORT` untouched), set health check path to `/api/health`, and attach a persistent disk at `/data` or Render PostgreSQL (`DATABASE_URL`).

## Branding assets

Optimized Ultraroute brand assets live in `frontend/public/branding/` and are copied into `frontend/dist/branding/` on every Vite build:

- `ultraroute-logo.png` — sidebar, login page, navigation, and topology views.
- `ultraroute-favicon.png` — browser tab icon.

## Backup and restore

- **SQLite:** Stop writes, then copy `${DATA_DIR}/db/data.sqlite` (or `docker cp <container>:/data/db/data.sqlite ./backup-$(date +%F).sqlite`).
- **PostgreSQL:** Use provider snapshots or `pg_dump`.

## Development and testing

```bash
cargo test --manifest-path backend-rust/Cargo.toml   # Rust unit tests
node scripts/standalone-rust-test.mjs                 # Rust-only integration & SQLite rollback tests
node scripts/parity-test.mjs                          # Node vs Rust parity tests
npm test                                              # Node backend + frontend unit tests
```

## License and Attribution

MIT — see [`LICENSE`](./LICENSE). Original routing engine: [decolua/9router](https://github.com/decolua/9router); V2 rewrite: [ahwanulm/9router-v2](https://github.com/ahwanulm/9router-v2); V3 continuation: **codestorm**; current fork: **Ultraroute**.
