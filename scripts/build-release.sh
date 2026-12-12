#!/usr/bin/env bash
# 交叉构建 RAIDman 的 Linux 发行压缩包：四种目标架构各一枚 tar.gz，输出到 release/。
# 包内布局与 deploy/raidman.service 的路径一一对应，可直接解压到 /usr/local。
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

CRATE_VERSION="$(awk -F'"' '/^version = /{print $2; exit}' "$ROOT/crates/cli/Cargo.toml")"
VERSION="${1:-${RELEASE_VERSION:-v$CRATE_VERSION}}"
OUT="${RELEASE_DIR:-$ROOT/release}"
FILTER="${RELEASE_TARGETS:-all}"
SKIP_WEB="${SKIP_WEB:-0}"

# triple | 包名后缀 | 交叉工具链前缀（空表示用宿主 cc）
TARGETS=(
  "aarch64-unknown-linux-gnu|linux-aarch64-gnu|aarch64-linux-gnu"
  "armv7-unknown-linux-gnueabihf|linux-armv7-gnueabihf|arm-linux-gnueabihf"
  "x86_64-unknown-linux-gnu|linux-x86_64-gnu|"
  "x86_64-unknown-linux-musl|linux-x86_64-musl|"
)

need cargo
HOST_TRIPLE="$(rustc -vV | awk '/^host: /{print $2}')"
[[ "$VERSION" =~ ^v ]] || fail "版本参数应以 v 开头，例如 v0.1（当前: $VERSION）"

# 用最后一次提交的时间戳做 mtime，同一棵树的两次打包字节一致。
EPOCH="$(git -C "$ROOT" log -1 --format=%ct HEAD 2>/dev/null || echo 0)"
COMMIT="$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)"
# 只校已跟踪文件：release/ 与 .state/ 本来就是未跟踪的输出/证据目录。
if [[ -n "$(git -C "$ROOT" status --porcelain --untracked-files=no 2>/dev/null)" ]]; then
  TREE_STATE="$COMMIT (已跟踪文件有未提交改动)"
  log "警告：工作区相对 $COMMIT 不干净，BUILDINFO 记录的提交不能复现本包"
else
  TREE_STATE="$COMMIT (clean tracked tree)"
fi
GLIBC_NOTE="构建机 Ubuntu 26.04（glibc 2.43 / kernel 7.0 headers）；产物 .gnu.version_r 的最高需求是 GLIBC_2.39（只有 pidfd_spawnp/pidfd_getpid 两枚符号到该版本），故 *-gnu 包需要目标机 glibc >= 2.39，更老的系统请用 *-musl 包。"

log "版本 $VERSION，构件目录 $OUT，git $COMMIT"
[[ -d "$ROOT/web/dist" && -f "$ROOT/web/dist/index.html" || "$SKIP_WEB" == 1 ]] \
  || fail "缺少 web/dist/index.html，请先 npm --prefix web ci && npm --prefix web run build，或用 SKIP_WEB=1 只打二进制"

mkdir -p "$OUT"
built=0

