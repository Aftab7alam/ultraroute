# Ultraroute Linux Deployment

This guide covers a manual production deployment on Debian, Ubuntu, or Armbian using systemd and Nginx running the default **Rust backend** (`ultraroute-backend`) serving the built React UI (`frontend/dist`). For Docker, Railway, or Render deployments, see [`DEPLOYMENT.md`](../DEPLOYMENT.md).

## Requirements

- Rust toolchain (`rustup` / `cargo` / `rustc`) + `pkg-config`, `libssl-dev` (build time)
- Node.js 20+ and `npm` (build-time only for `frontend/dist`, or for Node rollback)
- Git
- Nginx
- Optional: `cloudflared` or `tailscale` binaries on `PATH` for tunnel features
- Optional (Node rollback / Python automation only): Node 22 + Python 3.10+ for Playwright browser automation routes

## Recommended Layout

```text
/mnt/hdd/
├── ultraroute/       # Application source
└── .9router-v3/      # Database, secrets, logs, and runtime data (DATA_DIR)
```

## Clone and Install

```bash
cd /mnt/hdd
git clone <your-repo-url> ultraroute
cd ultraroute
npm install --no-audit --no-fund
```

## Configure the Environment

```bash
cp .env.example .env
nano .env
```

Set:

```env
PORT=20128
DATA_DIR=/mnt/hdd/.9router-v3
FRONTEND_DIST=/mnt/hdd/ultraroute/frontend/dist
JWT_SECRET=replace-with-a-long-random-secret
INITIAL_PASSWORD=replace-with-a-secure-password
API_KEY_SECRET=replace-with-a-long-random-secret
# Optional external PostgreSQL instead of SQLite:
# DATABASE_URL=postgresql://USER:PASS@HOST:5432/DB
# PG_POOL_MAX=8
# PG_ACQUIRE_TIMEOUT_SECS=15
```

When using hosted PostgreSQL (e.g. **Supabase Session Pooler** for long-running instances on port `5432`), keep `PG_POOL_MAX` conservative (`4`–`8`) so pooler connection slots are never exhausted.

Create the data directory:

```bash
mkdir -p /mnt/hdd/.9router-v3
```

## Build (Frontend + Rust Release Binary)

```bash
npm run build
# Runs: npm run build --workspace=9router-frontend && cargo build --release --manifest-path backend-rust/Cargo.toml
```

On low-RAM boards (2–4 GiB RAM without swap), use the non-LTO `release-fast` profile instead:

```bash
npm run build:frontend
CARGO_BUILD_JOBS=2 cargo build --profile release-fast --manifest-path backend-rust/Cargo.toml
```

## systemd Service (Rust default)

Create `/etc/systemd/system/ultraroute.service`:

```ini
[Unit]
Description=Ultraroute Rust Backend
After=network.target

[Service]
Type=simple
User=root
WorkingDirectory=/mnt/hdd/ultraroute
EnvironmentFile=/mnt/hdd/ultraroute/.env
ExecStart=/bin/sh /mnt/hdd/ultraroute/scripts/start-rust.sh
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Enable and start the service:

```bash
systemctl daemon-reload
systemctl enable --now ultraroute
systemctl status ultraroute
```

Verify:

```bash
curl -s http://127.0.0.1:20128/api/health   # expect "runtime":"rust"
```

## Node.js Rollback Service (if needed)

1. Stop `ultraroute` and back up `/mnt/hdd/.9router-v3/db/data.sqlite` (or run `pg_dump` if using PostgreSQL).
2. Build the Node backend: `npm run build:node`.
3. Update `ExecStart` to `/usr/bin/npm run start:node` (or invoke `node --loader ./bin/alias-loader.mjs dist/server.js` from `/mnt/hdd/ultraroute/backend`) and restart systemd.

## Nginx Reverse Proxy

Create `/etc/nginx/sites-available/ultraroute`:

```nginx
server {
    listen 80;
    server_name _;

    location / {
        proxy_pass http://127.0.0.1:20128;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_buffering off;
        proxy_cache off;
        proxy_read_timeout 300s;
    }
}
```

Enable the site:

```bash
ln -s /etc/nginx/sites-available/ultraroute /etc/nginx/sites-enabled/ultraroute
nginx -t
systemctl reload nginx
```

The Rust server serves `frontend/dist` directly, so Nginx proxies all traffic to the backend port.

## Database Backup and Migration

The SQLite database lives at `${DATA_DIR}/db/data.sqlite`. Back it up before updates or rollbacks:

```bash
systemctl stop ultraroute
cp -a /mnt/hdd/.9router-v3/db "/mnt/hdd/ultraroute-db-backup-$(date +%F)"
systemctl start ultraroute
```

## Updating

```bash
cd /mnt/hdd/ultraroute
git pull --ff-only
npm install --no-audit --no-fund
npm run build
systemctl restart ultraroute
```
