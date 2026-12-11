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

# 只校退出码：适用于“只需要证明选项通过了解析阶段”的场景。
expect_status() {
  local label="$1" expected_status="$2"
  shift 2
  local status
  set +e
  LC_ALL=C RAIDMAN_MDADM=/definitely/not/used RAIDMAN_MDADM_BIN=/definitely/not/used "$NATIVE_BIN" "$@" >/dev/null 2>"$tmp/stderr"
  status=$?
  set -e
  if [[ "$status" != "$expected_status" ]]; then
    cat "$tmp/stderr" >&2
    fail "$label 退出码不符合预期: expected=$expected_status actual=$status"
  fi
  log "通过: $label (exit=$status)"
}

# mdadm.c:1366-1371 的 euid 门排在 getopt 循环与集群/backup-file 各门之后、模式 switch
# 之前，只有 MISC 的 --examine（devmode=='E'）和 MONITOR 的 spare_sharing == 0（-1/
# --oneshot、--no-sharing）能放行，所以凡是断言落在门之后的用例都经这里：非 root 环境
# 校的是门本身（“must be super-user” 退 1），root 环境校原本的 upstream 真值。门之前的
# 纯语法拦截（exit 2）继续走 expect_case，不受身份影响；下面那两个 -E 的 expect_case
# （不存在的成员 / 非块设备）正好反过来印证了 examine 的豁免。
GATE_TEXT="mdadm: must be super-user to perform this action"

expect_gate_case() {
  local label="$1" expected_status="$2" stream="$3" pattern="$4"
  shift 4
  if [[ $EUID != 0 ]]; then
    expect_case "$label" 1 stderr "$GATE_TEXT" "$@"
  else
    expect_case "$label" "$expected_status" "$stream" "$pattern" "$@"
  fi
}

# 只校“整段静默 + 退出码”：--detail-platform 在 verbose<=0 时一个字都不打（见下面
# g186 P1 段），grep 型断言表达不了“没有输出”，所以单独一个 helper。非 root 依旧先
# 撞 mdadm.c:1366-1371 的 super-user 门，那一路校门的两行输出。
expect_gate_quiet_case() {
  local label="$1" expected_status="$2"
  shift 2
  if [[ $EUID != 0 ]]; then
    expect_case "$label" 1 stderr "$GATE_TEXT" "$@"
    return
  fi
  local status
  set +e
  LC_ALL=C RAIDMAN_MDADM=/definitely/not/used RAIDMAN_MDADM_BIN=/definitely/not/used \
    "$NATIVE_BIN" "$@" >"$tmp/quiet.out" 2>"$tmp/quiet.err"
  status=$?
  set -e
  if [[ "$status" != "$expected_status" ]] || [[ -s "$tmp/quiet.out" ]] || [[ -s "$tmp/quiet.err" ]]; then
    cat "$tmp/quiet.out" "$tmp/quiet.err" >&2
    fail "$label 应为退出码 $expected_status 且两路全空 (exit=$status)"
  fi
  log "通过: $label (exit=$status)"
}

# 逐字比对整段 stdout：--udev-rules 的输出只有模板头与规则行，没有 UUID/时间这类
# 易变字段，顺序、门与截断都能断在这里。非 root 先被 mdadm.c:1366-1371 的 super-user
# 门挡住（--udev-rules 不是 MISC 的 -E），那一路只校门本身。
expect_stdout_exact() {
  local label="$1" expected="$2"
  shift 2
  if [[ $EUID != 0 ]]; then
    expect_case "$label" 1 stderr "$GATE_TEXT" "$@"
    return
  fi
  local status
  set +e
  LC_ALL=C RAIDMAN_MDADM=/definitely/not/used RAIDMAN_MDADM_BIN=/definitely/not/used \
    "$NATIVE_BIN" "$@" >"$tmp/exact" 2>"$tmp/exact.err"
  status=$?
  set -e
  if [[ "$status" != 0 ]] || [[ "$(cat "$tmp/exact")" != "$expected" ]]; then
    cat "$tmp/exact" "$tmp/exact.err" >&2
    fail "$label 的 stdout 与上游形状不符 (exit=$status)"
  fi
  log "通过: $label (exit=$status)"
}

# 反向断言：只属于某个消费端的告警不该串到别的阶段（用法见下面 POLICY 段）。退出码不校，
# 因为 root / 非 root 走的本来就是两条不同的路（super-user 门），这里只管“这句不该出现”。
expect_stderr_absent() {
  local label="$1" pattern="$2"
  shift 2
  local status
  set +e
  LC_ALL=C RAIDMAN_MDADM=/definitely/not/used RAIDMAN_MDADM_BIN=/definitely/not/used \
    "$NATIVE_BIN" "$@" >"$tmp/absent" 2>"$tmp/absent.err"
  status=$?
  set -e
  if grep -Fq -- "$pattern" "$tmp/absent.err"; then
    cat "$tmp/absent" "$tmp/absent.err" >&2
    fail "$label 不该在 stderr 出现: $pattern"
  fi
  log "通过: $label (exit=$status)"
}

# 上游没有 argc==1 的特殊分支：空参数就是循环走完、模式仍为 0，落到
# mdadm.c:1263 的 fputs(Usage, stderr) + exit(2)。
expect_case "无参数" 2 stderr "Usage: mdadm --help"
# 帮助文本是 ReadMe.c 的 Help/Help_*/OptionHelp 逐字节转写（crates/core/src/help.rs），
# 按 mdadm.c:1196-1206 的 mode_help[mode] 派发；-V 走 stderr（mdadm.c:124-128）。
expect_case "通用帮助" 0 stdout "mdadm is used for building, managing, and monitoring" --help
expect_case "短帮助" 0 stdout "Shorthand for --manage." -h
expect_case "详细选项" 0 stdout "Any parameter that does not start with '-'" --help-options
expect_case "版本" 0 stderr "raidman-mdadm - RAIDman native" --version
expect_case "短版本" 0 stderr "raidman-mdadm - RAIDman native" -V
# 未知选项与缺参数值都是 getopt 自己的诊断（posix/getopt.c 拿 argv[0] 当页首），
# 后面紧跟 ReadMe.c:220 的 Usage，退出码 2；候选不再拿中文包装这两句。
expect_case "未知选项" 2 stderr "unrecognized option '--raidman-option-does-not-exist'" --raidman-option-does-not-exist
expect_case "缺少参数值" 2 stderr "option '--level' requires an argument" --create /dev/md0 --level
# glibc getopt 的诊断行拿 argv[0] 当页首（posix/getopt.c），而 mdadm 自己的 pr_err
# 用的是编译期常量 Name[]="mdadm"（mdadm.c:41 + mdadm.h:1896）：换名调用时只有
# 前者跟着变，Usage 两行仍是 ReadMe.c:220 的字面量。
ln -sf "$NATIVE_BIN" "$tmp/renamed-mdadm"
set +e
LC_ALL=C "$tmp/renamed-mdadm" --create /dev/md0 --level >"$tmp/stdout" 2>"$tmp/stderr"
status=$?
set -e
if [[ "$status" != "2" ]]; then
  fail "换名调用 getopt 错误的退出码不符合预期: expected=2 actual=$status"
fi
if ! grep -Fq -- "$tmp/renamed-mdadm: option '--level' requires an argument" "$tmp/stderr"; then
  cat "$tmp/stderr" >&2
  fail "getopt 诊断没有用 argv[0] 作前缀"
fi
if ! grep -Fq -- "Usage: mdadm --help" "$tmp/stderr"; then
  fail "Usage 段应该保留 ReadMe.c 的字面 mdadm"