for entry in "${TARGETS[@]}"; do
  IFS='|' read -r triple slug prefix <<< "$entry"
  if [[ "$FILTER" != "all" && ",$FILTER," != *",$slug,"* ]]; then
    log "跳过 $slug（RELEASE_TARGETS）"
    continue
  fi

  envkey="$(tr 'a-z-' 'A-Z_' <<< "$triple")"
  if [[ -n "$prefix" ]]; then
    export "CC_${envkey}=${prefix}-gcc" "AR_${envkey}=${prefix}-ar"
    export "CARGO_TARGET_${envkey}_LINKER=${prefix}-gcc"
  elif [[ "$triple" == *"-musl" ]]; then
    need musl-gcc
    export CC_X86_64_UNKNOWN_LINUX_MUSL=musl-gcc
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc
  fi

  log "构建 $triple"
  bin_dir="$ROOT/target/$triple/release"
  if [[ "$triple" == "$HOST_TRIPLE" ]]; then
    # 宿主三元组不加 --target：这样产出的就是 parity 验收过的那一枚二进制
    # （cargo 对 target/<triple>/ 与 target/ 会链出不同的文件）。
    cargo build --workspace --release --locked
    bin_dir="$ROOT/target/release"
  else
    cargo build --workspace --release --target "$triple" --locked
  fi

  pkg="raidman-$VERSION-$slug"
  stage="$(mktemp -d)"
  mkdir -p "$stage/$pkg/bin" "$stage/$pkg/lib/raidman/web" "$stage/$pkg/docs/release-notes"
  cp "$bin_dir/raidman" "$stage/$pkg/bin/raidman"
  cp "$bin_dir/raidman-mdadm" "$stage/$pkg/bin/raidman-mdadm"

  if [[ "$SKIP_WEB" != "1" ]]; then
    cp -a "$ROOT/web/dist/." "$stage/$pkg/lib/raidman/web/"
  fi
  cp "$ROOT/README.md" "$ROOT/README.zh-CN.md" "$ROOT/LICENSE" "$stage/$pkg/"
  cp "$ROOT"/docs/release-notes/*.md "$stage/$pkg/docs/release-notes/"

  # BUILDINFO 只记包内两枚二进制的校验值：压缩包自身的字节数与校验值记在
  # release/SHA256SUMS、release/MD5SUMS，不能写进包内（否则一改动校验值包就变）。
  {
    printf 'package      %s\n' "$pkg"
    printf 'version      %s\n' "$VERSION"
    printf 'target       %s\n' "$triple"
    printf 'git commit   %s\n' "$TREE_STATE"
    printf 'built by     %s\n' "$(cargo --version)"
    printf 'glibc note   %s\n' "$GLIBC_NOTE"
    printf 'binaries\n'
    ( cd "$stage/$pkg" && md5sum bin/* && sha256sum bin/* )
  } > "$stage/$pkg/BUILDINFO.txt"

  cat > "$stage/$pkg/INSTALL.md" <<EOF
# 安装 $pkg

只装二进制：

\`\`\`sh
sudo install -m755 bin/raidman bin/raidman-mdadm /usr/local/bin/
\`\`\`

连 Web 控制台一起装（包内 bin/ 与 lib/raidman/web 对应 /usr/local 下的同名路径）：

\`\`\`sh
sudo tar -xzf $pkg.tar.gz -C /usr/local --strip-components=1
\`\`\`

随后按仓库 deploy/ 配置服务（该目录不在压缩包内）：unit 里的
\`RAIDMAN_WEB_ROOT=/usr/local/lib/raidman/web\` 指向上面解压出的静态文件，
环境文件模板是 \`deploy/raidman.env.example\`（管理员密码与 JWT 密钥必须改）。

## 运行依赖

- \`raidman-mdadm\` 需要 root 和 Linux md 子系统（\`/dev/md*\`、\`/sys/block/md*\`、md ioctl）。
- $GLIBC_NOTE
- 本包为 $triple；armv7 包要求硬浮点（armhf）的 ARMv7 及以上 CPU。
EOF

  tar --owner=0 --group=0 --numeric-owner --mtime="@$EPOCH" --sort=name \
    -czf "$OUT/$pkg.tar.gz" -C "$stage" "$pkg"
  rm -rf "$stage"
  log "已生成 $OUT/$pkg.tar.gz ($(du -h "$OUT/$pkg.tar.gz" | cut -f1))"
  built=$((built + 1))
done

[[ "$built" -gt 0 ]] || fail "没有目标被构建，检查 RELEASE_TARGETS 过滤条件"

( cd "$OUT" && sha256sum ./*.tar.gz > SHA256SUMS && md5sum ./*.tar.gz > MD5SUMS )
log "校验文件: $OUT/SHA256SUMS, $OUT/MD5SUMS"
( cd "$OUT" && cat SHA256SUMS )
