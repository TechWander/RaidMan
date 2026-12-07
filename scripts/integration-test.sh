#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

[[ "${RAIDMAN_ALLOW_DESTRUCTIVE:-0}" == "1" ]] || fail "真实集成测试会操作 loop 块设备，必须显式设置 RAIDMAN_ALLOW_DESTRUCTIVE=1"
[[ "$(id -u)" == "0" ]] || fail "真实集成测试需要 root"

need losetup
need truncate
need dd
need python3
need sfdisk
max_part="$(cat /sys/module/loop/parameters/max_part 2>/dev/null || echo 0)"
use_kpartx=0
if [[ "$max_part" == "0" ]]; then
  need sgdisk
  need kpartx
  use_kpartx=1
else
  need partprobe
fi
NATIVE_BIN="${RAIDMAN_NATIVE_BIN:-$ROOT/target/release/raidman-mdadm}"
RAIDMAN_BIN="${RAIDMAN_BIN:-$ROOT/target/release/raidman}"
if command -v mdadm >/dev/null 2>&1; then
  fail "测试环境必须不安装 mdadm，以验证原生后端没有外部依赖"
fi
[[ -x "$NATIVE_BIN" ]] || fail "缺少原生兼容二进制，请先运行 cargo build --release"
[[ -x "$RAIDMAN_BIN" ]] || fail "缺少 raidman，请先运行 cargo build --release"

ARRAY=/dev/md127
EXPECTED_ARRAY_NAME="$(hostname):127"
# 集成测试要求独占扫描视野：RAIDMAN_INCLUDE_LOOP_DEVICES=1 会把所有 loop 设备
# 纳入 --scan 全盘装配，其它实验/演示遗留的绑定 loop（及其上的 md 超级块）
# 必须先清理，否则会混入非预期阵列。dm 分区成员的槽位 stop 后会以
# clear/inactive 状态保留（内核特性，上游同样），这类残留槽位可以直接接管
# 停止并释放，只有真正活动中的阵列才拒绝测试。
for state_dir in /sys/block/md*; do
  [[ -e "$state_dir" ]] || continue
  array_name="${state_dir##*/}"
  state="$(cat "$state_dir/md/array_state" 2>/dev/null || echo unknown)"
  if [[ "$state" == "clear" || "$state" == "inactive" ]]; then
    [[ -e "/dev/$array_name" ]] || mknod "/dev/$array_name" b 9 "${array_name#md}"
    "$NATIVE_BIN" --stop "/dev/$array_name" >/dev/null 2>&1 || true
    for _ in $(seq 1 25); do
      [[ -e "$state_dir" ]] || break
      sleep 0.2
    done
    state="$(cat "$state_dir/md/array_state" 2>/dev/null || echo missing)"
  fi
  [[ "$state" == "missing" ]] || fail "/dev/$array_name 已被占用，拒绝测试（array_state=$state）"
done
# 清理外来 md 超级块：上一次被中断的场景可能留下 kpartx 映射（/dev/dm-*），其上的
# v1.x 超级块还写着 hostname:127。--assemble --scan 会把这类阵列装进 md127 槽位，本测试
# 自己的阵列只能退到 /dev/md/127_0（VM g125 P1-P4 两侧逐字一致：同名 ident 冲突时先被
# 枚举到的那台拿数字槽位，其余加 _0/_1 后缀并落到动态 minor），dd 因此读到外来数据。
# 这不是候选缺陷，是扫描视野没被本测试独占，所以只清“没挂载且带 md 超级块”的 dm 设备：
# 无 md 签名时 --zero-superblock 只会报 Unrecognised md component device 并原样留着盘。
for dm in /dev/dm-*; do
  [[ -b "$dm" ]] || continue
  resolved="$(readlink -f "$dm")"
  awk -v dev="$resolved" '$1 == dev {found = 1} END {exit !found}' /proc/mounts && continue
  "$NATIVE_BIN" --examine "$dm" >/dev/null 2>&1 || continue
  "$NATIVE_BIN" --zero-superblock --force "$dm" >/dev/null 2>&1
  log "已清理外来 md 超级块: $dm"
done
# 解绑全部遗留 loop：其上的超级块会被 --scan 全盘装配吸入，制造非预期阵列。
while read -r loop_path _; do
  losetup -d "$loop_path" 2>/dev/null || true
done < <(losetup -a 2>/dev/null | grep '^/dev/loop')

tmp="$(mktemp -d)"
loops=()
mapped_loops=()
partition_devices=()
export RAIDMAN_SLOT_REGISTRY="$tmp/slots.json"
export RAIDMAN_BACKEND=system
export RAIDMAN_INCLUDE_LOOP_DEVICES=1

