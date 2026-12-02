#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

need python3
need losetup
need truncate
need dd
need sgdisk
need kpartx
need wipefs
need dmsetup
need mdadm
MDADM_BIN="${MDADM_BIN:-$(command -v mdadm)}"
NATIVE_BIN="${RAIDMAN_NATIVE_BIN:-$ROOT/target/release/raidman-mdadm}"
README="${RAIDMAN_PARITY_README:-$ROOT/README.md}"
REPORT_DIR="${RAIDMAN_PARITY_REPORT:-$ROOT/vm-artifacts/mdadm-parity}"
[[ "$(id -u)" == "0" ]] || fail "mdadm parity 测试需要 root"
# The upstream inactive --query case intentionally aborts; do not leave core files.
ulimit -c 0
[[ -x "$NATIVE_BIN" ]] || fail "兼容二进制不可执行: $NATIVE_BIN"
[[ -f "$README" ]] || fail "找不到 README: $README"

ARRAY=/dev/md124
ARRAY2=/dev/md126
for name in md124 md126 md127 md254 md255; do
  if [[ -d "/sys/block/$name/md" ]]; then
    [[ "$(cat "/sys/block/$name/md/array_state" 2>/dev/null || true)" == "clear" ]] || \
      fail "/dev/$name 已被占用，拒绝测试"
    [[ -z "$(find "/sys/block/$name/md" -maxdepth 1 -name 'dev-*' -print -quit)" ]] || \
      fail "/dev/$name 仍有成员，拒绝测试"
    "$MDADM_BIN" --stop "/dev/$name" >/dev/null 2>&1 || true
  fi
done

rm -rf "$REPORT_DIR"
mkdir -p "$REPORT_DIR/ref" "$REPORT_DIR/candidate"
"$MDADM_BIN" --version >"$REPORT_DIR/upstream-version" 2>&1
"$NATIVE_BIN" --version >"$REPORT_DIR/candidate-version" 2>&1
tmp="$(mktemp -d)"
loops=()
mapped_loops=()

remove_mappings() {
  for loop in "${mapped_loops[@]}"; do
    kpartx -d "$loop" >/dev/null 2>&1 || true
    local base="${loop#/dev/}" mapping
    for mapping in $(dmsetup ls --noheadings -o name 2>/dev/null || true); do
      if [[ "$mapping" == "$base"p* ]]; then
        dmsetup remove "$mapping" >/dev/null 2>&1 || true
      fi
    done
  done
  mapped_loops=()
}

cleanup() {
  set +e
  for name in md124 md126 md127 md254 md255; do
    [[ ! -e "/sys/block/$name" ]] || "$MDADM_BIN" --stop "/dev/$name" >/dev/null 2>&1
  done
  remove_mappings
  for loop in "${loops[@]}"; do
    losetup "$loop" >/dev/null 2>&1 && losetup -d "$loop"
  done
  rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

log "创建 8 个 256 MiB loop 设备"
for index in 1 2 3 4 5 6 7 8; do
  image="$tmp/disk-$index.img"
  truncate -s 256M "$image"
  loop="$(losetup --find --show --partscan "$image")"
  loops+=("$loop")
done

# /run/mdadm/backup_file-<devnm> 是上游与候选共享的 reshape 备份登记软链，由后台
# monitor 异步删除；每组 grow 前先归零，否则两侧看到的先决条件不同（一侧 EEXIST）。
reset_backup_link() {
  rm -f /run/mdadm/backup_file-md124 /run/mdadm/backup_file-md126 2>/dev/null || true
}

reset_members() {
  for name in md124 md126 md127 md254 md255; do
    if [[ -e "/sys/block/$name" ]]; then
      "$MDADM_BIN" --stop "/dev/$name" >/dev/null 2>&1 || true
    fi
  done
  remove_mappings
  for loop in "${loops[@]}"; do
    wipefs -a -f "$loop" >/dev/null 2>&1 || true
    dd if=/dev/zero of="$loop" bs=512 count=16 conv=notrunc status=none
  done
}

wait_idle() {
  local array="$1" action
  sleep 0.2
  for _ in $(seq 1 600); do
    [[ -e "/sys/block/${array#*/dev/}/md/sync_action" ]] || return 0
    action="$(cat "/sys/block/${array#*/dev/}/md/sync_action")"
    case "$action" in
      idle|none) return 0 ;;
    esac
    sleep 0.2
  done
  fail "$array 同步未在 120 秒内完成"
}

snapshot_state() {
  local case_name="$1"
  local array="$2"
  local name="${array#*/dev/}"
  local output="$CURRENT_DIR/$case_name.state"
  if [[ -z "$array" || ! -e "/sys/block/$name/md" ]] || \
    [[ "$(cat "/sys/block/$name/md/array_state" 2>/dev/null || true)" == "clear" ]]; then
    local fallback="" count=0 state_file state parent
    for state_file in /sys/block/md*/md/array_state; do
      [[ -r "$state_file" ]] || continue
      state="$(cat "$state_file" 2>/dev/null || true)"
      case "$state" in
        clear|inactive|unknown|"") continue ;;
      esac
      parent="${state_file%/md/array_state}"
      fallback="${parent##*/}"
      count=$((count + 1))
    done
    if [[ "$count" == "1" ]]; then
      name="$fallback"
    else
      printf 'inactive\n' >"$output"
      return
    fi
  fi
  {
    for field in level raid_disks chunk_size layout size component_size array_state degraded \
      sync_action metadata_version reshape_direction delta_disks new_level new_layout \
      new_chunk_size stripe_cache_size; do
      if [[ -r "/sys/block/$name/md/$field" ]]; then
        printf '%s=%s\n' "$field" "$(cat "/sys/block/$name/md/$field")"
      fi
    done
    for member in /sys/block/"$name"/md/dev-*; do
      [[ -d "$member" ]] || continue
      printf 'member'
      for field in slot raid_disk state flags; do
        [[ ! -r "$member/$field" ]] || printf ' %s=%s' "$field" "$(tr '\n' ' ' <"$member/$field")"
      done
      printf '\n'
    done | sort
  } >"$output"
}

