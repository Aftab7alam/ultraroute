# Ultraroute

> A self-hosted AI gateway: one endpoint, many providers, automatic fallback.

**Ultraroute** is an AI routing gateway and dashboard focused on trustworthy per-kind model testing, direct combo diagnostics, safe failed-model cleanup, persistent storage, and portable deployment.

## Project lineage

1. [decolua/9router](https://github.com/decolua/9router) — original routing engine and provider integrations.
2. [ahwanulm/9router-v2](https://github.com/ahwanulm/9router-v2) — Express backend and Vite/React frontend rewrite.
3. **9Router V3 by codestorm** — portable deployment, persistent storage, and dashboard reliability.
4. **Ultraroute** — trustworthy per-kind probes, direct combo testing, safe failed-model review/removal with Select All/Deselect All and Undo, provider-to-model disable cascade, and full Ultraroute branding.

## Features

- **OpenAI-compatible REST API** — chat, images, audio (TTS/STT), video, embeddings, web search: `GET /api/health`, `GET /v1/models`, `POST /v1/chat/completions`, and more.
- **Multi-provider routing** — automatic fallback, key rotation, and per-model cooldowns across OAuth, API-key, no-auth free tier, and custom OpenAI/Anthropic-compatible nodes.
- **Model discovery** — live per-connection model lists, static catalogs, custom models, and aliases with deduplication and non-truncating sync jobs.
- **Trustworthy per-kind model testing** — dedicated probes for chat, image, video, TTS, STT, embeddings, and web search with strict content-type validation, concurrent single tests, and chunked **Test All** batch runs.
- **Working / Error / Hidden / Disabled filters** — shared backend + frontend eligibility definition (`working` = latest test passed, not hidden, not blocked).
- **Provider-to-model disable cascade** — disabling a provider automatically disables its models and reconciles stale state on startup; re-enabling restores cleanly.
- **Combos with direct testing & safe cleanup** — named multi-model fallback or round-robin chains with direct combo tests, **Select All / Deselect All** review modal, paid-probe confirmation, and one-click Undo.
- **Playground & Model Tester** — searchable provider/model pickers, streaming chat with per-message attribution, and dedicated testers for image, video, TTS, STT, and embeddings.
- **SQLite or PostgreSQL** — set `DATABASE_URL` for PostgreSQL; otherwise SQLite is used automatically. Additive schema migrations run on boot.
- **Portable deployment** — local Node.js, startup scripts (`./start.sh`, `start.bat`), multi-stage Docker image, Railway, Render, and VPS.

## Supported providers and model discovery

Providers are configured in code (`backend/open-sse/config/providers.js`, `frontend/src/shared/config/providerModels.js`) plus dashboard connections stored in the database.

| Provider kind | Examples | Model list source |
|---|---|---|
| OAuth coding tools | Gemini CLI, Codex, Kiro, Qoder, Cursor, Copilot | Live upstream `models` endpoints with token refresh |
| API-key gateways | OpenRouter, DeepSeek, Groq, xAI, NVIDIA NIM, OpenCode Zen, Agnes AI, API Airforce, B.AI, Kenari, FreeModel, OrcaRouter, AnyAPI, Plugsky, ElectronHub, LLM.kiwi | Live OpenAI-shaped `/models` (+ static catalog fallback) |
| No-auth free tier | OpenCode Free | Public Zen `/v1/models` (+ curated static list) |
| Custom nodes | OpenAI/Anthropic-compatible base URLs | Live `<baseUrl>/models` |

The shared working-model definition lives in `backend/src/lib/models/eligibility.js` (`getWorkingModels`, `GET /api/models/working`), mirrored by `frontend/src/shared/utils/modelEligibility.js`.

## Model testing and working-model filters

- **Single test** (`POST /api/models/test`): runs a kind-appropriate probe per model with independent per-model loading states and duplicate guards.
- **Test All** (`POST /api/models/test-batch`): job-based with SSE + polling progress, configurable concurrency (default 4, max 10), and automatic chunking past 200 models.
- **Strict validation**: probes verify actual response shape and content types rather than treating empty or HTML error payloads as healthy.
- **Persistence**: results (`passed | failed | timeout`, latency, error, `testedAt`) persist in the database across restarts.
- **Working** = latest test `passed`, not hidden, and not blocked.

## Playground, Model Tester, and Combos

- **Playground** (`/dashboard/playground`): streaming chat against any configured model or manual model ID through `/v1/chat/completions`, stamped `via <model>`.
- **Model Tester** (`/dashboard/model-tester`): dedicated interactive testing for image, video, speech (TTS), speech-to-text (STT), embeddings, and chat models.
- **Combos** (`/dashboard/combos`): ordered fallback or round-robin chains with direct combo testing (`/api/combos/:id/test`), cancellation, a **Review failed models** modal with **Select All / Deselect All** toggle, removal of selected failed targets, and Undo support. Disabled members and models from disabled providers are excluded explicitly.

## SQLite and PostgreSQL support

- Default: SQLite at `${DATA_DIR}/db/data.sqlite` (dev default `~/.9router-v3`, Docker default `/data`).
- Set `DATABASE_URL=postgresql://USER:PASS@HOST:5432/dbname` to store **all** application data in PostgreSQL. If PostgreSQL is unreachable, the server fails fast with an actionable error instead of silently falling back.
- Migrations run automatically and additively on every boot.

> **Compatibility note:** Existing local directory defaults (`~/.9router-v3`), database/volume names, internal API headers (`x-9r-*`), default localhost key (`sk_9router`), and CLI config keys are preserved intentionally so upgrades from older installations and connected CLI tools continue working without breaking.

## Prerequisites

- Node.js 20+ and npm
- Docker 24+ (optional, for container deployment)
- `cloudflared` (auto-downloaded by `./start.sh --public` when missing)

## Environment variables

```bash
cp backend/.env.example backend/.env   # then edit INITIAL_PASSWORD + secrets
```

Key variables (`backend/.env.example` documents all):

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `INITIAL_PASSWORD` | first boot | — | Dashboard password until changed in-app |
| `PORT` | no | `3000` | Server listen port (PaaS platforms inject it) |
| `DATA_DIR` | no | `~/.9router-v3` (dev) / `/data` (Docker) | SQLite dir, logs, runtime files |
| `JWT_SECRET` / `API_KEY_SECRET` | recommended | auto-generated into `DATA_DIR` | Session and API-key signing |
| `DATABASE_URL` | no | — | Enables PostgreSQL when set |
| `AUTH_COOKIE_SECURE` | no | `false` | Set `true` only when serving HTTPS directly |
| `REQUIRE_API_KEY` | no | `false` | Require an API key for `/v1` traffic |

The backend loads `backend/.env` first, then the project-root `.env`. Existing shell, platform, and container environment variables always take precedence.

## Running locally

```bash
npm install --no-audit --no-fund
cp backend/.env.example backend/.env   # set INITIAL_PASSWORD

# Backend + frontend together:
npm run dev
# ...or individually:
npm run backend     # http://localhost:3000
npm run frontend    # http://localhost:5177
```

Production-mode local run:

```bash
npm run build && npm start   # serves API + built dashboard on PORT (default 3000)
```

Or use the guided startup scripts:

```bash
./start.sh              # installs deps if needed, checks ports, boots and waits for health
./start.sh --public     # also opens a temporary Cloudflare Quick Tunnel URL
./start.sh --no-install # fail instead of running npm install
```

Windows users can run `start.bat`.

## Docker deployment

```bash
docker build -t ultraroute .
docker run -d --name ultraroute --env-file .env -p 3000:3000 \
  -v ultraroute-data:/data --restart unless-stopped ultraroute
# or: docker compose up -d --build
curl http://localhost:3000/api/health
```

The image is multi-stage (`node:22-alpine`), runs as non-root `appuser`, includes a `HEALTHCHECK` on `/api/health`, binds `0.0.0.0`, and respects `PORT`. See [`DEPLOYMENT.md`](./DEPLOYMENT.md) for reverse-proxy and VPS guidance.

## Render / Railway deployment

- **Render:** Deploy as a Docker web service from this repository. Set environment variables from `.env.example` (leave the platform-injected `PORT`), set health check path to `/api/health`, and attach either a persistent disk at `/data` or a PostgreSQL database via `DATABASE_URL`. After pushing branding or code updates, trigger a new deploy so Render rebuilds and serves the updated `frontend/dist` bundle.
- **Railway:** Create a service from the repository (`railway.toml` detects the Dockerfile), configure variables from `.env.example`, and attach a `/data` volume or PostgreSQL plugin (`DATABASE_URL`).

## Branding assets

Optimized Ultraroute brand assets live in `frontend/public/branding/` and are copied into `frontend/dist/branding/` on every Vite build:

- `ultraroute-logo.png` (512×512 PNG, ~124 KB) — sidebar, login page, navigation, and topology views.
- `ultraroute-favicon.png` (128×128 PNG, ~10 KB) — browser tab icon.

## Frontend performance notes

- **Icon font:** `frontend/public/fonts/` stores static, subset Material Symbols fonts with `font-display: swap`.
- **Request cache:** `frontend/src/shared/utils/cachedJson.js` provides short-TTL GET caching with in-flight deduplication; mutations call `invalidateCache(...)` to keep views fresh.
- **Suspense boundary:** Placed around the `<Outlet>` in `DashboardLayout` so lazy chunk loads never unmount the sidebar or header.
- **Static asset caching:** Content-hashed `/assets/*` files are served immutable for 1 year; `index.html` and unhashed assets stay revalidated.
- **Outbound timeouts:** Provider calls go through `backend/src/lib/net/fetchWithTimeout.js` (default 15s) to prevent hung requests.

## Backup and restore

- **SQLite:** Copy `${DATA_DIR}/db/data.sqlite` (or `docker cp <container>:/data/db/data.sqlite ./backup-$(date +%F).sqlite`).
- **PostgreSQL:** Use provider snapshots or `pg_dump`.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Port busy on `./start.sh` | Stop the existing instance first |
| Login loops | Set `INITIAL_PASSWORD` in `backend/.env` and restart |
| Old logo or UI on Render | Push latest changes and trigger a fresh Render deploy |
| Data missing after switching modes | Verify `DATA_DIR` and whether `DATABASE_URL` is set |
| Model 401/403/429 | Check provider API key, OAuth connection, or quota in the dashboard |
| PostgreSQL boot error | Verify `DATABASE_URL` or unset it to use SQLite (fail-fast by design) |

## Development and testing

```bash
npm test             # runs backend + frontend test suites
npm run lint:js      # JS syntax verification
npm run build        # compiles backend TypeScript + frontend Vite bundle
```

- DB access goes strictly through `backend/src/lib/db` (`getAdapter()`).
- Chat routing: `backend/src/sse/handlers/chat.js` → `open-sse/handlers/chatCore.js` → provider executors.
- Model eligibility rules stay in sync across `backend/src/lib/models/eligibility.js` and `frontend/src/shared/utils/modelEligibility.js`.

## License and Attribution

MIT — see [`LICENSE`](./LICENSE). Original routing engine: [decolua/9router](https://github.com/decolua/9router); V2 rewrite: [ahwanulm/9router-v2](https://github.com/ahwanulm/9router-v2); V3 continuation: **codestorm**; current fork: **Ultraroute**.
