# syntax=docker/dockerfile:1

# ─── Default Production Dockerfile for Ultraroute (Rust/Axum backend) ───────
# Multi-stage build:
#   1) Build existing React dashboard unchanged (`frontend/dist`)
#   2) Compile Rust backend binary (`backend-rust/target/release/ultraroute-backend`)
#   3) Minimal Debian Bookworm slim runner with non-root user (no Node/Python at runtime)
#
# Rollback: `Dockerfile.node` retains the previous Node/Express build.
# Build:    docker build -t ultraroute .
# Run:      docker run --env-file .env -p 3000:3000 -v 9router-data:/data ultraroute

FROM node:22-alpine AS frontend-builder
WORKDIR /app
COPY package.json package-lock.json* ./
COPY frontend/package.json frontend/package.json
COPY backend/package.json backend/package.json
COPY backend/open-sse/package.json backend/open-sse/package.json
COPY backend/open-sse ./backend/open-sse
RUN if [ -f package-lock.json ]; then npm ci; else npm install --no-audit --no-fund; fi
COPY frontend ./frontend
RUN npm run build --workspace=9router-frontend

FROM rust:1-slim-bookworm AS rust-builder
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates && rm -rf /var/lib/apt/lists/*
COPY backend-rust/Cargo.toml backend-rust/Cargo.lock ./backend-rust/
COPY backend-rust/config ./backend-rust/config
COPY backend-rust/src ./backend-rust/src
RUN cargo build --release --locked --manifest-path backend-rust/Cargo.toml

FROM debian:bookworm-slim AS runner
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/* \
  && groupadd -r appgroup && useradd -r -g appgroup -d /app appuser \
  && mkdir -p /data && chown -R appuser:appgroup /app /data

ENV PORT=3000
ENV DATA_DIR=/data
ENV FRONTEND_DIST=/app/frontend/dist

COPY --from=rust-builder /build/backend-rust/target/release/ultraroute-backend /app/ultraroute-backend
COPY --from=frontend-builder /app/frontend/dist /app/frontend/dist
RUN chown -R appuser:appgroup /app

USER appuser
# NOTE: no VOLUME instruction on purpose — Railway rejects it.
# Mount /data via compose volumes / platform volumes instead.
EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
  CMD curl -fsS "http://127.0.0.1:${PORT:-3000}/api/health" || exit 1

CMD ["/app/ultraroute-backend"]