cleanup() {
  set +e
  for array_name in md127 md126 md255 md254; do
    if [[ -e "/sys/block/$array_name" ]]; then
      "$NATIVE_BIN" --stop "/dev/$array_name" >/dev/null 2>&1
    fi
    # stop 后 dm 分区成员的槽位可能以 clear 保留：内核需要设备节点才能
    # 再次下发 stop，节点缺失时先创建，确保测试槽位彻底释放。
    if [[ -e "/sys/block/$array_name" ]]; then
      [[ -e "/dev/$array_name" ]] || mknod "/dev/$array_name" b 9 "${array_name#md}"
      "$NATIVE_BIN" --stop "/dev/$array_name" >/dev/null 2>&1
      for _ in $(seq 1 25); do
        [[ -e "/sys/block/$array_name" ]] || break
        sleep 0.2
      done
    fi
  done
  for loop in "${mapped_loops[@]}"; do
    kpartx -d "$loop" >/dev/null 2>&1
  done
  for loop in "${loops[@]}"; do
    # 阵列可能刚刚 stop，内核可能短暂持有 loop，重试避免遗漏造成孤儿设备（int16 实测
    # 收尾每个 loop 都要转几轮才脱手）。真退不出来时不能只靠下一句 losetup --find 的
    # EBUSY 把测试抬走，这里补一条告警把现场报出来。
    for _ in $(seq 1 30); do
      losetup -l -n "$loop" | grep -q . || break
      losetup -d "$loop" 2>/dev/null || true
      sleep 0.2
    done
    if losetup -l -n "$loop" | grep -q .; then
      printf '[raidman] 警告: %s 仍被占用，未能 detach\n' "$loop" >&2
    fi
  done
  rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

for index in 1 2 3 4 5 6; do
  image="$tmp/disk-$index.img"
  truncate -s 256M "$image"
  loop="$(losetup --find --show --partscan "$image")"
  loops+=("$loop")
done
[[ "${#loops[@]}" == "6" ]] || fail "无法创建 6 个 loop 设备"

log "使用测试 loop 设备: ${loops[*]}"

wait_array() {
  local status=0 action state md
  "$NATIVE_BIN" --wait "$1" || status=$?
  [[ "$status" == "0" || "$status" == "1" ]] || return "$status"
  if [[ "$status" == "1" ]]; then
    md="/sys/block/${1#*/dev/}/md"
    [[ -d "$md" ]] || fail "--wait 返回 1，但阵列不存在: $1"
    state="$(cat "$md/array_state" 2>/dev/null || true)"
    [[ -n "$state" && "$state" != "clear" && "$state" != "inactive" ]] || \
      fail "--wait 返回 1，但阵列未活动: $state"
    action="$(cat "$md/sync_action" 2>/dev/null || true)"
    [[ -z "$action" || "$action" == "idle" || "$action" == "none" ]] || \
      fail "--wait 返回 1，但阵列未处于 idle/none: $action"
  fi
}

# stop 后内核是否释放 /sys/block 槽位取决于成员设备类型：整盘成员立即释放，
# kpartx/dm 分区成员的槽位会以 clear 状态保留（实测上游 mdadm 同样行为），
# 因此“不应激活”断言只检查 array_state，不检查槽位条目是否存在。
assert_array_not_active() {
  if [[ -e "/sys/block/$1" ]]; then
    local state
    state="$(cat "/sys/block/$1/md/array_state" 2>/dev/null || echo missing)"
    [[ "$state" == "clear" || "$state" == "inactive" || "$state" == "missing" ]] || \
      fail "${2:-/dev/$1 不应处于激活状态（array_state=$state）}"
  fi
}

# 收尾用的 stop 会撞瞬时持有者：udev 在阵列状态变化时跑发行版 mdadm --incremental，
# 它会按 O_RDONLY|O_EXCL 占住节点（Manage.c:191-227 的同一道门）。两侧在这扇门上的真值
# 都是 “Cannot get exclusive access …” rc=1（VM g124 U1/U3 实测），不是候选缺陷，所以这里
# 按“停到槽位消失为止”重试，而不是把一次 EBUSY 抬走整轮。
stop_until_gone() { # stop_until_gone <设备节点>
  local array="$1" attempt
  for attempt in $(seq 1 50); do
    "$NATIVE_BIN" --stop "$array" >/dev/null 2>&1 && return 0
    [[ -e "/sys/block/${array#/dev/}" ]] || return 0
    sleep 0.2
  done
  fail "$array 始终停不下来（被持续占用）"
}

# 上游 mdadm.c 的 ASSEMBLE 分支只收 ReadMe.c:158 那张表里的长选项，--test 只在
# MONITOR/MANAGE/MISC 三种模式里合法（mdadm.c:873/953/1036）→ “装配干跑”根本不存在，
# 解析期就退 2（VM g111 G1/G2 两侧逐字一致）。
assert_assemble_rejects_test() { # assert_assemble_rejects_test <标签> <命令...>
  local label="$1"
  shift
  set +e
  "$NATIVE_BIN" "$@" >"$tmp/$label.out" 2>&1
  local status=$?
  set -e
  [[ "$status" == "2" ]] || { cat "$tmp/$label.out" >&2; fail "$label 应在解析期拒绝 --test"; }
  grep -q ':option --test not valid in assemble mode' "$tmp/$label.out"
}

bump_sb_events() { # bump_sb_events <设备> <增量>：抬高 1.x 超级块 events 并按 super1.c
  # 的算法重算校验和，用来造“事件数落后”的成员盘。
  python3 - "$1" "$2" <<'PY'
import os
import sys

path, delta = sys.argv[1], int(sys.argv[2])
offset = 8 * 512
with open(path, 'r+b', buffering=0) as stream:
    stream.seek(offset)
    superblock = bytearray(stream.read(4096))
    assert int.from_bytes(superblock[0:4], 'little') == 0xA92B4EFC
    events = int.from_bytes(superblock[200:208], 'little') + delta
    superblock[200:208] = events.to_bytes(8, 'little')
    superblock[216:220] = b'\0' * 4
    max_dev = int.from_bytes(superblock[220:224], 'little')
    length = 256 + max_dev * 2
    total = 0
    for position in range(0, length - 3, 4):
        word = 0 if position == 216 else int.from_bytes(superblock[position:position + 4], 'little')
        total += word
    if (length - 4) % 4 == 2:
        total += int.from_bytes(superblock[length - 2:length], 'little')
    checksum = ((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF
    superblock[216:220] = checksum.to_bytes(4, 'little')
    stream.seek(offset)
    stream.write(superblock)
    os.fsync(stream.fileno())
PY
}

sb_events() { # sb_events <设备>：读回 1.x 超级块的 events（--force 抬完要核盘上真值）
  python3 - "$1" <<'PY'
import sys
with open(sys.argv[1], 'rb', buffering=0) as stream:
    stream.seek(8 * 512)
    print(int.from_bytes(stream.read(4096)[200:208], 'little'))
PY
}

make_stale_array() { # make_stale_array <级别> <盘数> <事件增量>：建阵、写样本、停阵，
  # 再把首盘事件数抬高（增量 0 表示只留一个干净的可装配现场）。
  local level="$1" disks="$2" delta="$3"
  reset_test_array
  "$NATIVE_BIN" --create "$ARRAY" --level "$level" --raid-devices "$disks" --metadata 1.2 --run "${loops[@]:0:$disks}"
  wait_array "$ARRAY"
  dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
  "$NATIVE_BIN" --stop "$ARRAY"
  if [[ "$delta" != "0" ]]; then
    bump_sb_events "${loops[0]}" "$delta"
  fi
}

# 上游 mdadm.c:873/953/1036 只在 MONITOR/MANAGE/MISC 三种模式里接受 --test，CREATE 分支
# 根本不认——解析期就 mdadm.c:1186 的 “:option --test not valid in create mode” 退 2。
set +e
"$NATIVE_BIN" --create --test "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[0]}" "${loops[1]}" >"$tmp/create-test.out" 2>&1
create_test_status=$?
set -e
[[ "$create_test_status" == "2" ]] || { cat "$tmp/create-test.out" >&2; fail "--create --test 应在解析期被拒"; }
grep -q ':option --test not valid in create mode' "$tmp/create-test.out"
assert_array_not_active md127 "create --test 被拒后不应启动阵列"
if "$NATIVE_BIN" --examine "${loops[0]}" >/dev/null 2>&1; then
  fail "create --test 被拒仍写入了成员超级块"
fi

"$NATIVE_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run --write-mostly "${loops[0]}" --failfast "${loops[1]}"
wait_array "$ARRAY"
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/raid1-detail"
grep -q 'Raid Level : raid1' "$tmp/raid1-detail"
grep -q "Name : $EXPECTED_ARRAY_NAME" "$tmp/raid1-detail"
grep -q 'Used Dev Size :' "$tmp/raid1-detail"
grep -q 'UUID :' "$tmp/raid1-detail"
LC_ALL=C "$NATIVE_BIN" --detail --export "$ARRAY" >"$tmp/raid1-detail-export"
grep -q '^MD_LEVEL=raid1$' "$tmp/raid1-detail-export"
grep -q '^MD_DEVICES=2$' "$tmp/raid1-detail-export"
grep -q "^MD_NAME=$EXPECTED_ARRAY_NAME$" "$tmp/raid1-detail-export"
grep -q '^MD_UUID=' "$tmp/raid1-detail-export"
grep -q '^MD_DEVICE_.*_ROLE=' "$tmp/raid1-detail-export"
grep -q '^MD_DEVICE_.*_DEV=' "$tmp/raid1-detail-export"
"$NATIVE_BIN" --detail --test "$ARRAY" >/dev/null
LC_ALL=C "$NATIVE_BIN" --examine "${loops[0]}" >"$tmp/raid1-examine"
grep -q 'Flags : write-mostly' "$tmp/raid1-examine"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[1]}" >"$tmp/raid1-examine-second"
grep -q 'Flags : write-mostly failfast' "$tmp/raid1-examine-second"
for field in 'Array UUID :' 'Device UUID :' 'Unused Space :' 'State : clean' 'Update Time :' 'Checksum :'; do
  grep -q "$field" "$tmp/raid1-examine"
done
LC_ALL=C "$NATIVE_BIN" --examine --export "${loops[0]}" >"$tmp/raid1-examine-export"
for key in MD_LEVEL MD_DEVICES MD_NAME MD_UUID MD_UPDATE_TIME MD_DEV_UUID MD_EVENTS; do
  grep -q "^${key}=" "$tmp/raid1-examine-export"
done
# --examine --scan 走 super1.c:626 的 conf 行形式（“ARRAY <dev>  metadata=.. UUID=..”），
# 不是 --examine <dev> 的 “Array UUID :” 详情行（VM g105 两侧逐字节相同）。
LC_ALL=C "$NATIVE_BIN" --examine --scan >"$tmp/examine-scan"
grep -q '^ARRAY /dev/md/127  metadata=1\.2 UUID=' "$tmp/examine-scan"
LC_ALL=C "$NATIVE_BIN" --detail --scan --export >"$tmp/detail-scan-export"
grep -q '^MD_LEVEL=raid1$' "$tmp/detail-scan-export"
LC_ALL=C "$NATIVE_BIN" --detail --scan >"$tmp/detail-scan"
grep -q '^ARRAY /dev/md127 metadata=1\.2 UUID=' "$tmp/detail-scan"
set +e
"$NATIVE_BIN" --detail --test /dev/null >"$tmp/detail-test-error.out" 2>&1
detail_test_error_status=$?
set -e
[[ "$detail_test_error_status" == "4" ]] || fail "--detail --test 读取错误应返回 4"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "RAID1 创建后处于降级状态"
log "通过: 真实 RAID1 创建、detail 与 sysfs 状态"

wait_kicked() { # 等内核把被标 faulty 的 rdev 真正从槽位踢下（state 不再 blocked）
  # 依据 md.c:3182-3199：写 state=re-add 要求 Faulty && raid_disk==-1 && saved_raid_disk>=0，
  # 而踢盘是 md 线程异步做的；不等就会出现“同一句 --re-add 一侧 succeed、一侧
  # Cannot open”的伪差异（VM g98 四组合矩阵实测）。
  local entry state
  entry="/sys/block/${1##*/}/md/dev-$(basename "$2")/state"
  for _ in $(seq 1 100); do
    state="$(cat "$entry" 2>/dev/null || true)"
    [[ -z "$state" || "$state" != *blocked* ]] && return 0
    sleep 0.2
  done
  return 0
}

set +e
"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[0]}" >"$tmp/remove-active.out" 2>&1
remove_active_status=$?
set -e
[[ "$remove_active_status" != "0" ]] || fail "直接移除活动成员应被拒绝"
grep -q 'hot remove failed for .*: Device or resource busy' "$tmp/remove-active.out"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "拒绝移除活动成员后阵列发生降级"

# --manage --test 在上游只是收尾返回码的修饰：test 只出现在 Manage.c:1374/1721/1729，
# Manage_add / Manage_remove 根本收不到它，所以“干跑”会真加盘、真写手足超级块、真
# 摘盘（VM g106 逐行对齐：--test --add 后 dev-loopNN 进 sysfs、新盘上已有 a92b4efc，
# --test --remove 打 “hot removed ... from /dev/md127”）。这里用可丢弃的 spare 跑完整
# 闭环，不碰冗余。
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --add "${loops[3]}" >"$tmp/manage-test-add.out" 2>&1
manage_test_add_status=$?
set -e
if [[ "$manage_test_add_status" != "0" ]]; then
  cat "$tmp/manage-test-add.out" >&2
  fail "manage --test --add 应与真加盘一样返回 0"
fi
grep -q "added ${loops[3]}" "$tmp/manage-test-add.out"
"$NATIVE_BIN" --examine "${loops[3]}" >/dev/null \
  || fail "manage --test --add 未写入成员超级块（上游同样会写）"
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --remove "${loops[3]}" >"$tmp/manage-test-remove.out" 2>&1
manage_test_remove_status=$?
set -e
[[ "$manage_test_remove_status" == "0" ]] \
  || { cat "$tmp/manage-test-remove.out" >&2; fail "manage --test --remove spare 应返回 0"; }
grep -q 'hot removed' "$tmp/manage-test-remove.out"
if [[ -e "/sys/block/md127/md/dev-${loops[3]##*/}" ]]; then
  fail "manage --test --remove 未真正摘掉 spare"
fi
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "摘掉 spare 后阵列降级"
# 上一段“干跑”已在 loop 上留下手足超级块，抹干净再跑后面的真实 add 用例。
"$NATIVE_BIN" --zero-superblock "${loops[3]}" >/dev/null 2>&1 || true
"$NATIVE_BIN" --manage "$ARRAY" --add --write-mostly --failfast "${loops[3]}" --readwrite --failfast "${loops[4]}"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[3]}" >"$tmp/manage-flags-3"
grep -q 'Flags : write-mostly failfast' "$tmp/manage-flags-3"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[4]}" >"$tmp/manage-flags-4"
grep -q 'Flags : failfast' "$tmp/manage-flags-4"
if grep -q 'write-mostly' "$tmp/manage-flags-4"; then
  fail "--readwrite 未清除后续设备的 write-mostly"