save_super() {
  local case_name="$1"
  shift
  python3 - "$CURRENT_DIR/$case_name.super" "$@" <<'PY'
import json
import mmap
import os
import sys

output = sys.argv[1]
devices = sys.argv[2:]
rows = []
for device in devices:
    try:
        fd = os.open(device, os.O_RDONLY | os.O_DIRECT)
        try:
            buffer = mmap.mmap(-1, 4096)
            try:
                length = os.preadv(fd, [buffer], 8 * 512)
                raw = buffer[:length]
            finally:
                buffer.close()
        finally:
            os.close(fd)
    except OSError:
        continue
    if len(raw) < 256 or int.from_bytes(raw[0:4], 'little') != 0xA92B4EFC:
        continue
    max_dev = int.from_bytes(raw[220:224], 'little')
    length = 256 + max_dev * 2
    total = 0
    for position in range(0, length - 3, 4):
        word = 0 if position == 216 else int.from_bytes(raw[position:position + 4], 'little')
        total += word
    if (length - 4) % 4 == 2:
        total += int.from_bytes(raw[length - 2:length], 'little')
    checksum = ((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF
    rows.append({
        'device': device.rsplit('/', 1)[-1],
        'magic': hex(int.from_bytes(raw[0:4], 'little')),
        'array_uuid': raw[16:32].hex(),
        'name': raw[32:64].split(b'\0', 1)[0].decode('utf-8', 'replace'),
        'level': int.from_bytes(raw[72:76], 'little', signed=True),
        'layout': int.from_bytes(raw[76:80], 'little'),
        'size': int.from_bytes(raw[80:88], 'little'),
        'chunksize': int.from_bytes(raw[88:92], 'little'),
        'raid_disks': int.from_bytes(raw[92:96], 'little'),
        'data_offset': int.from_bytes(raw[128:136], 'little'),
        'data_size': int.from_bytes(raw[136:144], 'little'),
        'super_offset': int.from_bytes(raw[144:152], 'little'),
        'dev_number': int.from_bytes(raw[160:164], 'little'),
        'device_uuid': raw[168:184].hex(),
        'devflags': raw[184],
        'events': int.from_bytes(raw[200:208], 'little'),
        'max_dev': max_dev,
        'roles': [int.from_bytes(raw[256 + index * 2:258 + index * 2], 'little')
                  for index in range(max_dev)],
        'checksum_valid': checksum == int.from_bytes(raw[216:220], 'little'),
    })
rows.sort(key=lambda row: (row['dev_number'], row['device']))
with open(output, 'w', encoding='utf-8') as stream:
    json.dump(rows, stream, ensure_ascii=False, indent=2, sort_keys=True)
    stream.write('\n')
PY
}

cross_examine() {
  local case_name="$1" other="$2"
  shift 2
  set +e
  "$other" --examine --export "$@" >"$CURRENT_DIR/$case_name.cross" 2>"$CURRENT_DIR/$case_name.cross.err"
  local status=$?
  set -e
  printf '%s\n' "$status" >"$CURRENT_DIR/$case_name.cross.status"
}

capture() {
  local case_name="$1" array="$2"
  shift 2
  set +e
  "$BIN" "$@" >"$CURRENT_DIR/$case_name.stdout" 2>"$CURRENT_DIR/$case_name.stderr"
  local status=$?
  set -e
  printf '%s\n' "$status" >"$CURRENT_DIR/$case_name.exit"
  snapshot_state "$case_name" "$array"
}

stop_array() {
  local case_name="$1"
  capture "$case_name" "$ARRAY" --stop "$ARRAY"
}

stop_if_active() {
  local array="$1" name="${1#*/dev/}" state
  [[ -r "/sys/block/$name/md/array_state" ]] || return 0
  state="$(cat "/sys/block/$name/md/array_state" 2>/dev/null || true)"
  case "$state" in
    clear|inactive|unknown|"") return 0 ;;
  esac
  "$BIN" --stop "$array" >/dev/null 2>&1 || true
}

create_array() {
  local case_name="$1" level="$2" count="$3"
  shift 3
  local devices=("${loops[@]:0:$count}")
  capture "$case_name-create" "$ARRAY" --create "$ARRAY" --level "$level" \
    --raid-devices "$count" --metadata 1.2 --size 64M --assume-clean --run "$@" "${devices[@]}"
  wait_idle "$ARRAY"
  capture "$case_name-detail" "$ARRAY" --detail "$ARRAY"
  save_super "$case_name-create" "${devices[@]}"
  cross_examine "$case_name-create" "$OTHER_BIN" "${devices[@]}"
}

partition_pair() {
  local loop_a="${loops[6]}" loop_b="${loops[7]}" loop attempt
  remove_mappings
  for loop in "$loop_a" "$loop_b"; do
    sgdisk --clear --new=1:2048:+128M --typecode=1:FD00 --change-name=1:parity "$loop" >/dev/null
  done
  mapped_loops+=("$loop_a" "$loop_b")
  for loop in "$loop_a" "$loop_b"; do
    local ready=0
    for attempt in $(seq 1 600); do
      if kpartx -a "$loop" >/dev/null 2>&1; then
        ready=1
        break
      fi
      sleep 0.2
    done
    [[ "$ready" == "1" ]] || fail "分区映射创建失败: $loop"
  done
  PARTITION_DEVICES=("/dev/mapper/${loop_a#/dev/}p1" "/dev/mapper/${loop_b#/dev/}p1")
  for device in "${PARTITION_DEVICES[@]}"; do
    for _ in $(seq 1 120); do
      [[ -b "$device" ]] && break
      sleep 0.25
    done
    [[ -b "$device" ]] || fail "分区节点未出现: $device"
  done
}

bump_events() {
  python3 - "$1" <<'PY'
import os
import sys
path = sys.argv[1]
with open(path, 'r+b', buffering=0) as stream:
    stream.seek(8 * 512)
    raw = bytearray(stream.read(4096))
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC
    events = int.from_bytes(raw[200:208], 'little') + 1
    raw[200:208] = events.to_bytes(8, 'little')
    raw[216:220] = b'\0' * 4
    max_dev = int.from_bytes(raw[220:224], 'little')
    length = 256 + max_dev * 2
    total = 0
    for position in range(0, length - 3, 4):
        word = 0 if position == 216 else int.from_bytes(raw[position:position + 4], 'little')
        total += word
    if (length - 4) % 4 == 2:
        total += int.from_bytes(raw[length - 2:length], 'little')
    checksum = ((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF
    raw[216:220] = checksum.to_bytes(4, 'little')
    stream.seek(8 * 512)
    stream.write(raw)
    os.fsync(stream.fileno())
PY
}

run_suite() {
  local impl="$1"
  CURRENT_DIR="$REPORT_DIR/$impl"
  if [[ "$impl" == "ref" ]]; then
    BIN="$MDADM_BIN"
    OTHER_BIN="$NATIVE_BIN"
  else
    BIN="$NATIVE_BIN"
    OTHER_BIN="$MDADM_BIN"
  fi
  log "运行 $impl 行为套件"
  SUITE_TMP="$tmp/$impl"
  mkdir -p "$SUITE_TMP"
  reset_members

  capture version "" --version
  capture help "" --help
  capture unknown-option "" --definitely-unknown-option
  capture missing-value "" --create "$ARRAY" --level
  capture detail-missing "" --detail /dev/raidman-no-such-array
  capture examine-nonblock "" --examine /dev/null
  capture query-nonblock "" --query /dev/null
  capture misc "" --misc

  create_array create-raid0 raid0 2 --chunk=64K --layout=original
  stop_array create-raid0-stop
  reset_members
  create_array create-raid1 raid1 2
  stop_array create-raid1-stop
  reset_members
  create_array create-raid4 raid4 3 --chunk=64K
  stop_array create-raid4-stop
  reset_members
  create_array create-raid5 raid5 3 --chunk=64K --layout=left-asymmetric
  stop_array create-raid5-stop
  reset_members
  create_array create-raid6 raid6 4 --chunk=64K --layout=left-symmetric
  stop_array create-raid6-stop
  reset_members
  create_array create-raid10 raid10 4 --chunk=32K --layout=f2
  stop_array create-raid10-stop
  reset_members

  capture create-spare "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --spare-devices 1 --metadata 1.2 --size 64M --assume-clean --run \
    "${loops[0]}" "${loops[1]}" "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state create-spare-idle "$ARRAY"
  save_super create-spare "${loops[@]:0:3}"
  stop_array create-spare-stop
  reset_members

  capture create-readonly "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --readonly --run "${loops[0]}" "${loops[1]}"
  snapshot_state create-readonly-immediate "$ARRAY"
  save_super create-readonly "${loops[@]:0:2}"
  stop_array create-readonly-stop
  reset_members

  capture create-test "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run --test "${loops[0]}" "${loops[1]}"
  save_super create-test "${loops[@]:0:2}"
  reset_members

  capture force-setup "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  capture force-setup-stop "$ARRAY" --stop "$ARRAY"
  capture create-existing "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}"
  stop_if_active "$ARRAY"
  capture create-force "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --force --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  save_super create-force "${loops[@]:0:2}"
  stop_array create-force-stop
  reset_members

  capture create-sync "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --metadata 1.2 --size 64M --run "${loops[@]:0:3}"
  snapshot_state create-sync-immediate "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state create-sync-idle "$ARRAY"
  save_super create-sync "${loops[@]:0:3}"
  stop_array create-sync-stop
  reset_members
  create_array create-assume-clean raid5 3
  stop_array create-assume-clean-stop
  reset_members

  capture build "$ARRAY" --build "$ARRAY" --level raid1 --raid-devices 2 --run \
    "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  capture build-detail "$ARRAY" --detail "$ARRAY"
  capture build-examine "" --examine "${loops[0]}"
  save_super build "${loops[@]:0:2}"
  stop_array build-stop
  capture build-test "$ARRAY" --build "$ARRAY" --level raid1 --raid-devices 2 --run --test \
    "${loops[0]}" "${loops[1]}"
  reset_members

  create_array assemble-base raid1 2
  local array_uuid
  array_uuid="$(cat /sys/block/md124/md/uuid)"
  stop_array assemble-base-stop
  capture assemble-test "$ARRAY" --assemble "$ARRAY" --run --test "${loops[0]}" "${loops[1]}"
  capture assemble-explicit "$ARRAY" --assemble "$ARRAY" --run --uuid "$array_uuid" \
    "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  snapshot_state assemble-explicit-idle "$ARRAY"
  stop_array assemble-explicit-stop
  capture assemble-scan "$ARRAY" --assemble --scan
  wait_idle "$ARRAY"
  snapshot_state assemble-scan-idle "$ARRAY"
  stop_array assemble-scan-stop
  bump_events "${loops[0]}"
  capture assemble-stale "$ARRAY" --assemble "$ARRAY" --run --test \
    "${loops[0]}" "${loops[1]}"
  capture assemble-force-test "$ARRAY" --assemble "$ARRAY" --run --force --test \
    "${loops[0]}" "${loops[1]}"
  capture assemble-force "$ARRAY" --assemble "$ARRAY" --run --force \
    "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  snapshot_state assemble-force-idle "$ARRAY"
  stop_array assemble-force-stop
  reset_members

  create_array inspect-base raid1 2
  capture examine-single "" --examine "${loops[0]}"
  capture examine-scan "" --examine --scan
  capture examine-export "" --examine --export "${loops[0]}"
  capture detail-single "$ARRAY" --detail "$ARRAY"
  capture detail-scan "$ARRAY" --detail --scan
  capture detail-export "$ARRAY" --detail --export "$ARRAY"
  capture detail-test "$ARRAY" --detail --test "$ARRAY"
  # f1：--brief 输出 mdadm.conf 的 ARRAY 行；--verbose 再补 level=/num-devices=/devices=。
  capture brief-detail "$ARRAY" --detail --brief "$ARRAY"
  capture brief-detail-verbose "$ARRAY" --detail --brief --verbose "$ARRAY"
  capture brief-examine "" --examine --brief "${loops[0]}"
  capture inspect-fail "$ARRAY" --manage "$ARRAY" --fail "${loops[1]}"
  wait_idle "$ARRAY"
  snapshot_state inspect-fail-idle "$ARRAY"
  capture detail-test-degraded "$ARRAY" --detail --test "$ARRAY"
  stop_array inspect-base-stop
  reset_members

  create_array manage-base raid1 2
  capture manage-test-noop "$ARRAY" --manage "$ARRAY" --test
  capture manage-test-add "$ARRAY" --manage "$ARRAY" --test --add "${loops[2]}"
  save_super manage-test-add "${loops[2]}"
  stop_array manage-test-base-stop
  reset_members

  create_array manage-base raid1 2
  capture manage-add "$ARRAY" --manage "$ARRAY" --add "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state manage-add-idle "$ARRAY"
  capture manage-fail "$ARRAY" --manage "$ARRAY" --fail "${loops[0]}"
  wait_idle "$ARRAY"
  snapshot_state manage-fail-idle "$ARRAY"
  capture manage-remove "$ARRAY" --manage "$ARRAY" --remove "${loops[0]}"
  capture manage-readd "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}"
  wait_idle "$ARRAY"
  snapshot_state manage-readd-idle "$ARRAY"
  capture manage-remove-spare "$ARRAY" --manage "$ARRAY" --remove "${loops[2]}"
  stop_array manage-base-stop
  reset_members

  create_array manage-flags-base raid1 2
  capture manage-add-flags "$ARRAY" --manage "$ARRAY" --add --writemostly --failfast "${loops[3]}"
  wait_idle "$ARRAY"
  snapshot_state manage-add-flags-idle "$ARRAY"
  save_super manage-add-flags "${loops[@]:0:4}"
  capture manage-readwrite "$ARRAY" --manage "$ARRAY" --readwrite "${loops[3]}"
  snapshot_state manage-readwrite-idle "$ARRAY"
  stop_array manage-flags-stop
  reset_members

  create_array grow-base raid5 3
  reset_backup_link
  capture grow-test "$ARRAY" --grow "$ARRAY" --level raid5 --raid-devices 4 \
    --add "${loops[3]}" --backup-file "$SUITE_TMP/grow-test.json" --test
  reset_backup_link
  capture grow-same "$ARRAY" --grow "$ARRAY" --level raid5 --raid-devices 4 \
    --add "${loops[3]}" --backup-file "$SUITE_TMP/grow-same.json"
  sleep 0.5
  snapshot_state grow-same "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-same-idle "$ARRAY"
  save_super grow-same-prestop "${loops[@]:0:4}"
  ps -eo pid,ppid,stat,args | grep -E '[m]dadm.*(--grow|--monitor)' >"$CURRENT_DIR/grow-same-processes" || true
  stop_array grow-same-stop
  save_super grow-same "${loops[@]:0:4}"
  reset_members

  create_array grow-flags-base raid5 4
  reset_backup_link
  capture grow-flags "$ARRAY" --grow "$ARRAY" --level raid5 --raid-devices 5 \
    --add --writemostly --failfast "${loops[4]}" --backup-file "$SUITE_TMP/grow-flags.json"
  sleep 0.5
  snapshot_state grow-flags "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-flags-idle "$ARRAY"
  save_super grow-flags-prestop "${loops[@]:0:5}"
  stop_array grow-flags-stop
  save_super grow-flags "${loops[@]:0:5}"
  reset_members

  create_array grow-level-base raid5 3
  reset_backup_link
  capture grow-level "$ARRAY" --grow "$ARRAY" --level raid6 --raid-devices 4 \
    --add "${loops[3]}" --backup-file "$SUITE_TMP/grow-level.json"
  sleep 0.5
  snapshot_state grow-level "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-level-idle "$ARRAY"
  save_super grow-level-prestop "${loops[@]:0:4}"
  stop_array grow-level-stop
  save_super grow-level "${loops[@]:0:4}"
  reset_members

  # stripe cache 需求的 chunk 依赖项护栏（Grow.c:2839-2845）：64K chunk 下
  # max(chunk×4/512, 16+blocks/disks)/8 只有几十页，内核无需重分配也必须接受
  # 形状变更；把换算改错（少除一级或多除一级）会在这两类 chunk 上分别碰壁。
  create_array grow-chunk-base raid5 3 --chunk 64
  reset_backup_link
  capture grow-chunk "$ARRAY" --grow "$ARRAY" --raid-devices 4 \
    --add "${loops[3]}" --backup-file "$SUITE_TMP/grow-chunk.json"
  sleep 0.5
  snapshot_state grow-chunk "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-chunk-idle "$ARRAY"
  save_super grow-chunk-prestop "${loops[@]:0:4}"
  stop_array grow-chunk-stop
  save_super grow-chunk "${loops[@]:0:4}"
  reset_members

  create_array grow-shrink-base raid6 4
  reset_backup_link
  capture grow-shrink "$ARRAY" --grow "$ARRAY" --level raid5 --raid-devices 3 \
    --backup-file "$SUITE_TMP/grow-shrink.json"
  sleep 0.5
  snapshot_state grow-shrink "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-shrink-idle "$ARRAY"
  save_super grow-shrink-prestop "${loops[@]:0:4}"
  stop_array grow-shrink-stop
  save_super grow-shrink "${loops[@]:0:4}"
  reset_members

  create_array grow-size-base raid1 2
  reset_backup_link
  # f2：--array-size 只改上层呈现容量（sysfs array_size），snapshot_state 的 size 字段会反映差异。
  capture array-size-shrink "$ARRAY" --grow "$ARRAY" --array-size 32768
  snapshot_state array-size-shrink-idle "$ARRAY"
  capture array-size-max "$ARRAY" --grow "$ARRAY" --array-size max
  snapshot_state array-size-max-idle "$ARRAY"
  capture array-size-bogus "$ARRAY" --grow "$ARRAY" --array-size min
  capture array-size-zero "$ARRAY" --grow "$ARRAY" --array-size 0
  capture grow-size "$ARRAY" --grow "$ARRAY" --size=max --backup-file "$SUITE_TMP/grow-size.json"
  sleep 0.5
  snapshot_state grow-size "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-size-idle "$ARRAY"
  save_super grow-size-prestop "${loops[@]:0:2}"
  stop_array grow-size-stop
  save_super grow-size "${loops[@]:0:2}"
  reset_members

  create_array lifecycle-base raid1 2
  capture query-active "$ARRAY" --query "$ARRAY"
  capture wait "$ARRAY" --wait "$ARRAY"
  capture wait-clean "$ARRAY" --wait-clean "$ARRAY"
  capture action-check "$ARRAY" --action=check "$ARRAY"
  wait_idle "$ARRAY"
  capture action-idle "$ARRAY" --action=idle "$ARRAY"
  stop_array lifecycle-stop
  capture query-inactive "$ARRAY" --query "$ARRAY"
  capture zero-super "$ARRAY" --zero-superblock "${loops[0]}" "${loops[1]}"
  save_super zero-super "${loops[@]:0:2}"
  capture zero-no-super "" --zero-superblock "${loops[0]}"
  capture zero-no-super-force "" --zero-superblock --force "${loops[0]}"
  reset_members

  # --quiet/-q 的上游门槛是 c->verbose >= 0（Create/Manage/Stop 的常规提示）以及
  # verbose > 0（brief 的 level=/devices= 附加字段）：两侧必须同样静默，
  # 但退出码与阵列状态必须保持一致。
  capture quiet-create "$ARRAY" --quiet --create "$ARRAY" --level 1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  capture quiet-brief "$ARRAY" --detail --brief --verbose --quiet "$ARRAY"
  capture quiet-manage-fail "$ARRAY" --quiet --manage "$ARRAY" --fail "${loops[1]}"
  capture quiet-stop "$ARRAY" --quiet --stop "$ARRAY"
  save_super quiet "${loops[@]:0:2}"
  reset_members

  create_array incremental-base raid1 2
  stop_array incremental-base-stop
  capture incremental "$ARRAY" --incremental "$ARRAY"
  # 内核异步启动阵列节点，轮询避免刚返回时目录未出现的竞态。
  for _ in $(seq 1 40); do
    [[ -e /sys/block/md124 ]] && break
    sleep 0.1
  done
  if [[ -e /sys/block/md124 ]]; then
    wait_idle "$ARRAY"
    stop_array incremental-stop
  fi
  reset_members
}

reset_partition_members() {
  if [[ -d /sys/block/${ARRAY#*/dev/}/md ]]; then
    "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
  fi
  for device in "${PARTITION_DEVICES[@]}"; do
    wipefs -a -f "$device" >/dev/null 2>&1 || true
    dd if=/dev/zero of="$device" bs=512 count=16 conv=notrunc status=none
  done
}

run_partition_suite() {
  local impl="$1"
  CURRENT_DIR="$REPORT_DIR/$impl"
  if [[ "$impl" == "ref" ]]; then
    BIN="$MDADM_BIN"
    OTHER_BIN="$NATIVE_BIN"
  else
    BIN="$NATIVE_BIN"
    OTHER_BIN="$MDADM_BIN"
  fi
  log "运行 $impl 分区行为套件（保持同一组映射）"
  reset_partition_members
  capture partition-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${PARTITION_DEVICES[@]}"
  wait_idle "$ARRAY"
  save_super partition-create "${PARTITION_DEVICES[@]}"
  cross_examine partition-create "$OTHER_BIN" "${PARTITION_DEVICES[@]}"
  stop_array partition-create-stop
  capture partition-assemble-test "$ARRAY" --assemble "$ARRAY" --run --test \
    "${PARTITION_DEVICES[@]}"
  capture partition-assemble "$ARRAY" --assemble "$ARRAY" --run "${PARTITION_DEVICES[@]}"
  wait_idle "$ARRAY"
  snapshot_state partition-assemble-idle "$ARRAY"
  stop_array partition-assemble-stop
  capture partition-scan "$ARRAY" --assemble --scan
  wait_idle "$ARRAY"
  snapshot_state partition-scan-idle "$ARRAY"
  stop_array partition-scan-stop
  reset_partition_members
}

run_suite ref
run_suite candidate
partition_pair
run_partition_suite ref
run_partition_suite candidate

python3 - "$REPORT_DIR" "$README" <<'PY'
import difflib
import json
import pathlib
import re
import sys

report = pathlib.Path(sys.argv[1])
readme = pathlib.Path(sys.argv[2]).read_text(encoding='utf-8')
known = {
    'version': 'PARITY-FORMAT',
    'help': 'PARITY-FORMAT',
    'unknown-option': 'PARITY-FORMAT',
    'missing-value': 'PARITY-FORMAT',
    'detail-missing': 'PARITY-FORMAT',
    'examine-nonblock': 'PARITY-FORMAT',
    'misc': 'PARITY-MISC',
    'incremental': 'PARITY-INCREMENTAL',
    'create-test': 'PARITY-TEST-EXTENSION',
    'build-test': 'PARITY-TEST-EXTENSION',
    'assemble-test': 'PARITY-TEST-EXTENSION',
    'assemble-stale': 'PARITY-TEST-EXTENSION',
    'assemble-force-test': 'PARITY-TEST-EXTENSION',
    'partition-assemble-test': 'PARITY-TEST-EXTENSION',
    'grow-test': 'PARITY-TEST-EXTENSION',
    'manage-test-add': 'PARITY-MANAGE-TEST',
    'manage-add-flags': 'PARITY-MEMBER-FLAGS',
    'manage-readwrite': 'PARITY-MEMBER-FLAGS',
    'grow-flags': 'PARITY-MEMBER-FLAGS',
    'create-existing': 'PARITY-CREATE-EXISTING',
    'query-inactive': 'PARITY-UPSTREAM-BUG',
    'grow-shrink': 'PARITY-GROW-SHRINK',
    'assemble-scan': 'PARITY-MD-NAME',
    'partition-scan': 'PARITY-MD-NAME',
}
format_only = 'PARITY-FORMAT'
uuid_re = re.compile(r'\b[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\b')
hex_uuid_re = re.compile(r'\b[0-9a-fA-F]{32}\b')
# 上游 mdadm 的 8-8-8-8 冒号形式 UUID（--examine/--detail/--export 都用）。
colon_uuid_re = re.compile(r'\b[0-9a-fA-F]{8}(?::[0-9a-fA-F]{8}){3}\b')
# libc ctime() 形状：Wed Dec  2 01:58:46 2026（--detail 的 Creation Time 与 check_raid 的 ctime=）
ctime_re = re.compile(r'((?:Creation Time\s*:\s*|ctime=))[A-Z][a-z]{2} [A-Z][a-z]{2} [ 0-9]\d \d{2}:\d{2}:\d{2} \d{4}')


def normalize(text, case):
    text = text.replace('raidman-mdadm', '<BIN>').replace('mdadm', '<BIN>')
    text = uuid_re.sub('<UUID>', text)
    text = hex_uuid_re.sub('<UUID>', text)
    text = colon_uuid_re.sub('<UUID>', text)
    text = re.sub(r'(Update Time|Events)\s*:\s*[^\n]+', r'\1 : <VOLATILE>', text)
    # 两侧各自建阵，Creation Time / 依赖 UUID 的 Checksum / MD_UPDATE_TIME 必然不同；
    # 只在值符合上游格式时归一，格式本身错误仍会作为差异暴露（checksum 不是 correct
    # 时整行都不匹配，从而保留可见性）。
    text = ctime_re.sub(r'\1<VOLATILE>', text)
    text = re.sub(r'(Checksum\s*:\s*)[0-9a-fA-F]+( - correct)', r'\1<VOLATILE>\2', text)
    text = re.sub(r'(MD_UPDATE_TIME=)[0-9]+', r'\1<VOLATILE>', text)
    if case == 'version':
        text = '<VERSION>\n'
    return text

def normalize_super(text):
    try:
        rows = json.loads(text)
    except (ValueError, TypeError):
        return normalize(text, 'super')
    for row in rows:
        row['array_uuid'] = '<UUID>'
        row['device_uuid'] = '<UUID>'
    return json.dumps(rows, ensure_ascii=False, indent=2, sort_keys=True) + '\n'


def read(path):
    return path.read_text(encoding='utf-8', errors='replace') if path.exists() else ''

rows = []
failures = []
used_known = set()
ref_dir = report / 'ref'
for exit_path in sorted(ref_dir.glob('*.exit')):
    case = exit_path.stem
    ref_exit = read(exit_path).strip()
    cand_exit = read(report / 'candidate' / f'{case}.exit').strip()
    issues = []
    category = 'PASS'
    if ref_exit != cand_exit and case not in known:
        issues.append(f'exit {ref_exit} != {cand_exit}')
        category = 'FAIL'
    for suffix in ('state', 'super', 'cross.status'):
        ref_file = ref_dir / f'{case}.{suffix}'
        cand_file = report / 'candidate' / f'{case}.{suffix}'
        if not ref_file.exists() and not cand_file.exists():
            continue
        left = read(ref_file)
        right = read(cand_file)
        if suffix == 'state' and case.startswith('grow-') and not case.endswith('-idle') and \
                (ref_dir / f'{case}-idle.state').exists() and \
                (report / 'candidate' / f'{case}-idle.state').exists():
            # grow 由内核异步推进；立即状态仅作诊断，严格语义比较使用 idle 快照。
            if left != right:
                issues.append('asynchronous immediate state; idle state used')
            continue
        if suffix == 'state' and case in {'inspect-fail', 'manage-fail'} and \
                (ref_dir / f'{case}-idle.state').exists() and \
                (report / 'candidate' / f'{case}-idle.state').exists():
            # SET_DISK_FAULTY 返回后内核可能仍处于 write-pending/blocked 瞬态。
            if left != right:
                issues.append('asynchronous faulty transition; idle state used')
            continue
        if suffix == 'super':
            left = normalize_super(left)
            right = normalize_super(right)
        if left != right:
            issues.append(f'{suffix} differs')
            category = 'FAIL'
    ref_out = normalize(read(ref_dir / f'{case}.stdout') + read(ref_dir / f'{case}.stderr'), case)
    cand_out = normalize(read(report / 'candidate' / f'{case}.stdout') + read(report / 'candidate' / f'{case}.stderr'), case)
    if ref_out != cand_out:
        diff = ''.join(difflib.unified_diff(ref_out.splitlines(True), cand_out.splitlines(True),
                                            fromfile=f'ref/{case}', tofile=f'candidate/{case}'))
        (report / f'{case}.diff').write_text(diff, encoding='utf-8')
        if category == 'PASS':
            category = 'FORMAT'
            used_known.add(format_only)
        issues.append('output format differs')
    if case in known:
        marker = known[case]
        used_known.add(marker)
        if ref_exit != cand_exit or issues:
            category = 'KNOWN'
            issues.append(f'known boundary {marker}')
    if category == 'FAIL':
        failures.append(case)
    rows.append((case, ref_exit, cand_exit, category, '; '.join(issues)))

missing_docs = sorted(marker for marker in used_known if marker not in readme)
if missing_docs:
    failures.append('README missing markers: ' + ', '.join(missing_docs))

lines = ['# mdadm parity report', '', f'- upstream: `{read(report / "upstream-version").strip()}`',
         f'- candidate: `{read(report / "candidate-version").strip()}`', '',
         '| case | mdadm exit | raidman exit | result | notes |',
         '|---|---:|---:|---|---|']
for case, ref_exit, cand_exit, category, notes in rows:
    lines.append(f'| `{case}` | {ref_exit} | {cand_exit} | {category} | {notes} |')
lines.extend(['', f'- failures: {len(failures)}', ''])
(report / 'report.md').write_text('\n'.join(lines), encoding='utf-8')
for row in rows:
    print(f'{row[3]:6} {row[0]} (mdadm={row[1]}, raidman={row[2]}) {row[4]}')
if failures:
    print('FAIL:', ', '.join(failures), file=sys.stderr)
    sys.exit(1)
print(f'PARITY PASS: {len(rows)} cases; report={report / "report.md"}')
PY
