#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

PREFIX="${PREFIX:-/usr/local}"
BINDIR="$PREFIX/bin"
DATADIR="$PREFIX/lib/raidman"
WEB_ROOT="$DATADIR/web"
CONFIG_DIR="${CONFIG_DIR:-/etc/raidman}"
STATE_DIR="${STATE_DIR:-/var/lib/raidman}"

need install
if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  need cargo
  need node
  need npm
  cargo build --workspace --release
  if [[ ! -d "$ROOT/web/node_modules" ]]; then
    npm --prefix "$ROOT/web" ci
  fi
  npm --prefix "$ROOT/web" run build
fi

[[ -x "$ROOT/target/release/raidman" ]] || fail "未找到 target/release/raidman，请先构建或去掉 SKIP_BUILD"
[[ -x "$ROOT/target/release/raidman-mdadm" ]] || fail "未找到 target/release/raidman-mdadm，请先构建或去掉 SKIP_BUILD"
[[ -f "$ROOT/web/dist/index.html" ]] || fail "未找到 web/dist/index.html，请先构建前端"

install -Dm755 "$ROOT/target/release/raidman" "$BINDIR/raidman"
# 以下两个路径安装的都是 Rust 原生兼容二进制，不依赖系统 mdadm。
install -Dm755 "$ROOT/target/release/raidman-mdadm" "$BINDIR/raidman-mdadm"
install -Dm755 "$ROOT/target/release/raidman-mdadm" "$DATADIR/raidman-mdadm"
install -d -m755 "$WEB_ROOT"
# Vite 产物带内容哈希，旧 chunk 不清理会一直累积；浏览器拿到旧 index.html
# 时会加载上一个版本的页面，看起来像“修改没生效”。
if [[ -d "$WEB_ROOT/assets" ]]; then
  find "$WEB_ROOT/assets" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
fi
cp -a "$ROOT/web/dist/." "$WEB_ROOT/"
install -d -m700 "$CONFIG_DIR" "$STATE_DIR"

if [[ ! -f "$CONFIG_DIR/raidman.env" ]]; then
  install -m600 "$ROOT/deploy/raidman.env.example" "$CONFIG_DIR/raidman.env"
  log "已生成 $CONFIG_DIR/raidman.env；启动前必须修改管理员密码和 JWT 密钥"
fi

log "未创建 $BINDIR/mdadm；原生兼容二进制统一使用 raidman-mdadm，避免与系统 mdadm 混淆"

if [[ "${INSTALL_SYSTEMD:-0}" == "1" ]]; then
  [[ "$(id -u)" == "0" ]] || fail "安装 systemd unit 需要 root"
  need systemctl
  install -m644 "$ROOT/deploy/raidman.service" /etc/systemd/system/raidman.service
  systemctl daemon-reload
  log "已安装 raidman.service；请编辑环境文件后执行 systemctl enable --now raidman"
fi

log "安装完成: $BINDIR/raidman，Web 文件: $WEB_ROOT"
