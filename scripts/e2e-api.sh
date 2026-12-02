#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

need python3
need cargo
if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  cargo build -p raidman-cli --bin raidman --release
fi

tmp="$(mktemp -d)"
server_pid=""
cleanup() {
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

cat >"$tmp/state.json" <<'JSON'
{
  "arrays": [],
  "disks": [
    {"name":"sda","path":"/dev/sda","size_bytes":4294967296,"serial":"SERIAL-A","slot":"A","healthy":true},
    {"name":"sdb","path":"/dev/sdb","size_bytes":4294967296,"serial":"SERIAL-B","slot":"B","healthy":true},
    {"name":"sdc","path":"/dev/sdc","size_bytes":4294967296,"serial":"SERIAL-C","slot":"C","healthy":true},
    {"name":"sdd","path":"/dev/sdd","size_bytes":4294967296,"serial":"SERIAL-D","slot":"D","healthy":true},
    {"name":"sde","path":"/dev/sde","size_bytes":4294967296,"serial":"SERIAL-E","slot":"E","healthy":true}
  ],
  "commands": []
}
JSON

port="$(python3 - <<'PY'
import socket
with socket.socket() as sock:
    sock.bind(('127.0.0.1', 0))
    print(sock.getsockname()[1])
PY
)"
export RAIDMAN_E2E_URL="http://127.0.0.1:$port"
export RAIDMAN_E2E_USER="admin"
export RAIDMAN_E2E_PASSWORD="raidman-e2e-password-2026"

RAIDMAN_BACKEND=simulation \
RAIDMAN_STATE_FILE="$tmp/state.json" \
RAIDMAN_SLOT_REGISTRY="$tmp/slots.json" \
RAIDMAN_WEB_ROOT="$ROOT/web/dist" \
RAIDMAN_BIND="127.0.0.1:$port" \
RAIDMAN_ADMIN_USER="$RAIDMAN_E2E_USER" \
RAIDMAN_ADMIN_PASSWORD="$RAIDMAN_E2E_PASSWORD" \
RAIDMAN_JWT_SECRET="raidman-e2e-jwt-secret-that-is-longer-than-thirty-two-bytes" \
RAIDMAN_BCRYPT_COST=4 \
  "$ROOT/target/release/raidman" serve >"$tmp/server.log" 2>&1 &
server_pid=$!

python3 - <<'PY'
import os
import time
import urllib.request

url = os.environ['RAIDMAN_E2E_URL'] + '/health'
for _ in range(100):
    try:
        with urllib.request.urlopen(url, timeout=1) as response:
            if response.status == 200:
                break
    except Exception:
        time.sleep(0.1)
else:
    raise SystemExit('RAIDman 服务启动超时')
PY

python3 "$ROOT/scripts/e2e_api.py"
