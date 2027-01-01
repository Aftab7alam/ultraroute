# Ultraroute — Production Deployment Guide

Single-service deployment: one **Rust (Axum)** binary serves **both** the API (`/api`, `/v1`, `/v1beta`) and the built React dashboard SPA from `frontend/dist`. Production runtime does not run Node.js, Express, `NODE_FALLBACK_URL`, or Python.

- **Default Stack:** Rust/Axum backend (`backend-rust/`, compiled to `ultraroute-backend`) · Vite + React dashboard (`frontend/`, built to `frontend/dist` at build time)
- **Rollback Stack:** Preserved Node 22 + Express 5 backend (`Dockerfile.node`, `docker-compose.node.yml`, `npm run start:node`)
- **Container port:** `3000` by default, overridable via `PORT` (Railway/Render inject it automatically)
- **Health endpoint (no auth):** `GET /api/health` → `{"status":"ok","version":"3.0.0","runtime":"rust",...}`
- **Database:** SQLite by default (`${DATA_DIR}/db/data.sqlite`), PostgreSQL when `DATABASE_URL` is set. Migrations run automatically and additively on boot (`schemaVersion: 2`).

## 1. Requirements

- Docker 24+ (or any OCI runtime) for container runs (handles Rust + frontend builds inside multi-stage `Dockerfile`)
- Building/running locally without Docker: Rust toolchain (`cargo` / `rustc`) + Node.js 20+ (build-time only for `frontend/dist` and development tests)
- 512 MB RAM minimum (Rust RSS ~25–50 MiB), 1+ GB recommended for image builds

## 2. Environment variables

Copy `.env.example` to `.env` and set secrets. Never commit `.env`.

| Variable | Required | Purpose |
|---|---|---|
| `INITIAL_PASSWORD` | **Yes (first boot)** | Dashboard password until changed in-app |
| `PORT` | No (default `3000`) | Listen port; Railway/Render inject automatically |
| `DATA_DIR` | No (default `/data` in Docker, `~/.9router-v3` locally) | SQLite dir, generated secrets, logs |
| `FRONTEND_DIST` | Docker `/app/frontend/dist` | Built React SPA directory served by Rust |
| `JWT_SECRET` / `API_KEY_SECRET` | Recommended | Auto-generated into `DATA_DIR` if unset; set explicitly for multi-instance |
| `DATABASE_URL` | No | `postgresql://USER:PASS@HOST:PORT/DB` → uses PostgreSQL instead of SQLite |
| `PG_POOL_MAX` | No (default `8`) | PostgreSQL max pool connections (`1..32`); keep conservative (`4–8`) on Supabase Session Pooler |
| `PG_ACQUIRE_TIMEOUT_SECS` | No (default `15`) | Max seconds waiting for a pooled PG connection (`2..120`) |
| `PG_IDLE_TIMEOUT_SECS` | No (default `60`) | Seconds before idle PG connections close (`5..3600`) |
| `PG_MAX_LIFETIME_SECS` | No (default `900`) | Max lifetime of a pooled PG connection in seconds (`30..7200`) |
| `AUTH_COOKIE_SECURE` | No | `true` only when serving HTTPS directly (keep `false` behind a TLS proxy) |
| `REQUIRE_API_KEY` | No | `true` = require an API key (`sk-...`) for `/v1` traffic |
| `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | No | Outbound proxy for upstream providers |
| `ENABLE_REQUEST_LOGS` | No | Verbose API request logging toggle |

## 3. Local Docker build & run (Rust default)

```bash
# Build default Rust image
docker build -t ultraroute .

# Run (SQLite, persistent volume)
docker run -d --name ultraroute \
  --env-file .env \
  -p 3000:3000 \
  -v 9router-data:/data \
  --restart unless-stopped \
  ultraroute
```

With Docker Compose (preserves project `9router-v3` and volume `9router-v3_9router-data`):

```bash
docker compose up -d --build
```

Verify:

```bash
docker ps                                     # STATUS should become healthy (~30s)
curl -s http://localhost:3000/api/health      # expect "runtime":"rust" and "status":"ok"
curl -s http://localhost:3000/ | head -c 200  # built React dashboard HTML
```

## 4. Database setup, Volume Continuity & Backups

Migrations run additively at startup on both SQLite and PostgreSQL (`schemaVersion: 2`, 14 tables). Never share one active SQLite file between two running instances simultaneously.

### Backup before upgrading or rolling back

- **SQLite (Docker volume):**
  ```bash
  docker compose stop app
  docker run --rm -v 9router-v3_9router-data:/data -v "$PWD":/backup alpine \
    tar czf "/backup/ultraroute-data-$(date +%F-%H%M).tar.gz" -C /data .
  docker compose start app
  ```
- **SQLite (direct `docker cp`, stop writes first):**
  ```bash
  docker compose stop app
  docker cp "$(docker compose ps -q app)":/data/db/data.sqlite "./backup-$(date +%F).sqlite"
  docker compose start app
  ```
- **PostgreSQL:**
  ```bash
  pg_dump "$DATABASE_URL" -Fc -f "ultraroute-pg-$(date +%F-%H%M).dump"
  ```

### Migrating between `ultraroute-rust` and `9router-v3` Docker volumes

- `docker-compose.yml` (Rust default) and `docker-compose.node.yml` (Node rollback) both use project **`9router-v3`** and named volume **`9router-v3_9router-data`**. Existing Node Compose deployments keep their `/data` volume automatically on upgrade.
- If you previously ran the experimental `docker-compose.rust.yml` (`name: ultraroute-rust`), its data lives in **`ultraroute-rust_9router-data`**. Copy that volume into `9router-v3_9router-data` before switching to `docker-compose.yml`:
  ```bash
  docker compose -f docker-compose.rust.yml down
  docker volume create 9router-v3_9router-data
  docker run --rm -v ultraroute-rust_9router-data:/from -v 9router-v3_9router-data:/to alpine \
    sh -c 'cp -a /from/. /to/'
  docker compose up -d --build
  ```

- **PostgreSQL:** start the optional Compose DB (`docker compose --profile postgres up -d`), set `DATABASE_URL=postgresql://nine:nine@postgres:5432/9router` in `.env`, and recreate `app`.