fi
# 上游没有“只改在位成员标志”的写法：-w/--readwrite 只把后续设备的 writemostly 置成
# FlagClear（mdadm.c:417-420），不会设 devmode；而 MANAGE 里成员设备前必须先给
# -a/-r/-f（mdadm.c:342-346）→ 两侧都退 2（VM g107 实测）。要换标志只能先摘再 --add。
set +e
"$NATIVE_BIN" --manage "$ARRAY" --readwrite "${loops[3]}" >"$tmp/manage-rw-no-devmode.out" 2>&1
manage_rw_status=$?
set -e
[[ "$manage_rw_status" == "2" ]] \
  || { cat "$tmp/manage-rw-no-devmode.out" >&2; fail "--manage <阵列> --readwrite <成员> 应因缺 devmode 被拒"; }
grep -q 'Must give one of -a/-r/-f for subsequent devices' "$tmp/manage-rw-no-devmode.out"
"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[3]}"
"$NATIVE_BIN" --zero-superblock "${loops[3]}" >/dev/null 2>&1 || true
"$NATIVE_BIN" --manage "$ARRAY" --add --readwrite --failfast "${loops[3]}"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[3]}" >"$tmp/manage-flags-3-readwrite"
grep -q 'Flags : failfast' "$tmp/manage-flags-3-readwrite"
if grep -q 'write-mostly' "$tmp/manage-flags-3-readwrite"; then
  fail "--add --readwrite 未清除 write-mostly"
fi
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" >"$tmp/manage-test-noop.out" 2>&1
manage_test_noop_status=$?
set -e
# 只给阵列名时 devs_found==1，mdadm.c:1401 的 `!rv && devs_found > 1` 门让
# Manage_subdevs 根本不会被调用（Manage.c:1721 的 test&&count==0→2 也就走不到），
# 所以上游这里是空操作退 0（VM g108 两侧同 rc）。
[[ "$manage_test_noop_status" == "0" ]] \
  || { cat "$tmp/manage-test-noop.out" >&2; fail "manage --test 无成员应退 0（不调 Manage_subdevs）"; }

set +e
"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[3]}" "${loops[4]}" >"$tmp/manage-drop-spares.out" 2>&1
set -e
log "通过: manage 批量 add/remove、成员标志与 --test 非干跑语义"

dd if=/dev/urandom of="$tmp/pattern" bs=1M count=1 status=none
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
"$NATIVE_BIN" --manage "$ARRAY" --fail "${loops[1]}"
set +e
"$NATIVE_BIN" --detail --test "$ARRAY" >"$tmp/degraded-detail-test"
detail_test_status=$?
set -e
[[ "$detail_test_status" == "1" ]] || fail "--detail --test 降级阵列应返回 1"
grep -q 'State : .*degraded' "$tmp/degraded-detail-test"
"$RAIDMAN_BIN" --json diagnose "$ARRAY" >"$tmp/diagnostic.json"
python3 - "$tmp/diagnostic.json" <<'PY'
import json
import sys
with open(sys.argv[1], encoding='utf-8') as stream:
    data = json.load(stream)
assert any(item['code'] == 'DEGRADED' for item in data['diagnostics']), data
PY
dd if="$ARRAY" of="$tmp/degraded-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/degraded-read"
log "通过: 降级诊断与冗余读取"

"$RAIDMAN_BIN" --json recover --array "$ARRAY" --replacement "${loops[2]}" --execute >"$tmp/recovery.out"
for _ in $(seq 1 120); do
  degraded="$(cat "/sys/block/md127/md/degraded" 2>/dev/null || echo missing)"
  [[ "$degraded" == "0" ]] && break
  sleep 1
done
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "重建后阵列仍降级"
dd if="$ARRAY" of="$tmp/recovered-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/recovered-read"
log "通过: 健康替代盘重建与数据校验"

"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[1]}"
"$NATIVE_BIN" --manage "$ARRAY" --fail "${loops[2]}"
wait_kicked "$ARRAY" "${loops[2]}"
# 负例：已经 --remove 掉的盘两条 re-add 路都走不通——sysfs 里已经没有 dev-<disk> 目录，
# attempt_re_add 又只遍历仍在 mddev->disks 里的 rdev（VM g94 A2b/A3：--test 与直接
# re-add 两侧都是 rc1 + “--re-add for … is not possible”）。
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --re-add "${loops[1]}" >"$tmp/readd-removed.out" 2>&1
readd_removed_status=$?
set -e
if [[ "$readd_removed_status" != "1" ]]; then
  cat "$tmp/readd-removed.out" >&2
  fail "已移除设备 re-add 应返回 1"
fi
grep -q -- '--re-add for .* is not possible' "$tmp/readd-removed.out"
# 正例：仍在阵列里、只被标 faulty 的盘走 Manage.c:1592-1601 的 sysfs state=re-add，
# 成功就打 “re-add %s to %s succeed” 并 break，既不 count++ 也不是干跑；收尾因
# count==0 让 --test 退 2（Manage.c:1721，VM g95 T2 实测）。
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --re-add "${loops[2]}" >"$tmp/readd-test.out" 2>&1
readd_test_status=$?
set -e
if [[ "$readd_test_status" != "2" ]]; then
  cat "$tmp/readd-test.out" >&2
  fail "sysfs re-add 的 --test 应因 count==0 返回 2"
fi
grep -qE 're-add /dev/[^ ]+ to md127 succeed' "$tmp/readd-test.out" \
  || { cat "$tmp/readd-test.out" >&2; fail "sysfs re-add 未打 succeed"; }
wait_array "$ARRAY"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "re-add 后阵列仍降级"
dd if="$ARRAY" of="$tmp/readded-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/readded-read"
log "通过: 故障盘 sysfs re-add 与已移除盘的 not possible 门"

"$RAIDMAN_BIN" --json migrate --array "$ARRAY" --target-level raid5 --add-disk "${loops[3]}" --backup-file "$tmp/backup" >"$tmp/unsupported.json"
python3 - "$tmp/unsupported.json" <<'PY'
import json
import sys
with open(sys.argv[1], encoding='utf-8') as stream:
    plan = json.load(stream)
assert plan['feasible'] is False, plan
assert plan['commands'] == [], plan
PY
log "通过: 安全拒绝内核不支持的 RAID1 → RAID5 在线重塑"

"$NATIVE_BIN" --stop "$ARRAY"
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[0]}" "${loops[2]}"
dd if="$ARRAY" of="$tmp/assembled-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/assembled-read"
log "通过: 停止后装配与数据读取"

"$NATIVE_BIN" --stop "$ARRAY"
for member in "${loops[0]}" "${loops[1]}" "${loops[2]}"; do
  "$NATIVE_BIN" --zero-superblock "$member"
done
cat >"$tmp/partition-specs.json" <<JSON
[
  {"disk": "${loops[3]}", "label": "data-a", "size_mib": 128, "type_code": "0xFD00"},
  {"disk": "${loops[4]}", "label": "data-b", "size_mib": 128, "type_code": "0xFD00"}
]
JSON
"$RAIDMAN_BIN" --json partitions plan "$tmp/partition-specs.json" >"$tmp/partition-plan.json"
mapfile -t partition_devices < <(python3 - "$tmp/partition-plan.json" <<'PY'
import json
import sys
with open(sys.argv[1], encoding='utf-8') as stream:
    plan = json.load(stream)
assert len(plan['partitions']) == 2, plan
for partition in plan['partitions']:
    assert partition['start_mib'] == 1, partition
    assert partition['size_mib'] == 128, partition
    assert partition['type_code'].upper() == '0XFD00', partition
for partition in sorted(plan['partitions'], key=lambda item: item['disk']):
    print(partition['device'])
PY
)
[[ "${#partition_devices[@]}" == "2" ]] || fail "分区计划未返回两个成员设备"
if [[ "$use_kpartx" == "1" ]]; then
  mapped_loops+=("${loops[3]}" "${loops[4]}")
fi
"$RAIDMAN_BIN" --json partitions apply "$tmp/partition-specs.json" \
  --confirm-destructive --wipe-signatures >"$tmp/partition-apply.json"
for device in "${partition_devices[@]}"; do
  [[ -b "$device" ]] || fail "loop 分区节点未出现: $device"