fi
log "通过: getopt 诊断跟随 argv[0]"
# 模式已定后的越权选项是 mdadm.c:1186 的 “:option --%s not valid in %s mode”（退 2）。
# --add 是 no-argument 长选项，写成 --add=/dev/sda 会被 getopt 先拦成“doesn't allow an
# argument”，那不是模式门，所以这里用空格形式。
expect_case "模式选项冲突" 2 stderr ":option --add not valid in misc mode" --detail --add /dev/sda /dev/md0
expect_case "已知但未实现选项" 1 stderr "暂不支持选项 --write-zeroes" --create /dev/md0 --level=raid1 --write-zeroes /dev/sda /dev/sdb
# 位图选项的取值错误在解析阶段就退 2（mdadm.c:1091-1146），文案逐字照抄上游；
# 只有 clustered 这类“能解析但未实现”才走 rc1，外部位图文件已交给原生后端。
expect_case "bitmap 取值非法" 2 stderr "not 'bogus'" --create /dev/md0 --level=raid1 --bitmap=bogus /dev/sda /dev/sdb
expect_case "bitmap 大写不当 internal" 2 stderr "not 'NONE'" --create /dev/md0 --level=raid1 --bitmap=NONE /dev/sda /dev/sdb
expect_case "bitmap 重复设置" 2 stderr "bitmap cannot be set twice. Second value: internal." --create /dev/md0 --level=raid1 --bitmap=none --bitmap=internal /dev/sda /dev/sdb
# BUILD 的两道门有严格次序（mdadm.c:1472-1490）：先是 s.raiddisks == 0 的“no raid-devices
# specified.”，再才是 internal/clustered 位图。--build 跟 --bitmap=clustered 同用时，
# mdadm.c:1347 的集群名检查还在模式分发之前，所以那一句会抢在位图门前面。
expect_gate_case "build 缺 -n" 1 stderr "no raid-devices specified." --build /dev/md9 --level=raid1 --bitmap=internal /dev/raidman-nope-a /dev/raidman-nope-b
expect_gate_case "build 内部位图" 1 stderr "'internal' and 'clustered' bitmaps not supported with --build" --build /dev/md9 --level=raid1 -n 2 --bitmap=internal /dev/raidman-nope-a /dev/raidman-nope-b
expect_case "build clustered 先查集群名" 1 stderr "mdadm: The md can't get cluster name" --build /dev/md9 --level=raid1 -n 2 --bitmap=clustered /dev/raidman-nope-a /dev/raidman-nope-b
# mdadm.c:1107-1114：--bitmap=clustered 会把 c.nodes 默认拉到 4，于是 mdadm.c:1347-1354
# 去 conf_get_homecluster()/get_cluster_name()（util.c:2315 读 /etc/cluster/cluster.conf），
# 没有集群配置的机器上上游就是这句退 1；候选同样不接 cluster-md，但走的是同一条链。
expect_case "clustered 位图无集群配置" 1 stderr "mdadm: The md can't get cluster name" --create /dev/md0 --level=raid1 --bitmap=clustered /dev/sda /dev/sdb
# ---- 集群选项门族（VM g171 A1–A7 两侧逐字全等）----
# mdadm.c:612-614 只给 ASSEMBLE|GROW|CREATE 认 Nodes，mdadm.c:621-622 只给
# CREATE|ASSEMBLE 认 ClusterName；两道门都在 getopt 循环里（mdadm.c:1185-1192），
# 比 mdadm.c:1346 的集群名兜底门更早，所以 --detail --bitmap=clustered 也不能先撞集群名。
expect_case "nodes 不属于 misc" 2 stderr ":option --nodes not valid in misc mode" --detail /dev/md0 --nodes=3
expect_case "nodes 不属于 build" 2 stderr ":option --nodes not valid in build mode" --build /dev/md9 --level=raid1 -n 2 --nodes=3 /dev/raidman-nope-a /dev/raidman-nope-b
expect_case "nodes 不属于 manage" 2 stderr ":option --nodes not valid in manage mode" --add /dev/sda /dev/md9 --nodes=3
expect_case "nodes 不属于 incremental" 2 stderr ":option --nodes not valid in incremental mode" --incremental --run --nodes=3 /dev/sda
expect_case "home-cluster 不属于 grow" 2 stderr ":option --home-cluster not valid in grow mode" --grow /dev/md9 --home-cluster=c1
expect_case "home-cluster 不属于 misc" 2 stderr ":option --home-cluster not valid in misc mode" --detail /dev/md0 --home-cluster=c1
# mdadm.c:615-618：--nodes 走 parse_num 且必须 >=2，非法值逐字带上原始文本。
for value in 1 0 x -1 3x; do
  expect_case "nodes 取值 $value" 2 stderr "clustered array needs two nodes at least: $value" --assemble /dev/md0 --nodes=$value
done
# mdadm.c:624-627：集群名只卡长度（>64 退 2），空串与 64 字节都能走到后面的装配链。
expect_case "home-cluster 超长" 2 stderr "mdadm: Cluster name too big." --assemble /dev/md0 "--home-cluster=$(printf 'c%.0s' $(seq 65))"
# mdadm.c:1356-1359：--update=nodes 必须同时给 --nodes；不给集群名时 1346 的集群名门先退。
expect_case "update=nodes 缺 nodes" 1 stderr "mdadm: Please specify nodes number with --nodes" --assemble /dev/md0 --update=nodes
expect_case "update=nodes 配非法 nodes" 2 stderr "mdadm: clustered array needs two nodes at least: 1" --assemble /dev/md0 --update=nodes --nodes=1
# mdadm.c:1496-1502 在模式 switch 里、CREATE 的 -n 门之前；clustered 的 CREATE 又被
# mdadm.c:1378-1384 的 dlm 锁挡在前面，所以这两句永远不会同时出现。
expect_case "create nodes 需 clustered 位图" 1 stderr "mdadm: --nodes argument only compatible with --bitmap=clustered" --create /dev/md0 --level=raid1 --bitmap=internal --nodes=3 --home-cluster=c1 /dev/sda /dev/sdb
expect_case "create clustered 先卡 dlm" 1 stderr "mdadm: Something wrong with dlm library" --create /dev/md0 --level=raid1 -n 2 --bitmap=clustered --home-cluster=c1 /dev/sda /dev/sdb
# ASSEMBLE 的 --update=nodes / --update=home-cluster 已接到 Assemble.c:694-699 的
# write_bitmap（super1.c:2682-2819 / super0.c:1219-1266），解析阶段必须放行；真正的
# 落盘等价性在 parity 的 clu-* 用例族里校。
expect_status "assemble update=home-cluster 可解析" 1 --assemble /dev/raidman-nope --update=home-cluster --home-cluster=c1
expect_status "assemble update=nodes 可解析" 1 --assemble /dev/raidman-nope --update=nodes --nodes=3 --home-cluster=c1
# 带 '/' 的位图取值不再被识别层拒绝，原生后端会先按 --grow 的设备打开顺序报错。
expect_case "外部位图交由后端处理" 1 stderr "error opening /dev/md9: No such file or directory" --grow /dev/md9 --bitmap=/var/tmp/bitmap
expect_case "bitmap-chunk 非 2 的幂" 2 stderr "invalid bitmap chunksize: 3" --create /dev/md0 --level=raid1 --bitmap-chunk=3 /dev/sda /dev/sdb
expect_case "bitmap-chunk 后缀大小写" 2 stderr "invalid bitmap chunksize: 64KB" --grow /dev/md9 --bitmap-chunk=64KB
expect_case "write-behind 越界" 2 stderr "Must be between 0 and 16383." --grow /dev/md9 --bitmap=internal --write-behind=20000
expect_case "write-behind 缺位图" 1 stderr "write-behind mode requires a bitmap." --create /dev/md0 --level=raid1 --write-behind=8 /dev/sda /dev/sdb
expect_case "create 位图 delay 非法" 2 stderr "invalid delay: 0" --create /dev/md0 --level=raid1 --bitmap=internal --delay=0 /dev/sda /dev/sdb
expect_case "assemble 位图文件打不开" 2 stderr "cannot open bitmap file /dev/raidman-compat-does-not-exist" --assemble /dev/md0 --bitmap=/dev/raidman-compat-does-not-exist
expect_case "bitmap 不属于当前模式" 2 stderr ":option --bitmap not valid in misc mode" --detail /dev/md0 --bitmap=internal
# 模式已定时 -h 打的是该模式的 mode_help[]，且要等整个 getopt 循环走完，
# 所以 -h 之后的未知选项仍然是 Usage + exit 2。
expect_case "Create 帮助" 0 stdout "mdadm --create device --chunk=X" --create --help
expect_case "Assemble 帮助" 0 stdout "mdadm --assemble device options" --assemble --help
expect_case "misc 帮助" 0 stdout "Usage: mdadm misc_option" --detail --help
expect_case "帮助不掩盖后续解析错误" 2 stderr "Usage: mdadm --help" --help --bogus
# mdadm.c:282-290 的 “special case of -c --help”：只在模式未定时命中 Help_config
# （ReadMe.c:617，上游自己那两处错字 critea/than 也原样保留）；模式已定时 -c 回到
# 普通选项语义，--help 也就轮不到 Help_config。
expect_case "配置帮助" 0 stdout "If multiple critea are given" -c --help
expect_case "配置帮助长写" 0 stdout "For more details see mdadm.conf(5)." --config=-h
expect_gate_case "模式已定时 -c 不是配置帮助" 2 stderr "mdadm: No devices given." --detail -c --help
# config.c:443-514 createline() 六类词的告警逐字对齐：strtoul 没吃满整串才去查
# passwd/group（查不到只 pr_err，uid/gid 仍留那半个数），mode 按八进制且没吃满就退 0600；
# names=/bbl= 是定长整词比较，metadata= 不认只告警。conf_load() 排在任何模式输出之前，
# 所以这一批行总是先于 --detail 的设备错误出现。
cat >"$tmp/create.conf" <<'CONF'
CREATE owner=nosuchuser group=nosuchgroup mode=9x names=bogus metadata=zz
CONF
for pattern in \
  "mdadm: CREATE user nosuchuser not found" \
  "mdadm: CREATE group nosuchgroup not found" \
  "mdadm: unrecognised CREATE mode 9x" \
  "mdadm: unrecognised word on CREATE line: names=bogus" \
  "mdadm: metadata format zz unknown, ignoring"; do
  expect_case "CREATE 行告警" 1 stderr "$pattern" --detail --config="$tmp/create.conf" \
    /dev/raidman-compat-does-not-exist
