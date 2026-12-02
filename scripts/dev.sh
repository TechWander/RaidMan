#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

need cargo
need node
need npm

mkdir -p "$ROOT/.state"
export RAIDMAN_BACKEND="${RAIDMAN_BACKEND:-simulation}"
export RAIDMAN_BIND="${RAIDMAN_BIND:-127.0.0.1:8787}"
export RAIDMAN_ADMIN_USER="${RAIDMAN_ADMIN_USER:-admin}"
export RAIDMAN_ADMIN_PASSWORD="${RAIDMAN_ADMIN_PASSWORD:-raidman-development-password}"
export RAIDMAN_JWT_SECRET="${RAIDMAN_JWT_SECRET:-raidman-development-jwt-secret-change-me}"
export RAIDMAN_SLOT_REGISTRY="${RAIDMAN_SLOT_REGISTRY:-$ROOT/.state/slots.json}"
export RAIDMAN_STATE_FILE="${RAIDMAN_STATE_FILE:-$ROOT/.state/simulation.json}"
export RAIDMAN_WEB_ROOT="${RAIDMAN_WEB_ROOT:-$ROOT/web/dist}"

if [[ "${SKIP_WEB_BUILD:-0}" != "1" ]]; then
  if [[ ! -d "$ROOT/web/node_modules" ]]; then
    npm --prefix "$ROOT/web" ci
  fi
  npm --prefix "$ROOT/web" run build
fi

log "开发服务监听 $RAIDMAN_BIND，后端=$RAIDMAN_BACKEND"
log "用户名: $RAIDMAN_ADMIN_USER；默认密码仅用于本地开发"
cd "$ROOT"
exec cargo run -p raidman-cli --bin raidman -- serve
