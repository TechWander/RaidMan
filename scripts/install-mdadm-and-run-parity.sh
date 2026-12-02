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

log "在虚拟机上安装上游 mdadm 包"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "sudo apt-get update && sudo apt-get install -y mdadm"

log "验证上游 mdadm 版本"
UPSTREAM_VERSION=$(ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "mdadm --version")
log "上游 mdadm 版本: $UPSTREAM_VERSION"

log "同步 parity 测试脚本到虚拟机"
printf -v quoted_root '%q' "$REMOTE_ROOT"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "mkdir -p -- $quoted_root/scripts"
tar -C "$ROOT/scripts" -cf - mdadm-parity.sh | ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "tar -xf - -C $quoted_root/scripts"

tar -C "$ROOT" -cf - scripts/common.sh | ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "tar -xf - -C $quoted_root"

tar -C "$ROOT" -cf - target/release/raidman-mdadm | ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "tar -xf - -C $quoted_root/target/release/"

log "在虚拟机上运行 mdadm parity 测试"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "cd -- $quoted_root && export PATH=\"\$HOME/.cargo/bin:\$PATH\" && sudo -n env RAIDMAN_NATIVE_BIN=$quoted_root/target/release/raidman-mdadm RAIDMAN_BIN=mdadm $quoted_root/scripts/mdadm-parity.sh"

log "parity 测试完成，正在清理虚拟机"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "sudo apt-get remove --purge -y mdadm"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "sudo rm -rf /tmp/mdadm-parity-report"

log "重新运行 vm-test.sh 确认无回归"
ssh "${SSH_OPTS[@]}" "$VM_USER@$VM_HOST" "cd -- $quoted_root && export PATH=\"\$HOME/.cargo/bin:\$PATH\" && ./scripts/vm-test.sh"

log "所有测试完成！"