done
# config.c:397-441 parse_auto() 认不出来是 pr_err + exit(2)，CREATE 行的 msg 是 “auto=”。
printf 'CREATE auto=bogus\n' >"$tmp/auto.conf"
expect_case "CREATE auto 非法退 2" 2 stderr 'auto= arg of "bogus" unrecognised' \
  --detail --config="$tmp/auto.conf" /dev/raidman-compat-does-not-exist
# ---------- policy.c:463-928：POLICY / PART-POLICY 行 → --udev-rules ----------
# 六个可识键（path/type/metadata/action/domain/auto）之外的词逐词 pr_err；规则遍历序是
# 文件倒序（policyline 头插）、action 过门条件是 map_act(...) >= act_spare_same_slot，
# 未知值 act_err=6 反而能过；同 path 只留链表上第一条；PART-POLICY 强制 ENV{DEVTYPE}=="part"。
cat >"$tmp/policy.conf" <<'CONF'
POLICY action=force-spare path=/dev/disk/by-path/pci-1
POLICY junk=1 action=spare-same-slot path=/dev/disk/by-path/pci-2
PART-POLICY action=bogus path=/dev/disk/by-path/pci-3
POLICY action=include path=/dev/disk/by-path/pci-4
POLICY action=force-spare path=/dev/disk/by-path/pci-1
POLICY path=/dev/disk/by-path/pci-6
CONF
expect_stdout_exact "POLICY 行按上游门序生成规则" \
'# do not edit this file, it is automatically generated by mdadm

ACTION=="add", SUBSYSTEM=="block", ENV{ID_PATH}=="/dev/disk/by-path/pci-1", RUN+="/sbin/mdadm --incremental $env{DEVNAME}"
ACTION=="add", SUBSYSTEM=="block", ENV{DEVTYPE}=="part", ENV{ID_PATH}=="/dev/disk/by-path/pci-3", RUN+="/sbin/mdadm --incremental $env{DEVNAME}"
ACTION=="add", SUBSYSTEM=="block", ENV{ID_PATH}=="/dev/disk/by-path/pci-2", RUN+="/sbin/mdadm --incremental $env{DEVNAME}"' \
  --udev-rules -c "$tmp/policy.conf"
expect_gate_case "POLICY 未知键逐词告警" 0 stderr "mdadm: policy rule junk=1 unrecognised and ignored" \
  --udev-rules -c "$tmp/policy.conf"
# 上游 Write_rules() 自己不读配置：config_rules 只能靠 mdadm.c:1329-1330 的
# `if (c.homehost == NULL && c.require_homehost) conf_get_homehost()` 填，
# 所以给了 --homehost=<值> 或 <ignore> 就只剩模板头（VM g85 的 D/E）。
expect_stdout_exact "--homehost 让配置不解析" \
'# do not edit this file, it is automatically generated by mdadm' \
  --udev-rules --homehost=compat-host -c "$tmp/policy.conf"
expect_stdout_exact "--homehost=<ignore> 同样不解析" \
'# do not edit this file, it is automatically generated by mdadm' \
  --udev-rules --homehost='<ignore>' -c "$tmp/policy.conf"
# pol_new()（policy.c:22-90）只在 path_policy() 那条链上被调用，--udev-rules 走的是
# policyline()/find_rule()/write_rule()，所以 `metadata=9.9` 这种不认识的值在这儿既不
# 告警也不影响规则生成；没 action=/path= 的行则被 generate_entries 直接跳过。
cat >"$tmp/policy-meta.conf" <<'CONF'
POLICY path=/dev/disk/by-path/pci-9 action=force-spare metadata=9.9 auto=yes
POLICY metadata=1.2 auto=no
CONF
expect_stdout_exact "POLICY 的 metadata= 不进 pol_new 归一" \
'# do not edit this file, it is automatically generated by mdadm

ACTION=="add", SUBSYSTEM=="block", ENV{ID_PATH}=="/dev/disk/by-path/pci-9", RUN+="/sbin/mdadm --incremental $env{DEVNAME}"' \
  --udev-rules -c "$tmp/policy-meta.conf"
expect_stderr_absent "POLICY 的 metadata= 不进 pol_new 归一" \
  'unrecognised - ignoring rule' --udev-rules -c "$tmp/policy-meta.conf"
# -c 不设置模式，写在最前是解析期 exit(2)（mdadm.c:312-317）。
expect_case "-c 不能当首个选项" 2 stderr "does not set the mode, and so cannot be the first option" \
  -c "$tmp/policy.conf" --udev-rules
# Detail 的缺设备 / 非 md 设备文案分别来自 Detail.c:87 和 Detail.c:95，退出码都是 1。
expect_gate_case "detail 设备缺失" 1 stderr "cannot open /dev/raidman-compat-does-not-exist: No such file or directory" --detail /dev/raidman-compat-does-not-exist
expect_gate_case "detail 非 md 设备" 1 stderr "/dev/null does not appear to be an md device" --detail /dev/null
# Examine 的设备错误行与上游 mdadm 同文案（`mdadm:` 前缀 + cannot open / No md
# superblock detected），退出码保持 1。/dev/null 这类字符设备在 util.c:1088 的
# dev_open(O_DIRECT) 阶段就 EINVAL，VM g53 上游真值就是 “cannot open ... Invalid argument”。
expect_case "不存在的成员" 1 stderr "cannot open /dev/raidman-compat-does-not-exist" --examine /dev/raidman-compat-does-not-exist
expect_case "非块设备" 1 stderr "cannot open /dev/null: Invalid argument" --examine /dev/null
expect_gate_case "stop 不存在的阵列" 1 stderr "error opening /dev/md999: No such file or directory" --stop /dev/md999

# 上游把单独的 -R/--run 当作 Manage_run（mdadm.c:241+1945），只给设备名时按 Query 处理
# （mdadm.c:1257）；两者在选项层都不算“未指定操作模式”。Query 对缺盘是 Query.c:50 的
# “cannot open %s: %s” 退 1，对存在但不是阵列的设备则是 Query.c:89 那句 stdout、退 0。
expect_gate_case "run 不存在的阵列" 1 stderr "error opening /dev/md999: No such file or directory" --run /dev/md999
expect_gate_case "裸设备名走 query" 1 stderr "cannot open /dev/md999: No such file or directory" /dev/md999
expect_gate_case "query 非阵列设备" 0 stdout "/dev/null: is not an md array" /dev/null

# 上游 IncrementalScan/IncrementalRemove 的前置校验（mdadm.c:1653-1666、
# Incremental.c:1666-1674）都是 rv=1，不是选项阶段的 2。
expect_gate_case "增量扫描缺 run" 1 stderr "--incremental --scan meaningless without --run." --incremental --scan
expect_gate_case "增量扫描带设备" 1 stderr "a device cannot be given with --scan" --incremental --scan --run /dev/md0
expect_gate_case "增量扫描不允许 fail" 1 stderr "--incremental --scan --fail not supported." --incremental --scan --run --fail
expect_gate_case "增量移除要内核设备名" 1 stderr "incremental removal requires a kernel device name, not a file: /dev/sdb" --incremental --fail /dev/sdb
expect_gate_case "增量移除找不到阵列" 1 stderr "does not appear to be a component of any array" --incremental --fail raidman-nosuch-dev
# --incremental 无设备是 mdadm.c:1671 那句 rv=1（进不了 Incremental()）；而 'R' 只在
# !mode 时才把模式改成 MISC（mdadm.c:241）、'Y' 排在模式表之前（mdadm.c:153），所以
# --run/--export 与 --incremental 共存不报“not meaningful”，而是照旧走到第一个
# 前置门 stat_is_blkdev()（Incremental.c:110）的 “stat failed for %s: %s.”。
expect_gate_case "增量装配要设备" 1 stderr "--incremental requires a device." --incremental
expect_gate_case "增量装配允许 run" 1 stderr "stat failed for /dev/raidman-nope-b: No such file or directory" \
  --incremental --run /dev/raidman-nope-b
expect_gate_case "增量装配允许 export" 1 stderr "stat failed for /dev/raidman-nope-c: No such file or directory" \
  --incremental --export /dev/raidman-nope-c
