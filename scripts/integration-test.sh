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
    # 阵列可能刚刚 stop，内核可能短暂持有 loop，重试避免遗漏造成孤儿设备
    for _ in $(seq 1 30); do
      losetup -l -n "$loop" | grep -q . || break
      losetup -d "$loop" 2>/dev/null || true
      sleep 0.2
    done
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

"$NATIVE_BIN" --create --test "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[0]}" "${loops[1]}" >/dev/null
assert_array_not_active md127 "create --test 不应启动阵列"
if "$NATIVE_BIN" --examine "${loops[0]}" >/dev/null 2>&1; then
  fail "create --test 不应写入成员超级块"
fi

"$NATIVE_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run --writemostly "${loops[0]}" --failfast "${loops[1]}"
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
LC_ALL=C "$NATIVE_BIN" --examine --scan >"$tmp/examine-scan"
grep -q 'Array UUID :' "$tmp/examine-scan"
LC_ALL=C "$NATIVE_BIN" --detail --scan --export >"$tmp/detail-scan-export"
grep -q '^MD_LEVEL=raid1$' "$tmp/detail-scan-export"
set +e
"$NATIVE_BIN" --detail --test /dev/null >"$tmp/detail-test-error.out" 2>&1
detail_test_error_status=$?
set -e
[[ "$detail_test_error_status" == "4" ]] || fail "--detail --test 读取错误应返回 4"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "RAID1 创建后处于降级状态"
log "通过: 真实 RAID1 创建、detail 与 sysfs 状态"

set +e
"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[0]}" >"$tmp/remove-active.out" 2>&1
remove_active_status=$?
set -e
[[ "$remove_active_status" != "0" ]] || fail "直接移除活动成员应被拒绝"
grep -q 'hot remove failed for .*: Device or resource busy' "$tmp/remove-active.out"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "拒绝移除活动成员后阵列发生降级"

set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --add "${loops[3]}" "${loops[4]}" >"$tmp/manage-test-add.out" 2>&1
manage_test_add_status=$?
set -e
if [[ "$manage_test_add_status" != "0" ]]; then
  cat "$tmp/manage-test-add.out" >&2
  fail "manage --test 批量 add 应报告可变更"
fi
if "$NATIVE_BIN" --examine "${loops[3]}" >/dev/null 2>&1; then
  fail "manage --test 不应写入新增成员超级块"
fi
"$NATIVE_BIN" --manage "$ARRAY" --add --writemostly --failfast "${loops[3]}" --readwrite --failfast "${loops[4]}"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[3]}" >"$tmp/manage-flags-3"
grep -q 'Flags : write-mostly failfast' "$tmp/manage-flags-3"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[4]}" >"$tmp/manage-flags-4"
grep -q 'Flags : failfast' "$tmp/manage-flags-4"
if grep -q 'write-mostly' "$tmp/manage-flags-4"; then
  fail "--readwrite 未清除后续设备的 write-mostly"
fi
"$NATIVE_BIN" --manage "$ARRAY" --readwrite "${loops[3]}"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[3]}" >"$tmp/manage-flags-3-readwrite"
grep -q 'Flags : failfast' "$tmp/manage-flags-3-readwrite"
if grep -q 'write-mostly' "$tmp/manage-flags-3-readwrite"; then
  fail "成员 --readwrite 未清除 write-mostly"
fi
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --readwrite "${loops[3]}" >/dev/null 2>&1
manage_test_noop_status=$?
set -e
[[ "$manage_test_noop_status" == "0" ]] || fail "manage --test 无变更应返回 0"

set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --fail "${loops[1]}" --remove "${loops[1]}" >/dev/null 2>&1
manage_test_mixed_status=$?
set -e
[[ "$manage_test_mixed_status" == "0" ]] || fail "manage --test 应顺序模拟 fail/remove"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "manage --test 混合操作改变了阵列"
"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[3]}" "${loops[4]}"
log "通过: manage 批量 add/remove、成员标志、安全检查与 --test 干跑"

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
"$NATIVE_BIN" --manage "$ARRAY" --remove "${loops[2]}"
set +e
"$NATIVE_BIN" --manage --test "$ARRAY" --re-add "${loops[2]}" >"$tmp/readd-test.out" 2>&1
readd_test_status=$?
set -e
if [[ "$readd_test_status" != "0" ]]; then
  cat "$tmp/readd-test.out" >&2
  fail "已移除设备 re-add 干跑应返回 0"
