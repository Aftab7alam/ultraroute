#!/bin/sh
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"

if [ -x "$ROOT_DIR/backend-rust/target/release/ultraroute-backend" ]; then
  BIN="$ROOT_DIR/backend-rust/target/release/ultraroute-backend"
elif [ -x "$ROOT_DIR/backend-rust/target/release-fast/ultraroute-backend" ]; then
  BIN="$ROOT_DIR/backend-rust/target/release-fast/ultraroute-backend"
elif [ -f "$ROOT_DIR/backend-rust/target/release/ultraroute-backend" ]; then
  chmod +x "$ROOT_DIR/backend-rust/target/release/ultraroute-backend"
  BIN="$ROOT_DIR/backend-rust/target/release/ultraroute-backend"
elif [ -f "$ROOT_DIR/backend-rust/target/release-fast/ultraroute-backend" ]; then
  chmod +x "$ROOT_DIR/backend-rust/target/release-fast/ultraroute-backend"
  BIN="$ROOT_DIR/backend-rust/target/release-fast/ultraroute-backend"
else
  echo "Ultraroute Rust binary not found." >&2
  echo "Build it first with: cargo build --release --manifest-path backend-rust/Cargo.toml" >&2
  exit 1
fi

export PORT="${PORT:-3000}"
export FRONTEND_DIST="${FRONTEND_DIST:-$ROOT_DIR/frontend/dist}"

if [ "${ENABLE_NODE_FALLBACK:-false}" != "true" ]; then
  unset NODE_FALLBACK_URL
fi

cd "$ROOT_DIR"
exec "$BIN"