# 上游 misc_list 先 open_mddev（mdadm.c:1901）：设备打不开时只有 “error opening”，
# “--stop not meaningful …” 只在设备能打开时才会出现（由 parity 真设备用例覆盖）。
expect_gate_case "stop 加 scan 时设备打不开" 1 stderr "error opening /dev/md999" --stop --scan /dev/md999

# --examine-badblocks / --examine-bitmap 的缺失设备文案照抄上游 Examine.c、bitmap.c。
expect_gate_case "坏块日志设备缺失" 1 stderr "cannot open /dev/raidman-compat-does-not-exist" --examine-badblocks /dev/raidman-compat-does-not-exist
expect_gate_case "位图设备缺失" 1 stderr "failed to open bitmap file /dev/raidman-compat-does-not-exist" -X /dev/raidman-compat-does-not-exist
# -X 的载体一律按上游 bitmap.c:191 的 open(O_RDONLY|O_DIRECT) 打开：/dev/null 这类
# 不能直接读的文件在打开阶段就失败，VM 上游实测文案是 Invalid argument。
expect_gate_case "位图读不到超级块" 1 stderr "failed to open bitmap file /dev/null: Invalid argument" -X /dev/null
# -X/--examine-badblocks 在 mdadm.c:232 里把 mode 拉成 MISC，--scan 对 MISC 是合法选项，
# 但 misc 分发（mdadm.c:1546-1557）只给 'S'/'D'/Waitclean/UdevRules 开了 scan 分支，
# 其余一律 “No devices given.” + exit(2)。
expect_gate_case "位图 scan 无设备" 2 stderr "mdadm: No devices given." --examine-bitmap --scan
expect_gate_case "坏块日志 scan 无设备" 2 stderr "mdadm: No devices given." --examine-badblocks --scan

# MONITOR 是 euid 门（mdadm.c:1366-1371）唯一按选项豁免的模式：spare_sharing == 0
# （mdadm.c:869-882 的 -1/--oneshot 与 --no-sharing）才放行到 is_mddev()。跨阵列备用盘
# 迁移（Monitor.c:321 的 try_spare_migration）就挂在这同一个开关上，所以这几条既是
# 门序契约也是 spare-group 迁移的入口契约；--oneshot 在 Monitor.c:324 先 break，
# 所以不会走到 “No array with redundancy detected, stopping”。
expect_case "monitor oneshot 免 super-user 门" 0 stderr "error opening /dev/raidman-compat-does-not-exist" --monitor --oneshot /dev/raidman-compat-does-not-exist
expect_case "monitor -1 与 --oneshot 同义" 0 stderr "error opening /dev/raidman-compat-does-not-exist" --monitor -1 /dev/raidman-compat-does-not-exist
expect_case "monitor no-sharing 继续走到冗余判定" 0 stderr "No array with redundancy detected, stopping" --monitor --no-sharing /dev/raidman-compat-does-not-exist
# mdadm.c:1573-1582 的 sscanf+range 门覆盖 4 种非法形态，候选需要把非数字也归入 Some(_)
# 分支，不能默默回退默认值。
expect_case "monitor --increment=0 越界" 2 stderr "please specify positive integer between 1 and 99 as rebuild increments." --monitor --scan --oneshot --increment=0
expect_case "monitor --increment=100 越界" 2 stderr "please specify positive integer between 1 and 99 as rebuild increments." --monitor --scan --oneshot --increment=100
expect_case "monitor --increment=abc 非数字" 2 stderr "please specify positive integer between 1 and 99 as rebuild increments." --monitor --scan --oneshot --increment=abc
expect_case "monitor --increment=-1 负数" 2 stderr "please specify positive integer between 1 and 99 as rebuild increments." --monitor --scan --oneshot --increment=-1
# 上游 case 'p'/'m'/'d'/'i' 只在首次给值时落，后续 pr_err "only specify ... <new> ignored."
# 保留原值。候选 parse 收尾时截断到首值并补 parse 期告警，monitor 分支下 option() 拿
# 到的就是上游生效那一个。
expect_case "monitor 重复 --program/--alert 首值生效" 0 stderr "only specify one alter program. /bin/true ignored." --monitor --oneshot /dev/raidman-compat-does-not-exist --program=/bin/echo --alert=/bin/true
expect_case "monitor 重复 --mail 首值生效" 0 stderr "only specify one mailaddress. b@y ignored." --monitor --oneshot /dev/raidman-compat-does-not-exist --mail=a@x --mail=b@y
expect_case "monitor 重复 --delay 首值生效" 0 stderr "only specify delay once. 20 ignored." --monitor --oneshot /dev/raidman-compat-does-not-exist --delay=10 --delay=20
expect_case "monitor 重复 --pid-file 首值生效" 1 stderr "only specify one pid file. /tmp/p2 ignored." --monitor --oneshot /dev/raidman-compat-does-not-exist --pid-file=/tmp/p1 --pid-file=/tmp/p2
expect_gate_case "monitor 默认仍要 super-user" 0 stderr "No array with redundancy detected, stopping" --monitor /dev/raidman-compat-does-not-exist
expect_case "no-sharing 归属 monitor 模式" 2 stderr "would set mdadm mode to \"monitor\", but it is already set to \"misc\"" --detail --no-sharing /dev/raidman-compat-does-not-exist

# 数值选项语法照 util.c:351 parse_size()（strtoll base=10，后缀只认大写 K/M/G/T 和 s），
# 校验发生在 getopt 阶段（mdadm.c:371-482），设备不存在也是退 2、退在碰设备之前。
expect_case "size 小写后缀" 2 stderr "mdadm: invalid size: 4g" --create /dev/md9 --level=raid1 --size=4g /dev/sda /dev/sdb
expect_case "size 低于 8 扇区" 2 stderr "mdadm: invalid size: 1s" --create /dev/md9 --level=raid1 --size=1s /dev/sda /dev/sdb
expect_case "size 大写 MAX 不是哨兵" 2 stderr "mdadm: invalid size: MAX" --create /dev/md9 --level=raid1 --size=MAX /dev/sda /dev/sdb
expect_case "size 十六进制" 2 stderr "mdadm: invalid size: 0x1000" --create /dev/md9 --level=raid1 --size=0x1000 /dev/sda /dev/sdb
expect_case "chunk 小写后缀" 2 stderr "invalid chunk/rounding value: 4k" --grow /dev/md9 --chunk=4k
expect_case "chunk 低于 8 扇区" 2 stderr "invalid chunk/rounding value: 3s" --grow /dev/md9 --chunk=3s
expect_case "data-offset 零" 2 stderr "mdadm: invalid data-offset: 0" --create /dev/md9 --level=raid1 --data-offset=0 /dev/sda /dev/sdb
expect_case "array-size 大写 MAX" 2 stderr "mdadm: invalid array size: MAX" --grow /dev/md9 --array-size=MAX
expect_case "array-size 小写后缀" 2 stderr "mdadm: invalid array size: 64k" --grow /dev/md9 --array-size=64k
expect_case "array-size 尾随空格" 2 stderr "mdadm: invalid array size:  16384 " --grow /dev/md9 "--array-size= 16384 "
# “may only be specified once” 的三句文案与 --data-offset 那句上游漏字（specified one）。
expect_case "size 重复赋值" 2 stderr "size may only be specified once. Second value is 32." --create /dev/md9 --level=raid1 --size=64 --size=32 /dev/sda /dev/sdb
expect_case "chunk 重复赋值" 2 stderr "chunk/rounding may only be specified once. Second value is 128K." --grow /dev/md9 --chunk=64K --chunk=128K
expect_case "data-offset 重复赋值" 2 stderr "data-offset may only be specified one. Second value is 16s." --grow /dev/md9 --data-offset=8s --data-offset=16s
expect_case "array-size 重复赋值" 2 stderr "array-size may only be specified once. Second value is 128." --grow /dev/md9 --array-size=64 --array-size=128
expect_case "grow 的 data-offset variable" 2 stderr "mdadm: invalid data-offset: variable" --grow /dev/md9 --data-offset=variable
# GROW 的 --size 走 mdadm.c:431-450 的同一段：`s.size < 8` 是在 KiB 折半成扇区之后
# 判的，所以 --size=4（8 扇区）合法、--size=1（2 扇区）与 --size=0 都是解析期 exit(2)；
# --raid-devices 的门在 mdadm.c:598-609（parse_num 失败或 <=0），同样不碰设备。
expect_case "grow 的 size 零" 2 stderr "mdadm: invalid size: 0" --grow /dev/md9 --size=0
expect_case "grow 的 size 低于 8 扇区" 2 stderr "mdadm: invalid size: 1" --grow /dev/md9 --size=1
expect_case "grow 的 size 重复赋值" 2 stderr "size may only be specified once. Second value is 32." --grow /dev/md9 --size=64 --size=32
expect_case "grow 接受 size 4" 1 stderr "error opening /dev/md9: No such file or directory" --grow /dev/md9 --size=4
expect_case "grow 的 raid-devices 零" 2 stderr "mdadm: invalid number of raid devices: 0" --grow /dev/md9 --raid-devices=0
expect_case "grow 的 raid-devices 非数字" 2 stderr "mdadm: invalid number of raid devices: 1x" --grow /dev/md9 --raid-devices=1x
# 上游接受的形式必须原样放行：--size max（strcmp 哨兵）、非 2 的幂的 chunk（由内核
# RUN_ARRAY 拒，Create.c:1300 还会补一行提示）、--array-size max、--data-offset 的数值形式。
expect_case "size max 交由后端" 1 stderr "error opening /dev/md9: No such file or directory" --grow /dev/md9 --size=max
expect_case "chunk 非 2 的幂交由后端" 1 stderr "error opening /dev/md9: No such file or directory" --grow /dev/md9 --chunk=100
expect_case "array-size max 交由后端" 1 stderr "error opening /dev/md9: No such file or directory" --grow /dev/md9 --array-size=max
expect_case "data-offset 数值交由后端" 1 stderr "error opening /dev/md9: No such file or directory" --grow /dev/md9 --data-offset=8s
# CREATE 认 “variable”（VARIABLE_OFFSET），走到设备阶段才失败；这里只校退出码，
# 成员缺失的文案另有契约（见 create 系列）。
expect_status "create 接受 data-offset variable" 1 --create /dev/md9 --level=raid1 --data-offset=variable /dev/raidman-nope-a /dev/raidman-nope-b
expect_status "create 接受 size max" 1 --create /dev/md9 --level=raid1 --size=max /dev/raidman-nope-a /dev/raidman-nope-b