fi
[[ "$(cat /sys/block/md127/md/degraded)" == "1" ]] || fail "re-add 干跑不应启动重建"
"$NATIVE_BIN" --manage "$ARRAY" --re-add "${loops[2]}"
wait_array "$ARRAY"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "已移除设备 re-add 后阵列仍降级"
dd if="$ARRAY" of="$tmp/readded-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/readded-read"
log "通过: 已移除设备按原槽位 re-add 并重建"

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
"$NATIVE_BIN" --assemble "$ARRAY" --run --test "${partition_devices[@]}" >/dev/null
assert_array_not_active md127 "分区 assemble --test 不应激活阵列"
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
# 仅当槽位仍存在时才需要再次下发 stop。
if [[ -e "/sys/block/md127" ]]; then
  "$NATIVE_BIN" --stop "$ARRAY"
fi
"$NATIVE_BIN" --create "$ARRAY" --level raid5 --raid-devices 3 --metadata 1.2 --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
wait_array "$ARRAY"
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/raid5-detail"
grep -q 'Layout : left-symmetric' "$tmp/raid5-detail"
grep -q 'Chunk Size : 512 KiB' "$tmp/raid5-detail"
LC_ALL=C "$NATIVE_BIN" --examine "${loops[0]}" >"$tmp/raid5-examine"
grep -q 'Layout : left-symmetric' "$tmp/raid5-examine"
grep -q 'Chunk Size : 512 KiB' "$tmp/raid5-examine"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
set +e
"$NATIVE_BIN" --grow "$ARRAY" --level raid6 --raid-devices 4 --add "${loops[5]}" >"$tmp/missing-backup.out" 2>&1
missing_backup_status=$?
set -e
[[ "$missing_backup_status" != "0" ]] || fail "缺少检查点时 grow 不应执行"
grep -q -- '--backup-file' "$tmp/missing-backup.out"
[[ ! -e "$tmp/reshape-backup" ]] || fail "失败请求不应创建备份文件"
[[ ! -e "$tmp/reshape-backup.raidman-checkpoint.json" ]] || fail "失败请求不应创建检查点"
LC_ALL=C "$NATIVE_BIN" --detail "$ARRAY" >"$tmp/before-migration-detail"
grep -q 'Raid Level : raid5' "$tmp/before-migration-detail"
log "通过: 级别迁移强制要求元数据检查点"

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
    kpartx -d "$loop" >/dev/null 2>&1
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
  local args=("--grow" "$ARRAY" "--size=max" "--test")
  "$NATIVE_BIN" "${args[@]}" >/dev/null
  [[ "$(array_size_bytes)" == "$before_size" ]] || fail "$level --size=max --test 改变了阵列容量"
  if [[ "$assume_clean" == "1" ]]; then
    args+=("--assume-clean")
  fi
  "$NATIVE_BIN" "${args[@]:0:3}" ${args[@]:4}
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

