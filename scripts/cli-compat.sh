#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

NATIVE_BIN="${RAIDMAN_NATIVE_BIN:-$ROOT/target/release/raidman-mdadm}"
[[ -x "$NATIVE_BIN" ]] || fail "兼容二进制不可执行: $NATIVE_BIN"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

expect_case() {
  local label="$1" expected_status="$2" stream="$3" pattern="$4"
  shift 4
  local status
  set +e
  LC_ALL=C RAIDMAN_MDADM=/definitely/not/used RAIDMAN_MDADM_BIN=/definitely/not/used "$NATIVE_BIN" "$@" >"$tmp/stdout" 2>"$tmp/stderr"
  status=$?
  set -e
  if [[ "$status" != "$expected_status" ]]; then
    cat "$tmp/stdout" "$tmp/stderr" >&2
    fail "$label 退出码不符合预期: expected=$expected_status actual=$status"
  fi
  local file="$tmp/$stream"
  if ! grep -Fq -- "$pattern" "$file"; then
    cat "$tmp/stdout" "$tmp/stderr" >&2
    fail "$label 未在 $stream 找到预期文本: $pattern"
  fi
  log "通过: $label (exit=$status)"
}

expect_case "无参数" 1 stderr "Usage: raidman-mdadm"
expect_case "通用帮助" 0 stdout "Linux md ioctls" --help
expect_case "短帮助" 0 stdout "Usage: raidman-mdadm" -h
expect_case "详细选项" 0 stdout "Usage: raidman-mdadm" --help-options
expect_case "版本" 0 stdout "raidman-mdadm - RAIDman native" --version
expect_case "短版本" 0 stdout "raidman-mdadm - RAIDman native" -V
expect_case "未知选项" 2 stderr "未知选项" --raidman-option-does-not-exist
expect_case "缺少参数值" 2 stderr "缺少参数值" --create /dev/md0 --level
expect_case "模式选项冲突" 2 stderr "不适用于当前操作模式" --detail --run /dev/md0
expect_case "已知但未实现选项" 1 stderr "暂不支持选项 --config" --create /dev/md0 --config=/tmp/mdadm.conf missing
expect_case "不支持的 bitmap" 1 stderr "仅支持 --bitmap=none" --create /dev/md0 --level=raid1 --bitmap=internal /dev/sda /dev/sdb
expect_case "不支持的 bitmap-chunk" 1 stderr "暂不支持 --bitmap-chunk" --grow /dev/md0 --bitmap-chunk=128
expect_case "Create 帮助" 0 stdout "Usage: raidman-mdadm" --create --help
expect_case "Assemble 帮助" 0 stdout "Usage: raidman-mdadm" --assemble --help
expect_case "不存在的阵列" 1 stderr "无效的 md 阵列路径" --detail /dev/raidman-compat-does-not-exist
# Examine 的设备错误行与上游 mdadm 同文案（`mdadm:` 前缀 + cannot open / No md
# superblock detected），退出码保持 1。
expect_case "不存在的成员" 1 stderr "cannot open /dev/raidman-compat-does-not-exist" --examine /dev/raidman-compat-does-not-exist
expect_case "非块设备" 1 stderr "No md superblock detected on /dev/null" --examine /dev/null
expect_case "stop 不存在的阵列" 1 stderr "error opening /dev/md999: No such file or directory" --stop /dev/md999

log "原生兼容 CLI 契约通过；未执行 mdadm 程序"