# --level 的语法与 --build 白名单都在 mdadm.c:485-512 的同一个 case 里（maps.c:88 pers[]），
# 三句文案都用原始 optarg、都 exit(2) 且不碰设备。
expect_case "level 非法拼写" 2 stderr "mdadm: invalid raid level: bogus" --create /dev/md9 --level=bogus /dev/raidman-nope-a
expect_case "level 数字 2 不在 pers 表" 2 stderr "mdadm: invalid raid level: 2" --create /dev/md9 --level=2 /dev/raidman-nope-a
expect_case "level err 属于 faultmap" 2 stderr "mdadm: invalid raid level: err" --grow /dev/md9 --level=err
expect_case "level 重复赋值" 2 stderr "raid level may only be set once.  Second value is raid5." --create /dev/md9 --level=raid1 --level=raid5 /dev/raidman-nope-a
expect_case "build 禁 raid5" 2 stderr "mdadm: Raid level raid5 not permitted with --build." --build /dev/md9 --level=raid5 /dev/raidman-nope-a /dev/raidman-nope-b /dev/raidman-nope-c
expect_case "build 禁 container" 2 stderr "mdadm: Raid level container not permitted with --build." --build /dev/md9 --level=container /dev/raidman-nope-a /dev/raidman-nope-b
# stripe/mirror 是 maps.c:92/95 里的真别名，必须放行到设备阶段；BUILD 白名单保留 10/mp。
expect_status "create 接受 level mirror" 1 --create /dev/md9 --level=mirror /dev/raidman-nope-a /dev/raidman-nope-b
expect_status "create 接受 level stripe" 1 --create /dev/md9 --level=stripe /dev/raidman-nope-a /dev/raidman-nope-b
expect_status "build 接受 level raid10" 1 --build /dev/md9 --level=raid10 /dev/raidman-nope-a /dev/raidman-nope-b

# mdadm.c:723-786 的 -U 完全在 getopt 循环里处理：重复赋值（退 2，首值用 map_num 的名字）
# → misc 必须有 subarray → map_name 认不出来就“无换行的 pr_err + 清单 + 退 2”，help/?
# 落到同一个 fallthrough 但写 stdout 退 0（ReadMe.c:666 每 5 个换行、收尾 \r）→ byteorder
# 不得与“已在 argv 里先出现的”--metadata 同用（上游 case 'U' 读 c.metadata，只在 `-e`/`--metadata`
# 令牌先于本条 `-U` 被解析时才置位，所以互斥是 argv 顺序相关的，见 g177 两侧实测）。UpdateSubarray
# 把可用值裁到前 5 个；Manage 的 -U 是另一个 case，
# 只允许配 --re-add（退 1）且越白名单是一句固定文案（退 2）。
expect_case "update 合法清单" 0 stdout "Valid --update options are:" --assemble --update=? /dev/md0
expect_case "update 取值非法" 2 stderr "'--update=bogus' is invalid update option" --assemble --update=bogus /dev/md0
expect_case "update 重复赋值" 2 stderr "Can only update one aspect of superblock, both name and bogus given." --assemble /dev/md0 --update=name --update=bogus
expect_case "update 模式门" 2 stderr ":option --update not valid in create mode" --create /dev/md0 --level=raid1 --update=uuid /dev/raidman-nope-a /dev/raidman-nope-b
expect_case "update grow 模式门" 2 stderr ":option --update not valid in grow mode" --grow /dev/md9 --update=uuid
expect_case "misc 模式只能改子阵列" 2 stderr "Only subarrays can be updated in misc mode" --detail /dev/md0 --update=uuid
expect_case "kill-subarray 算有 subarray" 1 stderr "暂不支持选项 --update" --detail /dev/md0 --kill-subarray=1.0 --update=uuid
expect_case "byteorder 不得带先出现的 metadata" 2 stderr "must not set metadata type with --update=byteorder." --assemble /dev/md0 --metadata=1.2 --update=byteorder
# byteorder 令牌在前时上游 case 'U' 处 c.metadata 仍为 0，不报错、放行到运行期（退 1）；
# 该放行文案按 uid 而异（非 root “must be super-user”、root “not identified in config file”），
# 故只钉退出码，逐字比对交给 root 环境下的 mdadm-parity 用例。
expect_status "byteorder 在 metadata 之前则放行到运行期" 1 --assemble /dev/md0 --update=byteorder --metadata=1.2
# mdadm.c:1366 的 super-user 门排在 1458 的 --scan 门之前，所以非 root 的 --assemble --scan
# --update 先报 super-user（expect_gate_case 非 root 那一路校门本身），root 校真值 scan 门。
expect_gate_case "assemble scan 的 update 门排在 super-user 之后" 1 stderr "--update not meaningful with a --scan assembly." --assemble --scan --update=name
expect_case "subarray 清单裁到 5 项" 2 stderr "'--update=bbl' is invalid update-subarray option" --detail /dev/md0 --update-subarray=1.0 --update=bbl
expect_case "manage 的 update 要配 re-add" 1 stderr "--update in Manage mode only allowed with --re-add." --manage --update=devicesize /dev/md0
expect_case "re-add 的 update 白名单" 2 stderr "only 'devicesize', 'bbl', 'no-bbl', and 'force-no-bbl' can be updated with --re-add" --manage --re-add --update=bogus /dev/md0
# revert-reshape 是 maps.c:171-197 update_options 里的合法拼写，真正的分支在
# super1.c:1496-1578：非法取值是解析期 exit 2，接受它才会走到装配链（root/非 root 都是
# 退 1，前者是成员盘打不开、后者是 mdadm.c:1366 的 super-user 门）。“无在途 reshape”
# 与 --invalid-backup 的 NOBACKUP 捷径需要盘上有 RESHAPE_ACTIVE，由 parity reshape-* 覆盖。
expect_status "revert-reshape 解析期被接受" 1 --assemble /dev/md9 --update=revert-reshape /dev/raidman-nope-a
expect_status "revert-reshape 可配 invalid-backup" 1 --assemble /dev/md9 --update=revert-reshape --invalid-backup /dev/raidman-nope-a
# mdadm.c:1072-1075：第二个 --backup-file 在 getopt 循环里就被拒（exit 2），且打的是
# 后一个 optarg；--backup-file 只有 ASSEMBLE/GROW 认，其余模式先撞 :option 模式门。
expect_case "backup-file 重复赋值" 2 stderr "backup file already specified, rejecting /tmp/raidman-b" --assemble /dev/md9 --backup-file=/tmp/raidman-a --backup-file=/tmp/raidman-b /dev/raidman-nope-a
expect_case "backup-file 模式门" 2 stderr ":option --backup-file not valid in create mode" --create /dev/md0 --level=raid1 --backup-file=/tmp/raidman-a /dev/raidman-nope-a /dev/raidman-nope-b
# FreezeReshape 只挂在 ASSEMBLE/INCREMENTAL（mdadm.c:671-673），其余模式都掉到
# 1183-1191 的 default 退 2；VM g145 的 a1-a6 六例两侧逐字一致（detail/misc 同属
# misc mode，manage 另有名）。两个合法模式不报错，直接放行到设备阶段。
expect_case "freeze-reshape 不在 grow 表里" 2 stderr ":option --freeze-reshape not valid in grow mode" --grow /dev/md9 --freeze-reshape
expect_case "freeze-reshape 不在 create 表里" 2 stderr ":option --freeze-reshape not valid in create mode" --create /dev/md0 --level=raid1 --freeze-reshape /dev/raidman-nope-a /dev/raidman-nope-b
expect_case "freeze-reshape 不在 misc 表里" 2 stderr ":option --freeze-reshape not valid in misc mode" --detail /dev/md9 --freeze-reshape
expect_case "freeze-reshape 不在 manage 表里" 2 stderr ":option --freeze-reshape not valid in manage mode" --manage /dev/md9 --freeze-reshape
expect_case "assemble 模式收 freeze-reshape" 2 stderr "an md device must be given in this mode" --assemble --freeze-reshape
# VM g130 A5：-W/-F 在 mdadm.c 的 opt 表里是 no_argument，带参数在 getopt 阶段就退 2，
# 文案由 glibc 用 argv[0] 拼（`<程序名>: option '--write-mostly' doesn't allow an argument`）。
expect_case "manage --write-mostly 带参数" 2 stderr "option '--write-mostly' doesn't allow an argument" --manage /dev/md0 --add --write-mostly=no /dev/raidman-nope-a
expect_case "manage --failfast 带参数" 2 stderr "option '--failfast' doesn't allow an argument" --manage /dev/md0 --add --failfast=1 /dev/raidman-nope-a
# -U 只在解析期处理，不改变“成员盘打不开”的失败链（Assemble.c 的 load_devices 排在选盘之后）。
expect_gate_case "update 不改变成员错误链" 1 stderr "has no superblock - assembly aborted" --assemble /dev/md0 --update=byteorder /dev/raidman-nope-a