for level in raid4 raid5 raid6; do
  case "$level" in
    raid4) old_disks=3; level_number=4 ;;
    raid5) old_disks=3; level_number=5 ;;
    raid6) old_disks=4; level_number=6 ;;
  esac
  target_disks=$((old_disks + 1))
  label="$level-same-level-grow"
  checkpoint="$tmp/$label-checkpoint"
  grow_flags=()
  if [[ "$level" == "raid5" ]]; then
    grow_flags=(--writemostly --failfast)
  fi
  reset_test_array
  "$NATIVE_BIN" --create "$ARRAY" --level "$level" --raid-devices "$old_disks" --metadata 1.2 --run "${loops[@]:0:$old_disks}"
  wait_array "$ARRAY"
  dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
  old_size="$(array_size_bytes)"
  "$NATIVE_BIN" --grow "$ARRAY" --level "$level" --raid-devices "$target_disks" --add "${grow_flags[@]}" "${loops[$old_disks]}" --backup-file "$checkpoint" --test >/dev/null
  [[ ! -e "$checkpoint" ]] || fail "$level grow --test 不应创建备份文件"
  [[ ! -e "$checkpoint.raidman-checkpoint.json" ]] || fail "$level grow --test 不应创建检查点"
  [[ "$(cat /sys/block/md127/md/raid_disks)" == "$old_disks" ]] || fail "$level grow --test 不应改变成员数"
  "$NATIVE_BIN" --grow "$ARRAY" --level "$level" --raid-devices "$target_disks" --add "${grow_flags[@]}" "${loops[$old_disks]}" --backup-file "$checkpoint"
  verify_healthy_array "$label" "$level" "$target_disks" "$level_number" "$old_disks" "$checkpoint" "${loops[@]:0:$target_disks}"
  if [[ "$level" == "raid5" ]]; then
    LC_ALL=C "$NATIVE_BIN" --examine "${loops[$old_disks]}" >"$tmp/raid5-grow-flags"
    grep -q 'Flags : write-mostly failfast' "$tmp/raid5-grow-flags"
  fi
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
"$NATIVE_BIN" --assemble /dev/md125 --run --test "${loops[0]}" "${loops[1]}" >/dev/null
[[ ! -e /sys/block/md125 ]] || fail "assemble --test 不应激活目标阵列"
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[0]}" "${loops[1]}"
set +e
"$NATIVE_BIN" --assemble "$ARRAY" --run "${loops[0]}" "${loops[1]}" >"$tmp/assemble-active.out" 2>&1
assemble_active_status=$?
set -e
[[ "$assemble_active_status" != "0" ]] || fail "重复装配活动阵列应失败"
grep -q '已经处于活动状态' "$tmp/assemble-active.out"
"$NATIVE_BIN" --stop "$ARRAY"
log "通过: assemble --test 零副作用、显式装配与活动阵列拒绝"

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[0]}" "${loops[1]}"
"$NATIVE_BIN" --create /dev/md126 --level raid1 --raid-devices 2 --metadata 1.2 --run "${loops[2]}" "${loops[3]}"
wait_array "$ARRAY"
wait_array /dev/md126
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
dd if="$tmp/pattern-tail" of=/dev/md126 bs=1M count=1 conv=fsync status=none
"$NATIVE_BIN" --stop "$ARRAY"
"$NATIVE_BIN" --stop /dev/md126
"$NATIVE_BIN" --assemble --scan --test >/dev/null
[[ ! -e /sys/block/md127 && ! -e /sys/block/md126 ]] || fail "assemble --scan --test 不应激活阵列"
"$NATIVE_BIN" --assemble --scan
wait_array "$ARRAY"
wait_array /dev/md126
dd if="$ARRAY" of="$tmp/scan-array-1-read" bs=1M count=1 status=none
dd if=/dev/md126 of="$tmp/scan-array-2-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/scan-array-1-read"
cmp "$tmp/pattern-tail" "$tmp/scan-array-2-read"
"$NATIVE_BIN" --assemble --scan >"$tmp/assemble-scan-active.out" 2>&1
grep -q '2 个阵列已经处于活动状态' "$tmp/assemble-scan-active.out"
"$NATIVE_BIN" --stop "$ARRAY"
"$NATIVE_BIN" --stop /dev/md126
log "通过: assemble --scan 干跑、多阵列装配、数据与重复扫描"

reset_test_array
"$NATIVE_BIN" --create "$ARRAY" --level raid5 --raid-devices 3 --metadata 1.2 --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
wait_array "$ARRAY"
dd if="$tmp/pattern" of="$ARRAY" bs=1M count=1 conv=fsync status=none
"$NATIVE_BIN" --stop "$ARRAY"
python3 - "${loops[0]}" <<'PY'
import os
import sys

path = sys.argv[1]
offset = 8 * 512
with open(path, 'r+b', buffering=0) as stream:
    stream.seek(offset)
    superblock = bytearray(stream.read(4096))
    assert int.from_bytes(superblock[0:4], 'little') == 0xA92B4EFC
    events = int.from_bytes(superblock[200:208], 'little') + 1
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
set +e
"$NATIVE_BIN" --assemble "$ARRAY" --run --test "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$tmp/assemble-stale.out" 2>&1
assemble_stale_status=$?
set -e
[[ "$assemble_stale_status" != "0" ]] || fail "事件数不一致且成员不足时普通装配应失败"
grep -q '可用成员不足' "$tmp/assemble-stale.out"
[[ ! -e /sys/block/md127 ]] || fail "普通装配失败不应激活阵列"
"$NATIVE_BIN" --assemble "$ARRAY" --force --run --test "${loops[0]}" "${loops[1]}" "${loops[2]}" >/dev/null
[[ ! -e /sys/block/md127 ]] || fail "assemble --force --test 不应激活阵列"
"$NATIVE_BIN" --assemble "$ARRAY" --force --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
wait_array "$ARRAY"
[[ "$(cat /sys/block/md127/md/degraded)" == "0" ]] || fail "force 装配后阵列仍降级"
"$NATIVE_BIN" --action=check "$ARRAY"
wait_array "$ARRAY"
if [[ -r /sys/block/md127/md/mismatch_cnt ]]; then
  [[ "$(cat /sys/block/md127/md/mismatch_cnt)" == "0" ]] || fail "force 装配后一致性检查失败"
fi
dd if="$ARRAY" of="$tmp/assemble-forced-read" bs=1M count=1 status=none
cmp "$tmp/pattern" "$tmp/assemble-forced-read"
"$NATIVE_BIN" --stop "$ARRAY"
log "通过: assemble --force 处理事件数不一致、阵列一致性与数据校验"

log "真实 loop 设备集成测试全部通过"