done
python3 - "${loops[3]}" "${loops[4]}" <<'PY'
import json
import subprocess
import sys
for disk in sys.argv[1:]:
    table = json.loads(subprocess.check_output(['sfdisk', '--json', disk], text=True))
    partitions = table['partitiontable']['partitions']
    assert len(partitions) == 1, (disk, partitions)
    partition = partitions[0]
    assert partition['start'] == 2048, (disk, partition)
    assert partition['size'] == 128 * 2048, (disk, partition)
    assert partition['type'].upper() in {
        'FD00',
        'A19D880F-05FC-4D3B-A006-743F0F84911E',
    }, (disk, partition)
PY
"$NATIVE_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run "${partition_devices[@]}"
wait_array "$ARRAY"
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/partition-detail"
grep -q 'Raid Level : raid1' "$tmp/partition-detail"
array_uuid="$(awk -F': ' '/^[[:space:]]+UUID :/ {print $2}' "$tmp/partition-detail")"
[[ -n "$array_uuid" ]] || fail "无法读取分区阵列 UUID"
for device in "${partition_devices[@]}"; do
  member_uuid="$(LC_ALL=C "$NATIVE_BIN" --examine "$device" | awk -F': ' '/Array UUID :/ {print $2}')"
  [[ "$member_uuid" == "$array_uuid" ]] || fail "分区 $device 不属于阵列 $ARRAY"
done
for loop in "${loops[3]}" "${loops[4]}"; do
  if "$NATIVE_BIN" --examine "$loop" >/dev/null 2>&1; then
    fail "超级块应写入分区而非整盘: $loop"
  fi
done
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
log "通过: 跨物理磁盘 GPT 分区 RAID、1 MiB 对齐、0xFD00 与分区超级块"

"$NATIVE_BIN" --stop "$ARRAY"
assert_assemble_rejects_test partition-assemble-test --assemble "$ARRAY" --run --test "${partition_devices[@]}"
assert_array_not_active md127 "分区 assemble --test 被拒后不应激活阵列"
"$NATIVE_BIN" --assemble "$ARRAY" --run "${partition_devices[@]}"
wait_array "$ARRAY"
dd if="$ARRAY" of="$tmp/partition-explicit-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/partition-explicit-read"
"$NATIVE_BIN" --stop "$ARRAY"
# scan 装配会扫描环境中所有带超级块的设备：早前场景成员也写过 hostname:127
# 名字，会与分区阵列竞争同一设备名。先清零本测试 loop 的历史超级块，
# 让分区阵列通过 UUID 定位而非依赖设备名分配。
for device in "${loops[@]}"; do
  "$NATIVE_BIN" --zero-superblock --force "$device" >/dev/null 2>&1
 done
"$NATIVE_BIN" --assemble --scan
scan_array=""
# /proc/mdstat 设备名行格式为 "md127 : active ..."，冒号与名字之间有空格，
# 按空白分割后 $1 即设备名（不含冒号），不能再用 substr 砍掉最后一个字符。
for array in $(awk '/^md[0-9]+[[:space:]]*:/ {print $1}' /proc/mdstat); do
  detail_uuid="$(LC_ALL=C "$NATIVE_BIN" --detail "/dev/$array" 2>/dev/null | awk -F': ' '/^[[:space:]]+UUID :/ {print $2}')"
  if [[ "$detail_uuid" == "$array_uuid" ]]; then scan_array="$array"; break; fi
done
[[ -n "$scan_array" ]] || fail "scan 装配未能还原分区阵列"
wait_array "/dev/$scan_array"
dd if="/dev/$scan_array" of="$tmp/partition-scan-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/partition-scan-read"
# 收尾：停掉 scan 装配出的全部阵列，避免残留设备名影响后续场景
for array in $(awk '/^md[0-9]+[[:space:]]*:/ {print $1}' /proc/mdstat); do
  "$NATIVE_BIN" --stop "/dev/$array" >/dev/null 2>&1 || true
done
log "通过: 分区路径显式装配、干跑与 scan 装配后数据校验"

# scan 收尾后 md127 可能已被内核彻底回收（dm 成员的 clear 槽位保留时间不定），
# 仅当槽位仍存在时才需要再次下发 stop。节点已被 udev 删掉时按 cleanup 的做法先补
# 节点：缺节点的 --stop 会撞上游同文案的 “error opening ...: No such file or
# directory” rc=1（VM g117/g118 两侧逐字实测），set -e 下会把整轮误抬走。
if [[ -e "/sys/block/md127" ]]; then
  [[ -e "$ARRAY" ]] || mknod "$ARRAY" b 9 127
  stop_until_gone "$ARRAY"
fi
"$NATIVE_BIN" --create "$ARRAY" --level raid5 --raid-devices 3 --metadata 1.2 --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
wait_array "$ARRAY"
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/raid5-detail"
grep -q 'Layout : left-symmetric' "$tmp/raid5-detail"
# 上游两处都是 `Chunk Size : %dK`（Detail.c:573、super1.c:536），不是 “512 KiB”。
grep -q 'Chunk Size : 512K' "$tmp/raid5-detail"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[0]}" >"$tmp/raid5-examine"
grep -q 'Layout : left-symmetric' "$tmp/raid5-examine"
grep -q 'Chunk Size : 512K' "$tmp/raid5-examine"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
# 旧断言“不带 --backup-file 的级别迁移必须失败”来自候选早期的检查点模型，不是上游行为：
# Grow.c:3346-3357 在没有 backup-file 时先走 set_new_data_offset()，只要成员盘前面够放
# min_offset_change 就把 data_offset 前移、由内核 new_offset 路径重塑（case 0 分支连
# Grow.c:3423 的 “Need to backup …” 都不打）。VM g120 A/B 两侧真值：无 backup 与带
# backup 的 stdout 逐字相同、都 rc=0。现场先留着 RAID5，迁移交给下面的 RAIDMAN_BIN 段。
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/before-migration-detail"
grep -q 'Raid Level : raid5' "$tmp/before-migration-detail"
log "通过: 迁移前现场仍是 RAID5"

migrate_snapshot="$tmp/reshape-backup.snapshot"
migrate_checkpoint="$tmp/reshape-backup.raidman-checkpoint.json"
rm -f "$migrate_snapshot"
(
  # 主备份文件是上游 md_backup_data 格式，JSON 检查点写入 .raidman-checkpoint.json 边车文件
  for _ in $(seq 1 20000); do
    if [[ -s "$migrate_checkpoint" ]] && grep -q RAIDMAN-RESHAPE-CHECKPOINT "$migrate_checkpoint" 2>/dev/null; then
      ln "$migrate_checkpoint" "$migrate_snapshot" 2>/dev/null && exit 0
      cp -p "$migrate_checkpoint" "$migrate_snapshot" 2>/dev/null && exit 0
    fi
    sleep 0.005
  done
  exit 1
) &
snapshot_job=$!
"$RAIDMAN_BIN" --json migrate --array "$ARRAY" --target-level raid6 --add-disk "${loops[5]}" --backup-file "$tmp/reshape-backup" --execute >"$tmp/migration.out"
wait "$snapshot_job" || true
[[ -e "$migrate_snapshot" ]] || fail "迁移期间未能捕获检查点快照"
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/migrated-detail"
grep -q 'Raid Level : raid6' "$tmp/migrated-detail"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "RAID5 → RAID6 完成后阵列仍降级"
migrated_uuid="$(awk -F': ' '/^[[:space:]]+UUID :/ {print $2}' "$tmp/migrated-detail")"
[[ -n "$migrated_uuid" ]] || fail "无法读取迁移后阵列 UUID"
for device in "${loops[0]}" "${loops[1]}" "${loops[2]}" "${loops[5]}"; do
  member_uuid="$(LC_ALL=C "$NATIVE_BIN" --examine "$device" | awk -F': ' '/Array UUID :/ {print $2}')"
  [[ "$member_uuid" == "$migrated_uuid" ]] || fail "迁移后 $device 的 UUID 不一致"
done
python3 - "$migrate_snapshot" "$migrated_uuid" <<'PY'
import json
import os
import stat
import sys

path, array_uuid = sys.argv[1:]
with open(path, encoding='utf-8') as stream:
    checkpoint = json.load(stream)