# --force/-f 的模式门：switch 的是 (mode<<16)|opt（mdadm.c:367 的 O 宏），'f'/Force 只在
# 657-667 那六行里出现：BUILD/CREATE/ASSEMBLE/MISC 两种写法都认，GROW 同处理，MANAGE
# 只认长写法（667 “add device which is too large”），短 -f 在 MANAGE 是 devmode='f' 的
# --fail（910）；INCREMENTAL 不在表里，掉到 1183-1191 的 default 退 2。其余模式不报错，
# 直接放行到设备阶段。VM g116 十六例两侧逐字一致。
expect_case "force 不在 incremental 表里" 2 stderr ":option --force not valid in incremental mode" --incremental --force /dev/raidman-nope-a
expect_case "assemble 配 --test 撞模式门" 2 stderr ":option --test not valid in assemble mode" --assemble --scan --force --test
expect_case "manage 长 force 只透传" 1 stderr "error opening /dev/md0: No such file or directory" --manage /dev/md0 --force
expect_case "grow 长 force 只透传" 1 stderr "error opening /dev/md0: No such file or directory" --grow /dev/md0 --force --size=+10M
# -f 是 mdadm.c:197 的猜模式字母（!mode → MANAGE），所以在不带 --manage 时也落到 1294
# 的 open_mddev（比 1366 的 euid 门更早），非 root 下同样是 “error opening”。
expect_case "无模式短 -f 落 MANAGE" 1 stderr "error opening /dev/md0: No such file or directory" -f /dev/md0
expect_gate_case "assemble 长 force 放行到装配" 1 stderr "/dev/md0 not identified in config file." --assemble /dev/md0 --force
expect_gate_case "assemble 短 force 同长写法" 1 stderr "/dev/md0 not identified in config file." --assemble /dev/md0 -f
expect_gate_case "build 的 force 不挡 level 门" 1 stderr "a RAID level is needed to Build an array." --build /dev/md0 --force --raid-devices=2 /dev/raidman-nope-a /dev/raidman-nope-b
expect_gate_case "stop 的 force 走上游文案" 1 stderr "error opening /dev/md0: No such file or directory" --stop --force /dev/md0
expect_gate_case "detail 的 force 不改打开方式" 1 stderr "cannot open /dev/md0: No such file or directory" --detail --force /dev/md0
expect_gate_case "action 的 force 不改打开方式" 1 stderr "Couldn't open /dev/md0: No such file or directory" --misc --action=check --force /dev/md0
expect_gate_case "zero 的 force 仍是写打开" 2 stderr "Couldn't open /dev/raidman-nope-a for write - not zeroing" --zero --force /dev/raidman-nope-a
# -E 是 euid 门唯一的 MISC 豁免（mdadm.c:1366），所以这条不经 expect_gate_case。
expect_case "examine 的 force 不改读门" 1 stderr "cannot open /dev/raidman-nope-a: No such file or directory" --examine --force /dev/raidman-nope-a
# mdadm.c:912-917 把 O(INCREMENTAL,'f') 与 O(INCREMENTAL,Remove) 归进 devmode='f'，
# mdadm.c:1676 只按 devmode 分派到 IncrementalRemove()；INCREMENTAL 不在 euid 门的
# 豁免名单里（mdadm.c:1366-1371），所以非 root 仍是 “must be super-user”。
expect_gate_case "incremental 短 -f 是判坏别名" 1 stderr "loop3 does not appear to be a component of any array" --incremental -f loop3
expect_gate_case "incremental --remove 同义" 1 stderr "loop3 does not appear to be a component of any array" --incremental --remove loop3
expect_gate_case "incremental 判坏只收一个设备" 1 stderr "'--incremental --fail' can only handle one device." --incremental -f loop3 loop4
expect_gate_case "incremental 判坏要内核名" 1 stderr "incremental removal requires a kernel device name, not a file: /dev/loop3" --incremental -f /dev/loop3

# 上游 ReadMe.c 共用同一个 val 的长选项是真别名，候选必须接受同一拼写；别名生效后
# 才会走到 mdadm.c:1294 的 open_mddev（GROW/MANAGE 共用）报 “error opening”。
# 这一步在 devname 块里、比 1366 的 euid 门更早，所以 GROW 的三个用例在 root 与非
# root 下都是同一句（VM g67 两轮实测），不经 expect_gate_case。
# 设备名必须能过 ident_set_devname（config.c:209-256）：/dev/ 前缀不在 POSIX 字符集里，
# 非 mdN/md_N/md/N 拼写会先退 1，到不了 open_mddev。
expect_case "别名 raid-disks" 1 stderr "error opening /dev/md4: No such file or directory" --grow /dev/md4 --raid-disks=4
expect_case "别名 parity" 1 stderr "error opening /dev/md4: No such file or directory" --grow /dev/md4 --parity=left-asym
expect_case "devname 非 POSIX 字符" 1 stderr 'cannot be set as devname. Reason: Not POSIX compatible.' --grow /dev/raidman-compat-does-not-exist --raid-disks=4
expect_case "grow 位图设备缺失" 1 stderr "error opening /dev/md4: No such file or directory" --grow /dev/md4 --bitmap=internal
# is_devname_numbered（util.c:982-998）只认 ≤ 127 的编号，/dev/md999 因此不是“md 编号设
# 备”，往下走到 is_name_posix_compatible 又被 '/' 拦住，退 1 且在 open_mddev 之前。
expect_case "grow 编号超 127 走 devname 门" 1 stderr 'Value "/dev/md999" cannot be set as devname. Reason: Not POSIX compatible.' --grow /dev/md999 --bitmap=internal
# --homehost 的归一（mdadm.c:1329-1341）已经落地，所以 --assemble --scan 能跑到
# Assemble 的 scan 收尾：无阵列时上游是那句 “No arrays found in config file or
# automatically” + rc 1，而不是选项阶段的拦截。
expect_gate_case "homehost 扫描无阵列" 1 stderr "No arrays found in config file or automatically" --assemble --scan --homehost=h1
# scan_assemble（mdadm.c:1701-1782）按 ARRAY 行逐台 Assemble(ss, a->devname, a, NULL, c)：
# 行里有身份就不再进自动装配分支；cnt 数的是“跑过几次”（mdadm.c:1746），所以那句
# “No arrays found …” 不出现，退出码是最后一次 Assemble 的 rv（Assemble.c:1461 return 2）。
# DEVICE 指着一个普通文件，glob 得到它、fstat 不是块设备 → used=2，装配必然空手。
printf 'DEVICE %s/scan-not-blk\nARRAY /dev/md77 uuid=11111111:22222222:33333333:44444444\n' "$tmp" >"$tmp/scan-array.conf"
: >"$tmp/scan-not-blk"
expect_gate_case "scan 走 ARRAY 行分派" 2 stderr "looking for devices for /dev/md77" --assemble --scan -v -c "$tmp/scan-array.conf"
# 只剩 <ignore> 行时 mdadm.c:1735-1736 的 continue 不 cnt++，于是落进 homehost 的自动装配
# 分支（mdadm.c:1749），收尾换成那句带 “or automatically” 的 + rv=1。
printf 'DEVICE %s/scan-not-blk\nARRAY <ignore> uuid=11111111:22222222:33333333:44444444\n' "$tmp" >"$tmp/scan-ignore.conf"
expect_gate_case "scan 跳过 <ignore> 行" 1 stderr "No arrays found in config file or automatically" --assemble --scan -v -c "$tmp/scan-ignore.conf"
# -q 只改 c.verbose，而 -V 是 mdadm.c:130-132 的 fputs(Version, stderr) + exit(0)，
# 所以上游的 “静默 + 版本” 仍旧有输出，而且走的是 stderr。
expect_case "静默加短版本" 0 stderr "raidman-mdadm - RAIDman native" -qV

