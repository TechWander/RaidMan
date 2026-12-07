#!/usr/bin/env bash
# 高级 CLI 的错误修复建议（hint）契约：
#   1) 默认输出里错误行之后要追加一行 `raidman: 提示：…`；
#   2) `--quiet`/`--json` 是脚本与机器可读通道，必须只剩错误本身；
#   3) 兼容入口 `raidman-mdadm` 的输出要与上游逐字一致，绝不能出现提示行。
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

RAIDMAN_BIN="${RAIDMAN_CLI_BIN:-$ROOT/target/release/raidman}"
NATIVE_BIN="${RAIDMAN_NATIVE_BIN:-$ROOT/target/release/raidman-mdadm}"
[[ -x "$RAIDMAN_BIN" ]] || fail "raidman 二进制不可执行: $RAIDMAN_BIN"
[[ -x "$NATIVE_BIN" ]] || fail "兼容二进制不可执行: $NATIVE_BIN"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# 不存在的阵列：稳定命中“未找到阵列”这条有建议的错误。
run_cli() { # run_cli <flags...>
  set +e
  LC_ALL=C "$RAIDMAN_BIN" "$@" >"$tmp/out" 2>"$tmp/err"
  set -e
}

expect_hint() { # expect_hint <label> <yes|no> <args...>
  local label="$1" want="$2"
  shift 2
  run_cli "$@"
  if grep -q '^raidman: 提示：' "$tmp/err"; then
    [[ "$want" == "yes" ]] || fail "$label 不该输出提示行：$(tr '\n' ' ' <"$tmp/err")"
  else
    [[ "$want" == "no" ]] || fail "$label 缺少提示行：$(tr '\n' ' ' <"$tmp/err")"
  fi
  grep -Fq '未找到阵列' "$tmp/err" || fail "$label 错误正文丢失：$(tr '\n' ' ' <"$tmp/err")"
  log "通过: $label"
}

expect_hint "默认输出带修复建议" yes diagnose raidman-hints-absent
expect_hint "--quiet 抑制提示" no --quiet diagnose raidman-hints-absent
expect_hint "--json 抑制提示" no --json diagnose raidman-hints-absent

# 兼容入口同一条错误路径（--detail 不存在的阵列）必须只有上游风格文案。
set +e
LC_ALL=C "$NATIVE_BIN" --detail /dev/raidman-hints-absent >"$tmp/nout" 2>"$tmp/nerr"
set -e
if grep -q '提示' "$tmp/nerr"; then
  fail "raidman-mdadm 输出了修复建议，破坏与上游的逐字一致"
fi
log "通过: raidman-mdadm 不输出提示"

log "错误提示契约通过"