## 5. Railway

1. Create a service from the repository — `railway.toml` forces `builder = "DOCKERFILE"` (`Dockerfile`) so Railway builds the Rust image instead of running Node via Nixpacks/npm.
2. In **Variables**, add settings from `.env.example` (`INITIAL_PASSWORD`, `JWT_SECRET`, `API_KEY_SECRET`, and optionally `DATABASE_URL`). Do **not** override `PORT` — Railway injects it and the Rust server binds `0.0.0.0:$PORT`.
3. Persistence: attach a Railway **Volume** mounted at `/data` (SQLite) or attach Railway **PostgreSQL** (`DATABASE_URL`).
4. Health check is preconfigured in `railway.toml` at `/api/health` (`60s` timeout).
5. To roll back on Railway without losing data: keep the `/data` volume or `DATABASE_URL` intact, point a service override or rollback commit to `Dockerfile.node` (or restore the pre-upgrade volume/DB backup first).

## 6. Render

1. Create a **Web Service** from the repository with Runtime **Docker** (defaults to `Dockerfile`, running `/app/ultraroute-backend`).
2. Add environment variables from `.env.example`. Leave Render's injected `PORT` unset/untouched.
3. Set **Health Check Path** to `/api/health`.
4. Persistence: attach a persistent **Disk** at `/data` (for SQLite) or set `DATABASE_URL` to a hosted PostgreSQL database (recommended).
   - **Supabase on Render:** For long-running Render instances, **Supabase Session Pooler** (IPv4-compatible session mode, typically port `5432`) is recommended as the initial setting over Transaction Pooler (`6543`), because it supports IPv4 egress while avoiding transaction-mode prepared-statement/pooler edge cases. Start with `PG_POOL_MAX=8` (or `4` on tight pooler quotas) configured exclusively in Render Environment Variables.
5. Never set `NODE_FALLBACK_URL` in production.

## 7. VPS & Local Production

### Docker on a VPS

```bash
git clone <your-repo-url> ultraroute && cd ultraroute
cp .env.example .env && nano .env   # set INITIAL_PASSWORD + secrets
docker compose up -d --build
curl -s http://localhost:3000/api/health
```

### Local non-Docker build & run (Rust backend)

```bash
npm install --no-audit --no-fund
npm run build                        # builds frontend/dist + release Rust binary
cp .env.example .env && nano .env    # set INITIAL_PASSWORD
npm start                            # runs sh ./scripts/start-rust.sh (execs Rust directly)
```

For systemd + Nginx manual Linux installs (no Docker), see [`docs/deployment-linux.md`](./docs/deployment-linux.md).

Reverse proxy (Nginx example, dashboard + SSE streaming):

```nginx
server {
  listen 80; server_name router.example.com;
  location / {
    proxy_pass http://127.0.0.1:3000;
    proxy_set_header Host $host;
    proxy_buffering off; proxy_cache off; proxy_read_timeout 300s;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
  }
}
```

Keep `AUTH_COOKIE_SECURE=false` when TLS terminates at the reverse proxy.

## 8. Node.js Rollback Procedure

The Node/Express backend (`backend/`) remains preserved for rollback:

1. **Back up persistent data first** (see Section 4 — tar `9router-v3_9router-data` / copy `data.sqlite` or run `pg_dump`).
2. **Docker Compose rollback** (uses the same `9router-v3_9router-data` volume):
   ```bash
   docker compose down
   docker compose -f docker-compose.node.yml up -d --build
   curl -s http://localhost:3000/api/health   # Node health JSON (no "runtime":"rust")
   ```
3. **Standalone Docker image rollback:**
   ```bash
   docker build -f Dockerfile.node -t ultraroute-node .
   docker rm -f ultraroute
   docker run -d --name ultraroute --env-file .env -p 3000:3000 \
     -v 9router-v3_9router-data:/data --restart unless-stopped ultraroute-node
   ```
4. **Local non-Docker rollback:**
   ```bash
   npm run build:fast && npm run start:node
   ```
5. **Restore data if needed before starting:** unpack the pre-upgrade `.tar.gz` / `.sqlite` backup into `/data` (or `pg_restore` into a clean database) while the container is stopped.

## 9. Feature Notes & External Dependencies

- Browser automation endpoints (`/api/automation/codebuddy*`, `/api/automation/cloudflare-ai`) return `501` in standalone Rust (they require external Playwright/Chromium/noVNC tooling).
- `POST /api/automation/ammail` (`action: "auto-deploy"`) returns `501` (requires external `npx wrangler`).
- Tunnel endpoints (`/api/tunnel/*`) require standalone `cloudflared` or `tailscale` binaries on `PATH` (returning `501` when absent).