# 手写一个 256 字节位图超级块 + 64 字节位图数据（512 位、2 个脏位），验证 -X 的
# 逐字输出格式（bitmap.c:239 ExamineBitmap）。
python3 - "$tmp/bitmap" <<'PY'
import struct, sys
# bitmap.h:147 bitmap_super_s：magic, version, uuid[16], events, events_cleared,
# sync_size, state, chunksize, daemon_sleep, write_behind, sectors_reserved,
# nodes, cluster_name[64]，共 256 字节。
superblock = struct.pack(
    "<II16sQQQIIIII",
    0x6D746962, 4, bytes(range(1, 17)), 7, 6, 134217728,
    0, 134217728, 5, 0, 64,
) + struct.pack("<I", 0) + b"\0" * 64
bits = bytearray(64)
bits[0] = 0b0000_0011
with open(sys.argv[1], "wb") as handle:
    handle.write(superblock.ljust(256, b"\0") + bytes(bits))
PY
expect_gate_case "位图脏位统计" 0 stdout "          Bitmap : 512 bits (chunks), 2 dirty (0.4%)" -X "$tmp/bitmap"
expect_gate_case "位图字段格式" 0 stdout "       Chunksize : 128 MB" --examine-bitmap "$tmp/bitmap"
expect_gate_case "位图 UUID 逐词交换" 0 stdout "            UUID : 01020304:05060708:090a0b0c:0d0e0f10" -X "$tmp/bitmap"
expect_gate_case "位图同步容量" 0 stdout "       Sync Size : 67108864 (64.00 GiB 68.72 GB)" -X "$tmp/bitmap"
if [[ $EUID == 0 ]]; then
  if "$NATIVE_BIN" -X --brief "$tmp/bitmap" | grep -q "Bitmap :"; then
    fail "--brief 不应输出位图脏位统计行"
  fi
  log "通过: 位图 --brief 省略脏位统计"
else
  # 非 root 下 -X 被 euid 门拦在 stdout 之前，不校门就会因为空输出假通过。
  expect_case "位图 --brief 省略脏位统计" 1 stderr "$GATE_TEXT" -X --brief "$tmp/bitmap"
fi

# --auto/-a 的五个门（VM g68 两侧实测，root 与普通用户同输）：选项只属于
# CREATE/BUILD/INCREMENTAL/ASSEMBLE（mdadm.c:648-655），其余模式在 getopt 循环末尾
# 退 2（长选项带 “:”、短选项不带，mdadm.c:1183-1192）；取值走 config.c:397-441
# parse_auto()，认不出来是两行文案 exit(2)；`--super-minor=dev` 与 --auto 互斥
#（mdadm.c:1288-1291）也在门之前。
expect_case "auto 取值非法" 2 stderr '--auto flag arg of "bogus" unrecognised: use no,yes,md,mdp,part' \
  --create /dev/md0 --level=raid1 --auto=bogus /dev/raidman-nope-a /dev/raidman-nope-b
expect_case "auto 非法尾缀" 2 stderr '--auto flag arg of "mdx" unrecognised' \
  --build /dev/md9 --level=raid1 -n 2 --auto=mdx /dev/raidman-nope-a /dev/raidman-nope-b
# --auto 带值时 getopt 会把下一个非选项拿去做 optarg，所以“忘写值”在 upstream 不是
# requires an argument，而是 parse_auto 报设备名不认识。
expect_case "auto 缺值吞掉设备名" 2 stderr '--auto flag arg of "a" unrecognised' \
  --create /dev/md0 --level=raid1 --auto a b
expect_case "auto 不属于 misc" 2 stderr ":option --auto not valid in misc mode" --detail /dev/md0 --auto=yes
expect_case "auto 短拼写不属于 misc" 2 stderr "option -a not valid in misc mode" --detail -a /dev/md0
expect_case "auto 不属于 grow" 2 stderr ":option --auto not valid in grow mode" --grow /dev/md9 --auto=yes
expect_case "super-minor=dev 与 auto 互斥" 2 stderr "--super-minor=dev is incompatible with --auto" \
  --assemble /dev/md0 -m dev --auto=yes
# INCREMENTAL 的 --auto 语法合法，要走到 Incremental.c 的 stat 才失败 → 落在门后。
expect_gate_case "incremental 的 auto 合法" 1 stderr "stat failed for /dev/raidman-nope-a" \
  --incremental /dev/raidman-nope-a --auto=yes

# -e/--metadata 的标识表（maps.c:130 metadata[]）：认不出来是 “unrecognised metadata
# identifier” exit(2)，在解析循环里、与身份无关；“0.90a” 这种多一个尾巴的写法同样不认。
expect_case "metadata 标识非法（create）" 2 stderr "unrecognised metadata identifier: 0.90a" \
  --create /dev/md0 --level=raid1 --metadata=0.90a -n 2 /dev/raidman-nope-a /dev/raidman-nope-b
expect_case "metadata 标识非法（examine）" 2 stderr "unrecognised metadata identifier: bogus" \
  --examine --metadata=bogus /dev/null
# --examine 是 euid 门的豁免支（mdadm.c:1366 的 devmode=='E'），强制 0.90/1.x/imsm 仍然
# 先碰 util.c:1086 的 dev_open(O_DIRECT)：/dev/null 在打开这步就 EINVAL。
expect_case "examine 强制 0.90 仍受 O_DIRECT 限制" 1 stderr "cannot open /dev/null: Invalid argument" \
  --examine --metadata=0.90 /dev/null
expect_case "examine 强制 imsm 短拼写" 1 stderr "cannot open /dev/null: Invalid argument" \
  --examine -e imsm /dev/null
expect_case "examine 强制 1.2" 1 stderr "cannot open /dev/null: Invalid argument" \
  --examine --metadata=1.2 /dev/null
# --brief 分支同样走 dev_open(O_DIRECT)，非块设备在 open 就 EINVAL、rc=1（上游 Examine.c:64
# 的 dev_open 在 !c->scan 时 pr_err+return 1，与 --brief 分支同一个入口）。
expect_case "examine --brief 非块设备 EINVAL" 1 stderr "cannot open /dev/zero: Invalid argument" \
  --examine --brief /dev/zero
expect_case "examine --brief 空设备 EINVAL" 1 stderr "cannot open /dev/null: Invalid argument" \
  --examine --brief /dev/null
expect_case "examine --brief procfs EINVAL" 1 stderr "cannot open /proc/sys/vm/overcommit_memory: Invalid argument" \
  --examine --brief /proc/sys/vm/overcommit_memory
# 没有超级块的文件：Examine.c:106 那句带句点、rc=1；--brief 则整段静默且退 0。
head -c 4096 /dev/zero >"$tmp/plain.img"
expect_case "examine 无超级块文件" 1 stderr "No md superblock detected on $tmp/plain.img." \
  --examine "$tmp/plain.img"
# --brief 时 Examine.c:104 的 `if (!c->brief)` 连文案都不打，rv 也不置 1 → 退 0。
# 这里不能用 expect_case：它的 grep -F 永远匹不中空串。
status=0
LC_ALL=C RAIDMAN_MDADM=/definitely/not/used RAIDMAN_MDADM_BIN=/definitely/not/used \
  "$NATIVE_BIN" --examine --brief "$tmp/plain.img" >"$tmp/stdout" 2>"$tmp/stderr" || status=$?
if [[ "$status" != 0 || -s "$tmp/stdout" || -s "$tmp/stderr" ]]; then
  cat "$tmp/stdout" "$tmp/stderr" >&2
  fail "examine --brief 应该退 0 且两段输出为空: rc=$status"
fi
log "通过: examine --brief 静默无超级块 (exit=0)"