assert checkpoint['magic'] == 'RAIDMAN-RESHAPE-CHECKPOINT', checkpoint
assert checkpoint['version'] == 1, checkpoint
assert checkpoint['kind'] == 'pre-reshape-metadata', checkpoint
assert checkpoint['data_backup'] is False, checkpoint
assert checkpoint['level'] == 5, checkpoint
assert checkpoint['raid_disks'] == 3, checkpoint
assert checkpoint['chunk_size_sectors'] == 1024, checkpoint
assert len(checkpoint['members']) == 3, checkpoint
assert stat.S_IMODE(os.stat(path).st_mode) == 0o600, oct(os.stat(path).st_mode)
expected_uuid = bytes.fromhex(array_uuid.replace(':', ''))
for member in checkpoint['members']:
    raw = bytes.fromhex(member['superblock_hex'])
    assert len(raw) == 4096, member['device']
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, member['device']
    assert int.from_bytes(raw[4:8], 'little') == 1, member['device']
    assert raw[16:32] == expected_uuid, member['device']
    max_dev = int.from_bytes(raw[220:224], 'little')
    length = 256 + max_dev * 2
    total = 0
    for offset in range(0, length - 3, 4):
        word = 0 if offset == 216 else int.from_bytes(raw[offset:offset + 4], 'little')
        total += word
    if (length - 4) % 4 == 2:
        total += int.from_bytes(raw[length - 2:length], 'little')
    checksum = ((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF
    assert checksum == int.from_bytes(raw[216:220], 'little'), member['device']
PY
for _ in $(seq 1 100); do
  [[ ! -e "$tmp/reshape-backup" ]] && break
  sleep 0.05
done
[[ ! -e "$tmp/reshape-backup" ]] || fail "reshape 成功后应删除数据备份文件（对齐上游 mdadm unlink）"
[[ -e "$migrate_checkpoint" ]] || fail "reshape 成功后应保留 pre-reshape 元数据检查点边车文件"
dd if="$ARRAY" of="$tmp/migrated-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/migrated-read"
log "通过: RAID5 → RAID6 在线迁移、检查点、UUID 与数据校验"

reset_test_array() {
  local array_name device
  # scan 装配可能占用任意空闲 md 设备名（md126/254/255/249…），动态清扫
  for array_name in $(awk '/^md[0-9]+[[:space:]]*:/ {print $1}' /proc/mdstat); do
    if [[ -e "/sys/block/$array_name" ]]; then
      "$NATIVE_BIN" --stop "/dev/$array_name"
    fi
  done
  for device in "${partition_devices[@]}"; do
    "$NATIVE_BIN" --zero-superblock --force "$device" >/dev/null
  done
  for loop in "${mapped_loops[@]}"; do
    # 拆映射是“尽力而为”：阵列刚 stop 时 dm 可能还被 udev 短暂持有，`kpartx -d` 就会退非 0
    # （int15 正是被 `set -e` 在这里抬走的）。真拆不掉有下面那个等节点消失的循环兼fail。
    kpartx -d "$loop" >/dev/null 2>&1 || true
  done
  mapped_loops=()
  for device in "${partition_devices[@]}"; do
    for _ in $(seq 1 30); do
      [[ ! -e "$device" ]] && break
      sleep 1
    done
    [[ ! -e "$device" ]] || fail "分区映射仍占用设备: $device"
  done
  partition_devices=()
  for device in "${loops[@]}"; do
    "$NATIVE_BIN" --zero-superblock --force "$device" >/dev/null
  done
}

array_size_bytes() {
  local sectors
  sectors="$(cat /sys/block/md127/size)"
  printf '%s\n' "$((sectors * 512))"
}

verify_checkpoint() {
  local path="$1" expected_level="$2" expected_disks="$3" array_uuid="$4"
  python3 - "$path" "$expected_level" "$expected_disks" "$array_uuid" <<'PY'
import json
import os
import stat
import sys

path, expected_level, expected_disks, array_uuid = sys.argv[1:]
expected_level = int(expected_level)
expected_disks = int(expected_disks)
with open(path, encoding='utf-8') as stream:
    checkpoint = json.load(stream)
assert checkpoint['magic'] == 'RAIDMAN-RESHAPE-CHECKPOINT', checkpoint
assert checkpoint['version'] == 1, checkpoint
assert checkpoint['kind'] == 'pre-reshape-metadata', checkpoint
assert checkpoint['data_backup'] is False, checkpoint
assert checkpoint['level'] == expected_level, checkpoint
assert checkpoint['raid_disks'] == expected_disks, checkpoint
assert len(checkpoint['members']) == expected_disks, checkpoint
assert stat.S_IMODE(os.stat(path).st_mode) == 0o600, oct(os.stat(path).st_mode)
expected_uuid = bytes.fromhex(array_uuid.replace(':', ''))
assert bytes.fromhex(checkpoint['array_uuid'].replace(':', '')) == expected_uuid, checkpoint
for member in checkpoint['members']:
    raw = bytes.fromhex(member['superblock_hex'])
    assert len(raw) == 4096, member['device']
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, member['device']
    assert int.from_bytes(raw[4:8], 'little') == 1, member['device']
    assert raw[16:32] == expected_uuid, member['device']
    assert int.from_bytes(raw[72:76], 'little') == expected_level, member['device']
    assert int.from_bytes(raw[92:96], 'little') == expected_disks, member['device']
    max_dev = int.from_bytes(raw[220:224], 'little')
    length = 256 + max_dev * 2
    total = 0
    for offset in range(0, length - 3, 4):
        word = 0 if offset == 216 else int.from_bytes(raw[offset:offset + 4], 'little')
        total += word
    if (length - 4) % 4 == 2:
        total += int.from_bytes(raw[length - 2:length], 'little')
    checksum = ((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF
    assert checksum == int.from_bytes(raw[216:220], 'little'), member['device']
PY
}

verify_healthy_array() {
  local label="$1" expected_level="$2" expected_disks="$3"
  local checkpoint_level="$4" checkpoint_disks="$5" checkpoint="$6"
  shift 6
  local detail="$tmp/$label-detail" array_uuid device member_uuid
  local snapshot="$tmp/$label-checkpoint.snapshot"
  local sidecar="$checkpoint.raidman-checkpoint.json"
  rm -f "$snapshot"
  # 主备份文件是上游 md_backup_data 格式，JSON 检查点写入 .raidman-checkpoint.json 边车文件
  for _ in $(seq 1 2000); do
    if [[ -s "$sidecar" ]] && grep -q RAIDMAN-RESHAPE-CHECKPOINT "$sidecar" 2>/dev/null; then
      ln "$sidecar" "$snapshot" 2>/dev/null || cp -p "$sidecar" "$snapshot"
      break
    fi
    sleep 0.005
  done
  [[ -e "$snapshot" ]] || fail "$label 未能捕获完整检查点快照"
  wait_array "$ARRAY"
  LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$detail"
  grep -q "Raid Level : $expected_level" "$detail"
  [[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "$label 完成后阵列仍降级"
  [[ "$(cat /sys/block/md127/md/raid_disks)" == "$expected_disks" ]] || fail "$label 的 raid_disks 不符合预期"
  array_uuid="$(awk -F': ' '/^[[:space:]]+UUID :/ {print $2}' "$detail")"
  [[ -n "$array_uuid" ]] || fail "$label 无法读取阵列 UUID"
  for device in "$@"; do
    member_uuid="$(LC_ALL=C "$NATIVE_BIN" --examine "$device" | awk -F': ' '/Array UUID :/ {print $2}')"
    [[ "$member_uuid" == "$array_uuid" ]] || fail "$label 后 $device 的 UUID 不一致"
  done
  verify_checkpoint "$snapshot" "$checkpoint_level" "$checkpoint_disks" "$array_uuid"
  for _ in $(seq 1 100); do
    [[ ! -e "$checkpoint" ]] && break
    sleep 0.05
  done
  [[ ! -e "$checkpoint" ]] || fail "$label reshape 成功后应删除数据备份文件（对齐上游 mdadm unlink）"
  [[ -e "$sidecar" ]] || fail "$label reshape 成功后应保留 pre-reshape 元数据检查点边车文件"
  "$NATIVE_BIN" --action=check "$ARRAY"
  wait_array "$ARRAY"
  if [[ -r /sys/block/md127/md/mismatch_cnt ]]; then
    [[ "$(cat /sys/block/md127/md/mismatch_cnt)" == "0" ]] || fail "$label 一致性检查发现数据不匹配"
  fi
  dd if="$ARRAY" of="$tmp/$label-read" bs=1M count=1 status=none
  cmp "$tmp/pattern" "$tmp/$label-read"
  log "通过: $label 健康状态、检查点、UUID、一致性与数据校验"
}

verify_capacity_growth() {
  local label="$1" old_bytes="$2" new_bytes old_mib
  new_bytes="$(array_size_bytes)"
  [[ "$new_bytes" -gt "$old_bytes" ]] || fail "$label 完成后容量没有增长: $old_bytes -> $new_bytes"
  old_mib=$((old_bytes / 1048576))
  [[ "$new_bytes" -ge $(((old_mib + 1) * 1048576)) ]] || fail "$label 增长幅度不足以验证旧容量之外的写入"
  dd if="$tmp/pattern-tail" of="$ARRAY" bs=1M seek="$old_mib" count=1 conv=fsync status=none
  dd if="$ARRAY" of="$tmp/$label-tail-read" bs=1M skip="$old_mib" count=1 status=none
  cmp "$tmp/pattern-tail" "$tmp/$label-tail-read"
  log "通过: $label 容量增长 $old_bytes -> $new_bytes bytes，扩容尾区域数据校验"
}

verify_same_level_shape_rejected() {
  local level="$1" old_disks="$2" target_disks=$((old_disks + 1))
  local checkpoint="$tmp/$level-shape-rejected-checkpoint" output="$tmp/$level-shape-rejected.out"
  local before_size
  before_size="$(cat /sys/block/md127/md/component_size)"
  set +e
  "$NATIVE_BIN" --grow "$ARRAY" --level "$level" --raid-devices "$target_disks" --add "${loops[$old_disks]}" --backup-file "$checkpoint" >"$output" 2>&1
  local status=$?
  set -e
  [[ "$status" != "0" ]] || fail "$level 同级别在线增加设备应被拒绝"
  grep -q "不支持在线塑造 $level" "$output"
  [[ ! -e "$checkpoint" ]] || fail "$level 拒绝测试不应创建备份文件"
  [[ ! -e "$checkpoint.raidman-checkpoint.json" ]] || fail "$level 拒绝测试不应创建检查点"
  [[ "$(cat /sys/block/md127/md/raid_disks)" == "$old_disks" ]] || fail "$level 拒绝测试改变了成员数"
  [[ "$(cat /sys/block/md127/md/component_size)" == "$before_size" ]] || fail "$level 拒绝测试改变了组件容量"
  if "$NATIVE_BIN" --examine "${loops[$old_disks]}" >/dev/null 2>&1; then
    fail "$level 拒绝测试不应写入新增成员超级块"
  fi
  log "通过: $level 同级别在线扩容明确拒绝且无副作用"
}

verify_size_max() {
  local level="$1" disks="$2" assume_clean="${3:-0}"
  local label="$level-size-max" before_size after_size component_size device
  reset_test_array
  "$NATIVE_BIN" --create "$ARRAY" --level "$level" --raid-devices "$disks" --metadata 1.2 --size 64M --run "${loops[@]:0:$disks}"
  wait_array "$ARRAY"
  dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
  before_size="$(array_size_bytes)"
  # 上游 GROW 分支没有 --test（mdadm.c:873/952/1035 只给 MONITOR/MANAGE/MISC），
  # “扩容干跑”在上游根本不成立：解析期就退 2，阵列也不会被动过（VM g107 两侧同文案）。
  set +e
  "$NATIVE_BIN" --grow "$ARRAY" --size=max --test >"$tmp/$label-test-rejected.out" 2>&1
  size_test_status=$?
  set -e
  [[ "$size_test_status" == "2" ]] \
    || { cat "$tmp/$label-test-rejected.out" >&2; fail "$level --grow --size=max --test 应在解析期被拒"; }
  grep -q ':option --test not valid in grow mode' "$tmp/$label-test-rejected.out"
  [[ "$(array_size_bytes)" == "$before_size" ]] || fail "$level --grow --test 被拒仍改变了阵列容量"
  local args=("--grow" "$ARRAY" "--size=max")
  if [[ "$assume_clean" == "1" ]]; then
    args+=("--assume-clean")
  fi
  "$NATIVE_BIN" "${args[@]}"
  wait_array "$ARRAY"
  after_size="$(array_size_bytes)"
  [[ "$after_size" -gt "$before_size" ]] || fail "$level --size=max 未增长容量: $before_size -> $after_size"
  component_size="$(cat /sys/block/md127/md/component_size)"
  [[ "$component_size" -gt 65536 ]] || fail "$level --size=max 未扩展组件容量"
  for device in "${loops[@]:0:$disks}"; do
    "$NATIVE_BIN" --examine "$device" >"$tmp/$label-examine"
    grep -q 'Array UUID :' "$tmp/$label-examine"
  done
  "$NATIVE_BIN" --action=check "$ARRAY"
  wait_array "$ARRAY"
  dd if="$ARRAY" of="$tmp/$label-read" bs=1M count=1 conv=fsync status=none
  cmp "$tmp/pattern" "$tmp/$label-read"
  verify_capacity_growth "$label" "$before_size"
}

verify_raid0_takeover_rejected() {
  local target="$1" checkpoint="$tmp/raid0-to-$1-checkpoint"
  local output="$tmp/raid0-to-$1-rejected.out" plan="$tmp/raid0-to-$1-plan.json"
  if "$NATIVE_BIN" --examine "${loops[3]}" >/dev/null 2>&1; then
    fail "RAID0 拒绝测试前新增成员已存在超级块"
  fi
  "$RAIDMAN_BIN" --json migrate --array "$ARRAY" --target-level "$target" --add-disk "${loops[3]}" --backup-file "$checkpoint" >"$plan"
  python3 - "$plan" <<'PY'
import json
import sys
with open(sys.argv[1], encoding='utf-8') as stream:
    plan = json.load(stream)
assert plan['feasible'] is False, plan
assert plan['commands'] == [], plan
assert '不支持' in plan['reason'], plan
PY
  set +e
  "$NATIVE_BIN" --grow "$ARRAY" --level "$target" --raid-devices 4 --add "${loops[3]}" --backup-file "$checkpoint" >"$output" 2>&1
  local status=$?
  set -e
  [[ "$status" != "0" ]] || fail "RAID0 → $target 应被拒绝"
  grep -q '不支持在线塑造 raid0' "$output"
  [[ ! -e "$checkpoint" ]] || fail "RAID0 拒绝测试不应创建备份文件"
  [[ ! -e "$checkpoint.raidman-checkpoint.json" ]] || fail "RAID0 拒绝测试不应创建检查点"
  LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/raid0-rejected-detail"
  grep -q 'Raid Level : raid0' "$tmp/raid0-rejected-detail"
  [[ "$(cat /sys/block/md127/md/raid_disks)" == "3" ]] || fail "RAID0 拒绝测试后成员数改变"
  grep -q 'State : clean' "$tmp/raid0-rejected-detail"
  if [[ -r /sys/block/md127/md/degraded ]]; then
    [[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "RAID0 拒绝测试后阵列降级"
  fi
  dd if="$ARRAY" of="$tmp/raid0-rejected-read" bs=1M count=1 status=none
  cmp "$tmp/pattern" "$tmp/raid0-rejected-read"
  if "$NATIVE_BIN" --examine "${loops[3]}" >/dev/null 2>&1; then
    fail "RAID0 拒绝测试不应写入新增成员超级块"
  fi
  log "通过: RAID0 → $target 内核 personality 不支持 diskops，原生后端无副作用拒绝"
}

dd if=/dev/urandom of="$tmp/pattern-tail" bs=1M count=1 status=none
log "开始验证尚未覆盖的 RAID 级别迁移与同级别扩容路径"

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid6 --raid-devices 4 --metadata 1.2 --run "${loops[@]:0:4}"
wait_array "$ARRAY"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
old_size="$(array_size_bytes)"
set +e
"$NATIVE_BIN" --grow "$ARRAY" --level raid5 --raid-devices 3 --backup-file "$tmp/raid6-to-raid5-checkpoint" >"$tmp/raid6-to-raid5-rejected.out" 2>&1
raid6_to_raid5_status=$?
set -e
[[ "$raid6_to_raid5_status" != "0" ]] || fail "RAID6 → RAID5 缩成 3 个成员应被拒绝"
grep -q '不能减少 raid-devices' "$tmp/raid6-to-raid5-rejected.out"
[[ ! -e "$tmp/raid6-to-raid5-checkpoint" ]] || fail "RAID6 → RAID5 拒绝测试不应创建备份文件"
[[ ! -e "$tmp/raid6-to-raid5-checkpoint.raidman-checkpoint.json" ]] || fail "RAID6 → RAID5 拒绝测试不应创建检查点"
[[ "$(cat /sys/block/md127/md/level)" == "raid6" ]] || fail "RAID6 → RAID5 拒绝测试改变了级别"
[[ "$(cat /sys/block/md127/md/raid_disks)" == "4" ]] || fail "RAID6 → RAID5 拒绝测试改变了成员数"
dd if="$ARRAY" of="$tmp/raid6-to-raid5-rejected-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/raid6-to-raid5-rejected-read"
log "通过: RAID6 → RAID5 缩容组合在写入前明确拒绝且无副作用"

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid0 --raid-devices 3 --metadata 1.2 --run "${loops[@]:0:3}"
wait_array "$ARRAY"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
verify_raid0_takeover_rejected raid4

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid0 --raid-devices 3 --metadata 1.2 --run "${loops[@]:0:3}"
wait_array "$ARRAY"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
verify_raid0_takeover_rejected raid5

# 上游 mdadm.c:407-427 的 -W/--write-mostly 与 -F/--failfast 只被 MANAGE/BUILD/CREATE 的
# case 命中，GROW 分支没有 → 落到 mdadm.c:1185 的 “:option --%s not valid in grow mode”
# 退 2（VM g104 两侧实测同文案）。grow 加盘的成员标志只能在装配后用 --manage 设置。
set +e
"$NATIVE_BIN" --grow "$ARRAY" --raid-devices 4 --add --write-mostly "${loops[3]}" >"$tmp/grow-wm-rejected.out" 2>&1
grow_wm_status=$?
set -e
[[ "$grow_wm_status" == "2" ]] || { cat "$tmp/grow-wm-rejected.out" >&2; fail "--grow --write-mostly 应在解析期被拒"; }
grep -q ':option --write-mostly not valid in grow mode' "$tmp/grow-wm-rejected.out"
set +e
"$NATIVE_BIN" --grow "$ARRAY" --raid-devices 4 --add --failfast "${loops[3]}" >"$tmp/grow-ff-rejected.out" 2>&1
grow_ff_status=$?
set -e
[[ "$grow_ff_status" == "2" ]] || { cat "$tmp/grow-ff-rejected.out" >&2; fail "--grow --failfast 应在解析期被拒"; }
grep -q ':option --failfast not valid in grow mode' "$tmp/grow-ff-rejected.out"

for level in raid4 raid5 raid6; do
  case "$level" in
    raid4) old_disks=3; level_number=4 ;;
    raid5) old_disks=3; level_number=5 ;;
    raid6) old_disks=4; level_number=6 ;;
  esac
  target_disks=$((old_disks + 1))
  label="$level-same-level-grow"
  checkpoint="$tmp/$label-checkpoint"
  reset_test_array
  "$NATIVE_BIN" --create "$ARRAY" --level "$level" --raid-devices "$old_disks" --metadata 1.2 --run "${loops[@]:0:$old_disks}"
  wait_array "$ARRAY"
  dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
  old_size="$(array_size_bytes)"
  # 同上：GROW 没有 --test，这里断言的是解析期拒接且不留备份/检查点副作用。
  set +e
  "$NATIVE_BIN" --grow "$ARRAY" --level "$level" --raid-devices "$target_disks" --add "${loops[$old_disks]}" --backup-file "$checkpoint" --test >"$tmp/$label-test-rejected.out" 2>&1
  grow_test_status=$?
  set -e
  [[ "$grow_test_status" == "2" ]] \
    || { cat "$tmp/$label-test-rejected.out" >&2; fail "$level grow --test 应在解析期被拒"; }
  grep -q ':option --test not valid in grow mode' "$tmp/$label-test-rejected.out"
  [[ ! -e "$checkpoint" ]] || fail "$level grow --test 被拒仍创建了备份文件"
  [[ ! -e "$checkpoint.raidman-checkpoint.json" ]] || fail "$level grow --test 被拒仍创建了检查点"
  [[ "$(cat /sys/block/md127/md/raid_disks)" == "$old_disks" ]] || fail "$level grow --test 被拒仍改变了成员数"
  "$NATIVE_BIN" --grow "$ARRAY" --level "$level" --raid-devices "$target_disks" --add "${loops[$old_disks]}" --backup-file "$checkpoint"
  verify_healthy_array "$label" "$level" "$target_disks" "$level_number" "$old_disks" "$checkpoint" "${loops[@]:0:$target_disks}"
  verify_capacity_growth "$label" "$old_size"
done

for level in raid0 raid1; do
  case "$level" in
    raid0) old_disks=3 ;;
    raid1) old_disks=2 ;;
  esac
  reset_test_array
  "$NATIVE_BIN" --create "$ARRAY" --level "$level" --raid-devices "$old_disks" --metadata 1.2 --run "${loops[@]:0:$old_disks}"
  wait_array "$ARRAY"
  dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
  verify_same_level_shape_rejected "$level" "$old_disks"
done

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid0 --raid-devices 2 --metadata 1.2 --run "${loops[@]:0:2}"
wait_array "$ARRAY"
set +e
"$NATIVE_BIN" --grow "$ARRAY" --size=max >"$tmp/raid0-size-rejected.out" 2>&1
raid0_size_status=$?
set -e
[[ "$raid0_size_status" != "0" ]] || fail "RAID0 --size=max 应明确拒绝"
grep -q 'raid0 不支持在线调整组件容量' "$tmp/raid0-size-rejected.out"
log "通过: RAID0 --size=max 明确拒绝且无副作用"

verify_size_max raid1 2 0
verify_size_max raid4 3 0
verify_size_max raid5 3 0
verify_size_max raid6 4 0
verify_size_max raid10 4 1

log "开始验证 assemble scan/force/test"
reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[0]}" "${loops[1]}"
wait_array "$ARRAY"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
"$NATIVE_BIN" --stop "$ARRAY"
assert_assemble_rejects_test assemble-test --assemble /dev/md125 --run --test "${loops[0]}" "${loops[1]}"
[[ ! -e /sys/block/md125 ]] || fail "assemble --test 被拒后不应激活目标阵列"
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[0]}" "${loops[1]}"
set +e
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[0]}" "${loops[1]}" >"$tmp/assemble-active.out" 2>&1
assemble_active_status=$?
set -e
# 两台成员盘都已绑在活动阵列上，上游在探盘阶段就逐台 “is busy - skipping”（Assemble.c:478），
# 一台都不剩 → 退 2（VM g110 a / g112 F2 两侧逐字一致）。
[[ "$assemble_active_status" == "2" ]] || { cat "$tmp/assemble-active.out" >&2; fail "重复装配活动阵列应退 2"; }
grep -q ' is busy - skipping$' "$tmp/assemble-active.out"
"$NATIVE_BIN" --stop "$ARRAY"
log "通过: assemble --test 解析期拒接、显式装配与已活动阵列拒绝"

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[0]}" "${loops[1]}"
"$NATIVE_BIN" --create /dev/md126 --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[2]}" "${loops[3]}"
wait_array "$ARRAY"
wait_array /dev/md126
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
dd if="$tmp/pattern-tail" of=/dev/md126 bs=1M count=1 conv=fsync status=none
# 按 UUID 定位 scan 装配出来的槽位，而不是假设它一定落回 /dev/md127 与 /dev/md126：
# 同名 ident 冲突时的槽位归属由枚举次序决定（VM g125 P2/P3 两侧一致），只有 UUID 能证明
# “scan 还原的就是本段这两台、数据也没串台”。
array1_uuid="$(LC_ALL=C "$NATIVE_BIN" --examine "${loops[0]}" | awk -F': ' '/Array UUID :/ {print $2}')"
array2_uuid="$(LC_ALL=C "$NATIVE_BIN" --examine "${loops[2]}" | awk -F': ' '/Array UUID :/ {print $2}')"
"$NATIVE_BIN" --stop "$ARRAY"
"$NATIVE_BIN" --stop /dev/md126
assert_assemble_rejects_test assemble-scan-test --assemble --scan --test
[[ ! -e /sys/block/md127 && ! -e /sys/block/md126 ]] || fail "assemble --scan --test 被拒后不应激活阵列"
"$NATIVE_BIN" --assemble --scan
scan_array1=""
scan_array2=""
for array_name in $(awk '/^md[0-9]+[[:space:]]*:/ {print $1}' /proc/mdstat); do
  [[ -e "/dev/$array_name" ]] || mknod "/dev/$array_name" b 9 "${array_name#md}"
  detail_uuid="$(LC_ALL=C "$NATIVE_BIN" --detail "/dev/$array_name" 2>/dev/null | awk -F': ' '/^[[:space:]]+UUID :/ {print $2}')"
  [[ "$detail_uuid" == "$array1_uuid" ]] || [[ "$detail_uuid" == "$array2_uuid" ]] ||
    fail "scan 装配出非本段阵列: /dev/$array_name uuid=$detail_uuid"
  if [[ "$detail_uuid" == "$array1_uuid" ]]; then scan_array1="$array_name"; else scan_array2="$array_name"; fi
