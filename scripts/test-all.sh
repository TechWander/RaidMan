#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

need cargo
need python3
if [[ "${SKIP_NPM_INSTALL:-0}" != "1" ]]; then
  need node
  need npm
fi

log "检查 Rust 格式"
cargo fmt --all -- --check
log "运行 Rust 单元与 API 测试"
cargo test --workspace --all-targets

if [[ "${SKIP_FRONTEND:-0}" != "1" ]]; then
  if [[ "${SKIP_NPM_INSTALL:-0}" != "1" ]]; then
    npm --prefix "$ROOT/web" ci
  fi
  log "检查 TypeScript"
  npm --prefix "$ROOT/web" run typecheck
  log "运行前端测试"
  npm --prefix "$ROOT/web" test
  log "构建前端"
  npm --prefix "$ROOT/web" run build
fi

log "构建 release 二进制"
cargo build --workspace --release
log "检查原生兼容 CLI 契约"
"$ROOT/scripts/cli-compat.sh"
log "检查高级 CLI 的错误修复建议契约"
"$ROOT/scripts/cli-hints.sh"
log "运行认证、RAID、分区、恢复与迁移 API 端到端测试"
"$ROOT/scripts/e2e-api.sh"

if [[ "${RUN_DESTRUCTIVE_TESTS:-0}" == "1" ]]; then
  log "运行真实 loop 设备集成测试"
  "$ROOT/scripts/integration-test.sh"
else
  log "跳过真实 loop 设备测试；设置 RUN_DESTRUCTIVE_TESTS=1 且以 root 运行可启用"
fi

log "全部自动化测试通过"