# MANAGE 的 -R/-S 是 c.runstop（mdadm.c:935-950），它不改模式，所以
# `--manage ARRAY --stop` 跟 --readonly 一样先过 ident_set_devname+open_mddev
# （mdadm.c:1286/1294），root 与普通用户同输 “error opening”；而 `--stop ARRAY` 的
# devmode 在 euid 门后面（见上面“stop 不存在的阵列”）。两句 runstop 冲突文案的
# 语序跟着后到的选项走（VM g70 两侧 root/普通用户 50 例全同）。
expect_case "manage 的 stop 先过 open_mddev" 1 stderr "error opening /dev/md99: No such file or directory" \
  --manage /dev/md99 --stop
expect_case "manage 的 stop 短拼写同义" 1 stderr "error opening /dev/md99: No such file or directory" \
  --manage /dev/md99 -S
expect_case "manage 的 readonly 也是先 open_mddev" 1 stderr "error opening /dev/md99: No such file or directory" \
  --manage /dev/md99 --readonly
expect_case "manage 的 readwrite 不折到 MISC" 1 stderr "error opening /dev/md99: No such file or directory" \
  --manage /dev/md99 --readwrite
expect_case "manage 先 stop 后 run" 2 stderr "Cannot both Stop and Run an array" \
  --manage /dev/md99 --stop --run
expect_case "manage 先 run 后 stop" 2 stderr "Cannot both Run and Stop an array" \
  --manage /dev/md99 -R -S
# mdadm.c:343：MANAGE 里只有 -a/-r/-f/W/... 那批（DEVICE_ACTION_VALS）会给设备名定
# disposition，--stop/--readonly 都不行，所以设备名跟在它们后面是解析期 exit(2)。
expect_case "manage 的 stop 不能带成员设备" 2 stderr "Must give one of -a/-r/-f for subsequent devices" \
  --manage /dev/md99 --stop /dev/sda1
# 门序：devname 合法性（mdadm.c:1286）在 runstop 之后、open_mddev 之前，>127 的编号
# 不是“已编号阵列”（util.c:1019），于是走 POSIX 字符集判定。
expect_case "manage 的 stop 不绕过 devname 门" 1 stderr \
  'Value "/dev/md999" cannot be set as devname. Reason: Not POSIX compatible.' \
  --manage /dev/md999 --stop

# ---------- --detail-platform：无 IMSM 固件主机的退化面（VM g186 P1 两侧 97 探针逐字全等）----------
# Detail_Platform()（Detail.c:877-921）只在 ss==NULL 时被 mdadm.c:1543 顶成 scan=1；ss 非空就
# 按 Detail.c:885-896 单派发，没有 detail_platform 的元数据只留一句
# “%s metadata is platform independent”（Detail.c:891-892）且 err 保持 1。super-intel.c:2788-2792
# 的 “no active Intel(R) RAID controller found.” 要 verbose>0，--export 改走
# export_detail_platform_imsm()（super-intel.c:2873-2886）打 NO_INTEL_DEVICES。--scan 把 err
# 清零重算（Detail.c:901-920），所以 -e imsm --scan 丢掉了 imsm 那个 2、其余五型全平台无关
# 时退 0；反过来 -e ddf --scan 会把 imsm 的 2 折回来。
expect_gate_quiet_case "detail-platform 默认静默" 2 --detail-platform
expect_gate_case "detail-platform -v 枚举 superlist" 2 stderr "mdadm: checking metadata 0.90" --detail-platform -v
expect_gate_case "detail-platform -v 的 imsm 退化句" 2 stderr "mdadm: no active Intel(R) RAID controller found." --detail-platform -v
expect_gate_quiet_case "detail-platform -q -v 仍全静默" 2 --detail-platform -q -v
expect_gate_case "detail-platform -e imsm -v" 2 stderr "mdadm: no active Intel(R) RAID controller found." --detail-platform -e imsm -v
expect_gate_case "detail-platform -e imsm --export -v" 2 stderr "mdadm: IMSM_DETAIL_PLATFORM_ERROR=NO_INTEL_DEVICES" --detail-platform -e imsm --export -v
expect_gate_case "detail-platform -e imsm --scan -v 的 scan 清零退 0" 0 stderr "mdadm: checking metadata gpt" --detail-platform -e imsm --scan -v
expect_gate_quiet_case "detail-platform -e ddf 退 1 且静默" 1 --detail-platform -e ddf
expect_gate_case "detail-platform -e ddf -v 平台无关" 1 stderr "mdadm: ddf metadata is platform independent" --detail-platform -e ddf -v
expect_gate_case "detail-platform -e 1.2 -v 折名 1.x" 1 stderr "mdadm: 1.x metadata is platform independent" --detail-platform -e 1.2 -v
expect_gate_case "detail-platform -e ddf --scan -v 折进 imsm 的 2" 2 stderr "mdadm: checking metadata imsm" --detail-platform -e ddf --scan -v

# ---------- --spare-devices ↔ --level 的两道互斥门（VM g190 round4 的 sp-* 探针逐字全等）----------
# 上游是单遍 getopt 循环，同一对冲突按 argv 次序落在两个 case 上，文案也不同形：
# mdadm.c:635-639（-x 在后，带数字级别）与 mdadm.c:506-510（-x 在前，带原始 optarg）。
# 634 排在 parse_num 之前，所以 --spare-devices=0 同样出局（门与数值无关）；
# mdadm.c:630-634 的 “set twice” 用 `if (s.sparedisks)`，非零才算已设。
expect_case "spare-devices 在 level 之后：数字级别" 2 stderr \
  "mdadm: spare-devices setting is incompatible with raid level 0" \
  --create /dev/md9 --raid-devices=2 --level=0 --spare-devices=1 /dev/loop9 /dev/loop10
expect_case "spare-devices 在 level 之后：linear 折 -1" 2 stderr \
  "mdadm: spare-devices setting is incompatible with raid level -1" \
  --create /dev/md9 --raid-devices=2 --level=linear --spare-devices=1 /dev/loop9 /dev/loop10
expect_case "spare-devices=0 也撞 level 门" 2 stderr \
  "mdadm: spare-devices setting is incompatible with raid level 0" \
  --create /dev/md9 --raid-devices=2 --level=0 --spare-devices=0 /dev/loop9 /dev/loop10
expect_case "spare-devices 在 level 之前：optarg 原文" 2 stderr \
  "mdadm: raid level 0 is incompatible with spare-devices setting." \
  --create /dev/md9 --raid-devices=2 --spare-devices=1 --level=0 /dev/loop9 /dev/loop10
expect_case "spare-disks 别名与 stripe 同判" 2 stderr \
  "mdadm: raid level stripe is incompatible with spare-devices setting." \
  --create /dev/md9 --raid-devices=2 --spare-disks=1 --level=stripe /dev/loop9 /dev/loop10
expect_case "spare-devices 重复赋值" 2 stderr \
  "mdadm: spare-devices set twice: 1 and 2" \
  --create /dev/md9 --raid-devices=2 --level=1 --spare-devices=1 --spare-devices=2 \
  /dev/loop9 /dev/loop10 /dev/loop11
expect_case "spare-devices 非十进制" 2 stderr \
  "mdadm: invalid number of spare-devices: 1x" \
  --create /dev/md9 --raid-devices=2 --level=1 --spare-devices=1x /dev/loop9 /dev/loop10
expect_case "spare-devices 负数" 2 stderr \
  "mdadm: invalid number of spare-devices: -2" \
  --create /dev/md9 --raid-devices=2 --level=1 --spare-devices=-2 /dev/loop9 /dev/loop10
# 更早的 --level 令牌自己的门（mdadm.c:488-497）在循环里必然先跑，所以非法级别不会被
# 后来的 -x 文案盖掉。
expect_case "非法级别先于 spare-devices 报错" 2 stderr "mdadm: invalid raid level: bogus" \
  --create /dev/md9 --raid-devices=2 --level=bogus --spare-devices=junk /dev/loop9 /dev/loop10
expect_case "重复级别先于 spare-devices 报错" 2 stderr \
  "mdadm: raid level may only be set once.  Second value is raid5." \
  --create /dev/md9 --raid-devices=2 --level=raid1 --level=raid5 --spare-devices=junk \
  /dev/loop9 /dev/loop10 /dev/loop11
# -x 只在 CREATE 有 case（mdadm.c:629），BUILD 先被 mdadm.c:1185-1192 的模式门拦下。
expect_case "spare-devices 不能配 --build" 2 stderr ":option --spare-devices not valid in build mode" \
  --build /dev/md9 --level=0 --raid-devices=2 --spare-devices=1 /dev/loop9 /dev/loop10

log "原生兼容 CLI 契约通过；未执行 mdadm 程序"