done
[[ -n "$scan_array1" && -n "$scan_array2" ]] ||
  fail "scan 未能还原本段两台阵列（array1=$scan_array1 array2=$scan_array2）"
wait_array "/dev/$scan_array1"
wait_array "/dev/$scan_array2"
dd if="/dev/$scan_array1" of="$tmp/scan-array-1-read" bs=1M count=1 status=none
dd if="/dev/$scan_array2" of="$tmp/scan-array-2-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/scan-array-1-read"
cmp "$tmp/pattern-tail" "$tmp/scan-array-2-read"
set +e
"$NATIVE_BIN" --assemble --scan >"$tmp/assemble-scan-active.out" 2>&1
assemble_scan_active_status=$?
set -e
# 两台阵列都已在 /proc/mdstat 里时，--scan 一个能装的成员都找不到，只剩
# “No arrays found in config file or automatically” 退 1（VM g112 F1 两侧逐字一致）。
[[ "$assemble_scan_active_status" == "1" ]] || { cat "$tmp/assemble-scan-active.out" >&2; fail "全部阵列已活动时 --assemble --scan 应退 1"; }
grep -q '^mdadm: No arrays found in config file or automatically$' "$tmp/assemble-scan-active.out"
"$NATIVE_BIN" --stop "/dev/$scan_array1"
"$NATIVE_BIN" --stop "/dev/$scan_array2"
log "通过: assemble --scan 干跑、多阵列装配、数据与重复扫描"

