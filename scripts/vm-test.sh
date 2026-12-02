#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

need ssh
need tar
VM_HOST="${VM_HOST:-192.168.122.191}"
VM_USER="${VM_USER:-hanjun}"
printf -v quoted_user '%q' "$VM_USER"
VM_PORT="${VM_PORT:-22}"
REMOTE_ROOT="${REMOTE_ROOT:-/tmp/raidman-vm-test}"
VM_KEY="${VM_KEY:-$ROOT/.state/raidman-vm-key}"
SSH_OPTS=(-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -p "$VM_PORT")
[[ ! -f "$VM_KEY" ]] || SSH_OPTS+=(-i "$VM_KEY")

log "检查到 $VM_USER@$VM_HOST 的密钥免密 SSH"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "test \"\$(id -un)\" = $quoted_user && uname -s"

printf -v quoted_root '%q' "$REMOTE_ROOT"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "mkdir -p -- $quoted_root"
log "同步源码到虚拟机 $REMOTE_ROOT（不含构建产物）"
tar \
  --exclude='./target' \
  --exclude='./web/node_modules' \
  --exclude='./web/dist' \
  --exclude='./.git' \
  --exclude='./.state' \
  --exclude='./vm-artifacts' \
  -C "$ROOT" -cf - . | ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "tar -xf - -C $quoted_root"

log "在虚拟机运行格式、单元、前端、CLI 兼容与 API E2E 测试"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "cd -- $quoted_root && export PATH=\"\$HOME/.cargo/bin:\$PATH\" && ./scripts/test-all.sh"

if [[ "${SKIP_ROOT_TESTS:-0}" == "1" ]]; then
  log "已跳过 root loop 设备测试"
  exit 0
fi

log "检查虚拟机免密 sudo"
if ! ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" 'sudo -n true'; then
  fail "虚拟机用户无法免密 sudo；请配置权限或显式设置 SKIP_ROOT_TESTS=1"
fi

log "在虚拟机运行真实 loop 设备集成测试"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" \
  "sudo -n env RAIDMAN_ALLOW_DESTRUCTIVE=1 RAIDMAN_NATIVE_BIN=$quoted_root/target/release/raidman-mdadm RAIDMAN_BIN=$quoted_root/target/release/raidman $quoted_root/scripts/integration-test.sh"
log "虚拟机全部测试通过; 源码保留在 $REMOTE_ROOT"