# 事件数容忍度：上游 Assemble.c:1655 的 event_margin=1 只允许落后一个事件，但绝不
# 因为“不是最新”就把盘丢掉；不够启动时在 ADD_NEW_DISK 之后才由 enough() 判。
# 候选原先在选盘阶段就把旧事件盘剔了 + 自造“可用成员不足”文案，与上游完全不同
# （VM g111 A1/B1/C1/C2 两侧真值）。
make_stale_array raid5 3 1
assert_assemble_rejects_test assemble-stale-test --assemble "$ARRAY" --run --test "${loops[@]:0:3}"
assert_array_not_active md127 "assemble --test 被拒后不应激活阵列"
# “has been started with …” 走的是 pr_err（Assemble.c:1213-1216），不是 pr_info：VM g126 两侧
# 实测 stdout 为空、整行在 stderr，只重定向 stdout 会把断言误抬走。
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[@]:0:3}" >"$tmp/assemble-margin.out" 2>&1
# 这行文案的 okcnt/rebuildcnt 取决于停阵时第三盘的 recovery_offset 跑完没有：先轮询 mdstat
# 再写样本的现场（VM g126 E1、g127 C1/C2）两侧都是 “2 drives (out of 3) and 1 rebuilding”，
# 本段 make_stale_array 的 --wait 节奏（g129 M1，两侧逐字 diff=0）则是 “3 drives”。两种形态
# 都由同一份上游代码给出，所以这里钉语义（三台全绑、数据完好），逐字文案交给 parity marg-*。
grep -Eq '^mdadm: /dev/md127 has been started with (3 drives|2 drives \(out of 3\)( and 1 rebuilding)?)\.$' \
  "$tmp/assemble-margin.out" \
  || { cat "$tmp/assemble-margin.out" >&2; fail "只差一个事件的三盘应按上游事件容忍度启动"; }
[[ "$(ls /sys/block/md127/md | grep -c '^dev-')" == "3" ]] \
  || fail "落后一个事件（event_margin=1）的成员不该被丢弃"
dd if="$ARRAY" of="$tmp/assemble-margin-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/assemble-margin-read"
wait_array "$ARRAY"
"$NATIVE_BIN" --stop "$ARRAY"
# 抬到差 5 个事件：超出容忍度的两块盘不算 okcnt（但仍会被 ADD_NEW_DISK 上去），
# 不带 --run 只报一句“assembled from 1 drive”，带 --run 则由内核拒收 RUN_ARRAY。
make_stale_array raid5 3 5
set +e
"$NATIVE_BIN" --assemble "$ARRAY" "${loops[@]:0:3}" >"$tmp/assemble-behind.out" 2>&1
assemble_behind_status=$?
set -e
[[ "$assemble_behind_status" == "1" ]] || { cat "$tmp/assemble-behind.out" >&2; fail "落后 5 个事件时普通装配应退 1"; }
grep -q '^mdadm: /dev/md127 assembled from 1 drive - not enough to start the array\.$' \
  "$tmp/assemble-behind.out" || { cat "$tmp/assemble-behind.out" >&2; fail "过期成员不应计入 okcnt"; }
assert_array_not_active md127 "普通装配失败不应激活阵列"
set +e
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[@]:0:3}" >"$tmp/assemble-behind-run.out" 2>&1
assemble_behind_run_status=$?
set -e
[[ "$assemble_behind_run_status" == "1" ]] || { cat "$tmp/assemble-behind-run.out" >&2; fail "--run 强行装配过期成员应退 1"; }
grep -q '^mdadm: failed to RUN_ARRAY /dev/md127: Input/output error$' "$tmp/assemble-behind-run.out" \
  || { cat "$tmp/assemble-behind-run.out" >&2; fail "过期成员的 RUN_ARRAY 失败文案与上游不一致"; }
grep -q '^mdadm: Not enough devices to start the array\.$' "$tmp/assemble-behind-run.out"
assert_array_not_active md127 "RUN_ARRAY 被内核拒绝后不应留下活动阵列"
# raid0 没有冗余：缺 1 盘时不 --run 只报“assembled from 2 drives - not enough”，
# --run 时内核 EINVAL 拒绝（VM g111 E1/E2）。
make_stale_array raid0 3 0
set +e
"$NATIVE_BIN" --assemble "$ARRAY" "${loops[@]:0:2}" >"$tmp/assemble-raid0-partial.out" 2>&1
assemble_raid0_status=$?
set -e
[[ "$assemble_raid0_status" == "1" ]] || { cat "$tmp/assemble-raid0-partial.out" >&2; fail "raid0 缺盘时应退 1"; }
grep -q '^mdadm: /dev/md127 assembled from 2 drives - not enough to start the array\.$' \
  "$tmp/assemble-raid0-partial.out"
assert_array_not_active md127 "raid0 缺盘不应启动阵列"
set +e
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[@]:0:2}" >"$tmp/assemble-raid0-run.out" 2>&1
assemble_raid0_run_status=$?
set -e
[[ "$assemble_raid0_run_status" == "1" ]] || { cat "$tmp/assemble-raid0-run.out" >&2; fail "raid0 --run 缺盘应退 1"; }
grep -q '^mdadm: failed to RUN_ARRAY /dev/md127: Invalid argument$' "$tmp/assemble-raid0-run.out"
grep -q '^mdadm: Not enough devices to start the array\.$' "$tmp/assemble-raid0-run.out"
assert_array_not_active md127 "raid0 RUN_ARRAY 被拒后不应留下活动阵列"
# 最后：--force 把“事件数落后的盘”抬到 most_recent（Assemble.c:893-985），但带
# MD_FEATURE_RECOVERY_OFFSET 的那台抬不得（Assemble.c:901）。抬几台同样取决于第三盘的
# recovery 有没有在停阵前跑完：VM g129 M4（本段节奏，两侧 diff=0）抬两块
# （loop20(1)+loop21(2)）→ started with 3 drives / degraded=0；g114 Q3（先等 mdstat 轮询）
# 只抬第二盘 → started with 2 drives (out of 3) / degraded=1。所以按 degraded 分流断言因果。
make_stale_array raid5 3 5
assert_assemble_rejects_test assemble-force-test --assemble "$ARRAY" --force --run --test "${loops[@]:0:3}"
[[ ! -e /sys/block/md127 ]] || fail "assemble --force --test 被拒后不应激活阵列"
"$NATIVE_BIN" --assemble "$ARRAY" --force --run "${loops[@]:0:3}" >"$tmp/assemble-force.out" 2>&1
grep -q "^mdadm: forcing event count in ${loops[1]}(1) from [0-9]* up to [0-9]*$" "$tmp/assemble-force.out" \
  || { cat "$tmp/assemble-force.out" >&2; fail "--force 应抬事件数最大的那块落伍盘"; }
if grep -q "^mdadm: forcing event count in ${loops[0]}(0) " "$tmp/assemble-force.out"; then
  cat "$tmp/assemble-force.out" >&2
  fail "--force 不该抬事件数最新的那块盘"
fi
grep -Eq '^mdadm: /dev/md127 has been started with (3 drives|2 drives \(out of 3\))\.$' "$tmp/assemble-force.out" \
  || { cat "$tmp/assemble-force.out" >&2; fail "--force 后应按上游 okcnt 启动"; }
[[ "$(sb_events "${loops[1]}")" == "$(sb_events "${loops[0]}")" ]] || fail "--force 应把新事件数写回成员超级块"
case "$(cat /sys/block/md127/md/degraded)" in
  0)
    [[ "$(grep -c '^mdadm: forcing event count in ' "$tmp/assemble-force.out")" == "2" ]] \
      || { cat "$tmp/assemble-force.out" >&2; fail "三台都算 okcnt 时应抬两块落伍盘"; }
    [[ "$(sb_events "${loops[2]}")" == "$(sb_events "${loops[0]}")" ]] \
      || fail "被抬的第三盘应把新事件数写回盘"
    ;;
  1)
    [[ "$(grep -c '^mdadm: forcing event count in ' "$tmp/assemble-force.out")" == "1" ]] \
      || { cat "$tmp/assemble-force.out" >&2; fail "带 RECOVERY_OFFSET 的第三盘不该被抬"; }
    [[ "$(sb_events "${loops[2]}")" != "$(sb_events "${loops[0]}")" ]] \
      || fail "不该抬走带 RECOVERY_OFFSET 的那块盘"
    ;;
  *)
    fail "--force 装配后 degraded 取值异常: $(cat /sys/block/md127/md/degraded)"
    ;;
esac
"$NATIVE_BIN" --action=check "$ARRAY"
wait_array "$ARRAY"
if [[ -r /sys/block/md127/md/mismatch_cnt ]]; then
  [[ "$(cat /sys/block/md127/md/mismatch_cnt)" == "0" ]] || fail "force 装配后一致性检查失败"
fi
dd if="$ARRAY" of="$tmp/assemble-forced-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/assemble-forced-read"
"$NATIVE_BIN" --stop "$ARRAY"
log "通过: 事件数容忍度、成员不足、raid0 缺盘与 --force 事件数抬升的上游语义"

# 不带 --backup-file 的 RAID5→RAID6（VM g120 A 两侧真值）：上游 rc=0、只有
# “level of … changed to raid6” + “added …” 两行，重塑由内核跑完。
make_stale_array raid5 3 0
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[@]:0:3}" >/dev/null
wait_array "$ARRAY"
"$NATIVE_BIN" --grow "$ARRAY" --level raid6 --raid-devices 4 --add "${loops[5]}" >"$tmp/grow-nobackup.out" 2>&1
grep -q '^mdadm: level of /dev/md127 changed to raid6$' "$tmp/grow-nobackup.out" \
  || { cat "$tmp/grow-nobackup.out" >&2; fail "不带 --backup-file 的 5→6 应照上游改级别"; }
grep -q "^mdadm: added ${loops[5]}$" "$tmp/grow-nobackup.out" \
  || { cat "$tmp/grow-nobackup.out" >&2; fail "不带 --backup-file 的 5→6 应加上新盘"; }
# raid5 3 盘与 raid6 4 盘的数据盘数都是 2，Grow.c:3414 的分支相等 → 不该有备份提示行。
if grep -q 'Need to backup' "$tmp/grow-nobackup.out"; then
  cat "$tmp/grow-nobackup.out" >&2
  fail "数据盘数未变时不应打 “Need to backup”"
fi
for _ in $(seq 1 600); do
  if [[ "$(cat /sys/block/md127/md/sync_action 2>/dev/null || echo none)" == "idle" ]]; then
    break
  fi
  sleep 0.2
done
wait_array "$ARRAY"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "5→6 迁移完成后不应降级"
dd if="$ARRAY" of="$tmp/grow-nobackup-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/grow-nobackup-read"
"$NATIVE_BIN" --stop "$ARRAY"
log "通过: 不带 --backup-file 的 RAID5→RAID6 迁移与数据完好"

log "真实 loop 设备集成测试全部通过"
