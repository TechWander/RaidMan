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
# harness 自己占用的设备名；它们被非 loop 成员占着时必须拒跑，其余阵列一律绕开。
HARNESS_MD_NAMES="md124 md126 md127 md254 md255"
# create_mddev 先写 /sys/module/md_mod/parameters/new_array，写不进去才打
# “fallback to creation via node” 两行提示（mdopen.c:124），而空壳在不在取决于 --stop
# 关掉最后一个 fd 之后 udev 有没有重新 open 过节点（VM 上约 1 秒重建，之后长期滞留）。
# 两阶段不等待就会各撞一种状态，所以停完阵把空壳显式建回来，起点固定。写不进去说明已
# 存在，轮询只为排除销毁/重建的瞬时窗口；节点本身缺了也没关系，两侧都会自己 mknod。
ensure_md_shell() {
  local name="${1#/dev/}" attempt
  echo "$name" >/sys/module/md_mod/parameters/new_array 2>/dev/null || true
  for attempt in $(seq 1 30); do
    [[ -e "/sys/block/$name" ]] && return 0
    sleep 0.1
  done
  return 0
}

# 对跑只动自己造的阵列：成员全是 loop 设备（或空壳、没有成员）的 md 才归 harness 管，
# 带真实盘的阵列（例如宿主自己的 raid 根）一律跳过不动；但 harness 要用的那几个编号
# （md124/126/127/254/255）如果被真盘占着，直接拒跑。复位必须覆盖全部 loop 阵列，不能
# 只翻写死的几个名字——上一轮失败留下的空壳会让两侧的起点不同（parity-v25 的 build
# EBUSY 族就是这样被放大成 6 条失败）。
stop_harness_arrays() {
  local path name slave owned stopped=()
  for path in /sys/block/md*; do
    [[ -d "$path/md" ]] || continue
    name="${path#/sys/block/}"
    owned=yes
    for slave in "$path/slaves/"*; do
      [[ -e "$slave" ]] || continue
      case "${slave##*/}" in
        loop*) ;;
        *)
          owned=no
          break
          ;;
      esac
    done
    if [[ "$owned" == no ]]; then
      case " $HARNESS_MD_NAMES " in
        *" $name "*) fail "/dev/$name 挂着非 loop 成员，拒绝测试" ;;
      esac
      continue
    fi
    [[ "$(cat "$path/md/array_state" 2>/dev/null || echo clear)" == "clear" ]] || stopped+=("$name")
    "$MDADM_BIN" --stop "/dev/$name" >/dev/null 2>&1 || true
  done
  for name in ${stopped[@]+"${stopped[@]}"}; do
    ensure_md_shell "/dev/$name"
  done
  # udev 在最后一个 fd 关闭后异步重建设备节点，settle 之后空壳与 udev 规则的状态才稳定。
  udevadm settle --timeout=30 >/dev/null 2>&1 || true
}
stop_harness_arrays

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
  # flo-* 族会冻住 udev 执行队列；中途失败也必须恢复，否则后面所有族都等不到事件。
  udevadm control --start-exec-queue >/dev/null 2>&1 || true
  for path in /sys/block/md*; do
    [[ -e "$path/md" ]] || continue
    # 收尾也只能停 harness 自己造的阵列，不能碰到宿主的 raid 根。
    foreign=no
    for slave in "$path/slaves/"*; do
      [[ -e "$slave" ]] || continue
      case "${slave##*/}" in
        loop*) ;;
        *) foreign=yes; break ;;
      esac
    done
    [[ "$foreign" == yes ]] && continue
    "$MDADM_BIN" --stop "/dev/${path#/sys/block/}" >/dev/null 2>&1
  done
  remove_mappings
  for loop in "${loops[@]}"; do
    losetup "$loop" >/dev/null 2>&1 && losetup -d "$loop"
  done
  [[ -n "${SMALL_LOOP:-}" ]] && { losetup "$SMALL_LOOP" >/dev/null 2>&1 && losetup -d "$SMALL_LOOP"; }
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

# array_try_spare 的尺寸门（Incremental.c:950-960）要一块比阵列 component_size 小的裸盘，
# 8 个 256 MiB 的同规格盘造不出这个差，单独挂一个 24 MiB 的。不进 loops[]：
# reset_fs_members 那类用例拿 loops[] 往 seek=255M 写，小盘上会越界。
log "创建 1 个 24 MiB loop 设备（尺寸门专用）"
truncate -s 24M "$tmp/small.img"
SMALL_LOOP="$(losetup --find --show "$tmp/small.img")"

# /run/mdadm/backup_file-<devnm> 是上游与候选共享的 reshape 备份登记软链，由后台
# monitor 异步删除；每组 grow 前先归零，否则两侧看到的先决条件不同（一侧 EEXIST）。
reset_backup_link() {
  rm -f /run/mdadm/backup_file-md124 /run/mdadm/backup_file-md126 2>/dev/null || true
}

reset_members() {
  stop_harness_arrays
  remove_mappings
  for loop in "${loops[@]}"; do
    wipefs -a -f "$loop" >/dev/null 2>&1 || true
    dd if=/dev/zero of="$loop" bs=512 count=16 conv=notrunc status=none
  done
}

# udev.c:165-183 的 /run/mdadm/creating-<devnm> 是 create_mddev(block_udev=1) 留下的可见
# 状态，命令输出里看不到。上游只有 Create.c:1018 传 1，而删除只在 Create.c:1032（Array name
# in use）、Create.c:1325（正常出口）、Create.c:1331（abort:）三处；Create.c:1040 的
# “another array by this name is already running.” 走 abort_locked，不删。所以单列一个
# 快照把“留没留”拍成可对比的文件。
snapshot_creating() {
  local case_name="$1"
  {
    ls -1 /run/mdadm 2>/dev/null || true
  } | grep -E '^creating-' >"$CURRENT_DIR/$case_name.creating" || true
}

# 用例之间必须把这个残留清掉，否则下一轮的起点就不是空的 /run/mdadm 了。
clear_creating() {
  rm -f /run/mdadm/creating-md* 2>/dev/null || true
}

# Incremental.c:263-283 靠 map_lock()+map_by_uuid() 判 5a（建新阵）还是 5b（加盘），表就是
# /run/mdadm/map。跨用例累加的条目会让“走哪一支”取决于上一轮留了什么，所以每个
# incremental 子族前把表（和锁）清成空。
reset_map() {
  rm -f /run/mdadm/map /run/mdadm/map.lock 2>/dev/null || true
}

# 只给 --incremental 族用：停掉 harness 自己造过的 md124/md126 以外的所有空壳。
# 异 homehost 的阵列拿的是 find_free_devnm 的第一个空闲编号，上一轮留下的 md127 空壳
# 会让两轮的 MD_DEVICE 不同（mdadm.c 那边是内核分配，不是命令能决定的），所以每次造
# 盘前先把额外空壳清掉，让编号回到 md127。带非 loop 成员的阵列一律不碰。
clear_extra_shells() {
  local dir name dev slave owned
  for dir in /sys/block/md*; do
    [[ -d "$dir" ]] || continue
    name="${dir#/sys/block/}"
    case "$name" in md124|md126) continue ;; esac
    if grep -q "^$name " /proc/mdstat; then continue; fi
    owned=yes
    for slave in "$dir/slaves/"*; do
      [[ -e "$slave" ]] || continue
      [[ "${slave##*/}" == loop* ]] || owned=no
    done
    [[ "$owned" == yes ]] || continue
    dev="/dev/$name"
    if [[ ! -b "$dev" && -f "$dir/dev" ]]; then
      mknod "$dev" b 9 "$(cut -d: -f2 "$dir/dev")" 2>/dev/null || true
    fi
    [[ -b "$dev" ]] && "$MDADM_BIN" --stop "$dev" >/dev/null 2>&1 || true
    rm -f "$dev"
  done
  udevadm settle --timeout=10 >/dev/null 2>&1 || true
}

# md_add_new_disk(md.c:7141) 在 mddev->pers 已存在时无条件 rdev->raid_disk=-1，md 线程
# 随后才 hot_add_disk 把槽位补回去。刚发完 ADD_NEW_DISK 就拍 dev-*/raid_disk 会抓到
# “spare”那一瞬（g79b 实测：两侧最终值相同，只是抓拍时刻不同），所以连读两次相同才继续。
wait_roles_stable() {
  local array="$1" name="${1#/dev/}" prev="" now attempt=0
  [[ -n "$array" && -d "/sys/block/$name/md" ]] || return 0
  while [[ "$attempt" -lt 40 ]]; do
    attempt=$((attempt + 1))
    now="$(cat "/sys/block/$name"/md/dev-*/raid_disk 2>/dev/null | tr '\n' ' ')" || now=""
    if [[ -n "$prev" && "$now" == "$prev" ]]; then return 0; fi
    prev="$now"
    sleep 0.1
  done
  return 0
}

# Create.c:849-881 的四条 check 读的是盘上内容：reiser 魔数在 64KiB、GPT 备份头在盘尾、
# ext 超级块在 1KiB，reset_members 只抹头 8KiB 不够，盘检用例族自带一次深复位。
reset_fs_members() {
  stop_harness_arrays
  remove_mappings
  for loop in "${loops[@]}"; do
    wipefs -a -f "$loop" >/dev/null 2>&1 || true
    dd if=/dev/zero of="$loop" bs=1M count=2 conv=notrunc status=none
    dd if=/dev/zero of="$loop" bs=1M count=1 seek=255 conv=notrunc status=none
  done
}

# 旧式四行 sfdisk 脚本不会写 label，必须带 “label:” 头（g72 第一版因此静默没建成 dos 表）。
make_dos_table() {
  printf 'label: dos\n2048,,L\n' | sfdisk -q "$1" >/dev/null 2>&1
  require_mbr "$1" dos
}
make_dos_small() {
  printf 'label: dos\n2048,+16M,L\n' | sfdisk -q "$1" >/dev/null 2>&1
  require_mbr "$1" dos
}
make_gpt_table() {
  printf 'label: gpt\n2048,,\n' | sfdisk -q "$1" >/dev/null 2>&1
  require_mbr "$1" gpt
}
# super-mbr.c:69 load_super_mbr() 只校验“读满 512 字节 + 510 处 0xAA55”，check_raid 的
# 分区支就等价于这两点，所以落盘后必须按同一判据确认脚本真的生效。
require_mbr() {
  local magic type
  magic="$(od -An -tx1 -j510 -N2 "$1" | tr -d ' \n')"
  type="$(od -An -tx1 -j450 -N1 "$1" | tr -d ' \n')"
  [[ "$magic" == "55aa" ]] || fail "$1 的 510 处不是 55aa（实为 ${magic:-空}），分区表没写进去"
  [[ "$2" != "gpt" || "$type" == "ee" ]] || fail "$1 的保护 MBR 第一项类型是 ${type:-空}，不是 0xee"
}
# util.c:640 check_reiser() 只看 64KiB+52 的 8 字节魔数，容量取头 4 字节 le32 乘 4。
make_reiser_magic() {
  printf 'ReIsErFs' | dd of="$1" bs=1 seek=$((64 * 1024 + 52)) conv=notrunc status=none
  printf '\x90\x01\x00\x00' | dd of="$1" bs=1 seek=$((64 * 1024)) conv=notrunc status=none
}

# 超级块校验和的字节偏移：1.x 在 struct mdp_superblock_1 的 +216（super1.c:103），
# 0.90 在 mdp_super_t 的 +152（md_p.h:156 起）。上游两条 load_super 都不比 csum
# （super1.c:2315-2337、super0.c:1055-1069），全树读侧唯一比它的是 copy_metadata1/0
# （super1.c:756-760、super0.c:340）——只抹这 4 个字节就能把“元数据与校验和不符”
# 这一状态在 examine/query/assemble/incremental/grow/dump 六条链上拍出来（g90）。
csum_break1() { # <dev> <1.0/1.1/1.2 的 minor>
  local dev="$1" minor="$2" sectors off
  sectors="$(blockdev --getsz "$dev")"
  case "$minor" in
    0) off=$(( ((sectors - 16) & ~7) * 512 )) ;;
    1) off=0 ;;
    2) off=4096 ;;
    *) fail "未知的 1.x 元数据版本 $minor" ;;
  esac
  printf '\0\0\0\0' | dd of="$dev" bs=1 seek=$((off + 216)) count=4 conv=notrunc status=none
}
csum_break0() { # 0.90 的超级块在尾部 64KiB 保留区的起点（MD_NEW_SIZE_SECTORS）
  local dev="$1" sectors off
  sectors="$(blockdev --getsz "$dev")"
  off=$(( ((sectors & ~127) - 128) * 512 + 152 ))
  printf '\0\0\0\0' | dd of="$dev" bs=1 seek="$off" count=4 conv=notrunc status=none
}

# 写 array_state 这类 sysfs 时内核可能因刚完成的变更仍持锁而返回 EBUSY（两侧都可能
# 碰上，谁先谁后取决于时机），带轮询重试才能避免“一侧成功一侧失败”的假差异。
write_array_state() {
  local array="$1" value="$2" name="${1#*/dev/}" attempt
  for attempt in $(seq 1 100); do
    if echo "$value" >"/sys/block/$name/md/array_state" 2>/dev/null; then
      return 0
    fi
    sleep 0.1
  done
  fail "$array 写入 array_state=$value 失败（重试 ${attempt} 次）"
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

# 记录命令返回后 sync_action 是否真的出现过 resync/recover：不给 --assume-clean 的
# raid1/raid10 建阵必须是脏的（Create.c:1057-1066 → super1.c:1690-1694 写
# resync_offset=0），RUN_ARRAY 后内核自己起一轮 recovery。recovery 进度里的
# events/utime 会随 1 秒一次的超级块更新变化（md.c:9320-9340），不能逐字段比，
# 但“起没起同步”是确定性的语义事实。
observe_recovery() {
  local case_name="$1" array="$2" name="${2#*/dev/}" saw=no attempt
  for attempt in $(seq 1 500); do
    case "$(cat "/sys/block/$name/md/sync_action" 2>/dev/null || echo none)" in
      resync | recover | check | repair)
        saw=yes
        break
        ;;
    esac
    sleep 0.002
  done
  printf '%s\n' "$saw" >"$CURRENT_DIR/$case_name.recovery"
}

# 只盯某一种 sync_action：Assemble.c:1274-1285 的 raid6 force 链只在 RUN_ARRAY 之后短暂
# 出现 repair，等 wait_idle 拍到的是 idle，必须趁窗口内轮询才能留下可比的语义事实。
observe_action() {
  local case_name="$1" array="$2" wanted="$3" name="${2#*/dev/}" saw=no attempt
  for attempt in $(seq 1 500); do
    if [[ "$(cat "/sys/block/$name/md/sync_action" 2>/dev/null || echo none)" == "$wanted" ]]; then
      saw=yes
      break
    fi
    sleep 0.002
  done
  printf '%s\n' "$saw" >"$CURRENT_DIR/$case_name.recovery"
}

# snapshot_state 拍阵列状态快照，两个 TOCTOU 必须挡住，否则同一份代码只因抓拍时刻不同
# 就产出不同文件：
#   1) 判 -e /sys/block/<name>/md 与 cat array_state 之间，udev 可能刚好把整目录删掉
#      （阵列停掉后 udev 在最后一个 fd 关闭时异步拆设备）。cat 失败读出的空串既不是
#      clear 也不是 inactive，老版本于是带着这台已消失的设备继续往下拍，产出一个只有
#      bitmap_dir=0 的空文件——parity-v42 唯一的失败 quiet-stop 就是这样（ref 是
#      inactive，candidate 是 bitmap_dir=0，退出码与输出两侧全同）；g83 实测两侧
#      --quiet --manage --fail + --quiet --stop 之后 /sys/block 里一台 md 都不剩，所以
#      分叉来自 harness 而不是被测代码。
#   2) 兜底扫描数到的那台，同样可能在下一轮字段读取时已经消失。
# array_state 只要文件还在就读得出非空串，所以“读不到”一律视作设备已消失并改走兜底；
# 兜底命中的设备也要复查一次可读才采用。
snapshot_state_once() {
  local case_name="$1"
  local array="$2"
  local name="${array#*/dev/}"
  local output="$CURRENT_DIR/$case_name.state"
  local state=""
  [[ -e "/sys/block/$name/md/array_state" ]] &&
    state="$(cat "/sys/block/$name/md/array_state" 2>/dev/null || true)"
  if [[ -z "$array" || -z "$state" || "$state" == "clear" ]]; then
    local fallback="" count=0 state_file sstate parent
    for state_file in /sys/block/md*/md/array_state; do
      [[ -r "$state_file" ]] || continue
      sstate="$(cat "$state_file" 2>/dev/null || true)"
      case "$sstate" in
        clear|inactive|unknown|"") continue ;;
      esac
      parent="${state_file%/md/array_state}"
      fallback="${parent##*/}"
      count=$((count + 1))
    done
    if [[ "$count" == "1" ]] &&
      [[ -n "$(cat "/sys/block/$fallback/md/array_state" 2>/dev/null || true)" ]]; then
      name="$fallback"
    else
      printf 'inactive\n' >"$output"
      return
    fi
  fi
  # 成员 state 里的 blocked 是内核异步踢盘的中间态：raid1/raid5 的 remove_disk 发现
  # 盘上还有 in-flight 引用时置 Blocked，SET_DISK_FAULTY 本身不等它（md.c:7739-7758
  # set_disk_faulty 只做 md_error）。VM g147 六轮实测：同一形状下上游自己在 6 轮里有
  # 5 轮立即样本是 faulty,blocked、1 轮是 faulty，而 0.1–0.3s 后两侧都收敛成 faulty；
  # parity-v54 的 quiet-manage-fail 与 v53 的 manage-fail 就是分别被这一窗口抓到。
  # 处理方式与 inspect-fail / manage-fail 同一惯例：立即快照只作诊断，判定用 idle 快照
  # （见下面 capture 后的 wait_idle + snapshot_state …-idle，以及比较端的豁免）。
  {
    for field in level raid_disks chunk_size layout size component_size array_state degraded \
      sync_action metadata_version reshape_direction delta_disks new_level new_layout \
      new_chunk_size stripe_cache_size; do
      if [[ -r "/sys/block/$name/md/$field" ]]; then
        printf '%s=%s\n' "$field" "$(cat "/sys/block/$name/md/$field")"
      fi
    done
    # 内部位图只有被内核真的装载才算对齐：/sys/block/mdX/md/bitmap 目录仅在
    # mddev->bitmap 存在时出现，chunksize / daemon_sleep 直接反映两侧写入的
    # bitmap_super 字段。
    if [[ -d "/sys/block/$name/md/bitmap" ]]; then
      printf 'bitmap_dir=1\n'
    else
      printf 'bitmap_dir=0\n'
    fi
    for field in bitmap/location bitmap/chunksize bitmap/daemon_sleep \
      bitmap/max_write_behind bitmap/sync_size; do
      [[ -r "/sys/block/$name/md/$field" ]] || continue
      printf '%s=%s\n' "${field//\//_}" "$(cat "/sys/block/$name/md/$field")"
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

# 整段再包一层重试：拍出来的东西既不是 inactive 也没有 level= 行，说明拍的过程中设备
# 被 udev 拆走了，重来一次。这样“阵列真的还在”与“阵列真的已被拆掉”两种事实仍然被如实
# 记录，只有 races 被抹掉。
snapshot_state() {
  local case_name="$1"
  local array="$2"
  local output="$CURRENT_DIR/$case_name.state"
  local attempt
  for attempt in $(seq 1 20); do
    snapshot_state_once "$case_name" "$array"
    if [[ "$(head -n 1 "$output" 2>/dev/null || true)" == "inactive" ]] ||
      grep -q '^level=' "$output" 2>/dev/null; then
      return
    fi
    sleep 0.1
  done
  printf 'inactive\n' >"$output"
}

# 内核在 ADD_NEW_DISK / hot_remove_disk 之后会自己 md_update_sb() 重写全部成员的超级块，
# mdadm 落盘的那个值只是中间态。g84 实测：上游建好 assume-clean 的 raid1（三块盘
# Events 都是 0）后 `--manage --test --add` 一台裸盘，1 秒内 l0/l1/l2 的 Events 全变 1。
# parity-v44 唯一失败 manage-test-add 就是拍到重写前：ref=1、candidate=0，而两侧 mdadm
# 写的其实都是 0（上游 Manage.c:741-765 的样本超级块此时 events 也是 0）。所以拍超级块
# 前先把 Events 等到稳定：先给 0.5s 让 md 线程跑完这一轮 md_update_sb，再要求连续四轮
# 读到同一个值（候选的 --add 返回得比上游快，只靠“两次相同”会连着拍到重写前的 0）。
wait_super_events() {
  python3 - "$@" <<'PY'
import mmap
import os
import sys
import time


def events(device):
    try:
        fd = os.open(device, os.O_RDONLY | os.O_DIRECT)
    except OSError:
        return None
    try:
        buffer = mmap.mmap(-1, 4096)
        try:
            length = os.preadv(fd, [buffer], 8 * 512)
            raw = buffer[:length]
        finally:
            buffer.close()
    except OSError:
        return None
    finally:
        os.close(fd)
    if len(raw) < 208 or int.from_bytes(raw[0:4], 'little') != 0xA92B4EFC:
        return None
    return int.from_bytes(raw[200:208], 'little')


previous = None
stable = 0
time.sleep(0.5)
for _ in range(40):
    current = tuple(events(device) for device in sys.argv[1:])
    if current == previous:
        stable += 1
        if stable >= 3:
            break
    else:
        stable = 0
    previous = current
    time.sleep(0.2)
PY
}

save_super() {
  local case_name="$1"
  shift
  wait_super_events "$@"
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
    feature_map = int.from_bytes(raw[8:12], 'little')
    bitmap_offset = int.from_bytes(raw[96:100], 'little', signed=True)
    super_offset = int.from_bytes(raw[144:152], 'little')
    bitmap = None
    if feature_map & 1 and bitmap_offset != 0:
        # super1.c:1001 locate_bitmap1：位图区从超级块起点再偏移 bitmap_offset 扇区。
        fd = os.open(device, os.O_RDONLY | os.O_DIRECT)
        try:
            buffer = mmap.mmap(-1, 4096)
            try:
                length = os.preadv(fd, [buffer], (super_offset + bitmap_offset) * 512)
                bm = buffer[:length]
            finally:
                buffer.close()
        finally:
            os.close(fd)
        if len(bm) >= 72 and int.from_bytes(bm[0:4], 'little') == 0x6D746962:
            # bitmap.h:147 bitmap_super_s，只取确定性字段；脏位数由 -X 文本用例覆盖。
            sync_size = int.from_bytes(bm[40:48], 'little')
            chunksize = int.from_bytes(bm[52:56], 'little')
            bitmap = {
                'version': int.from_bytes(bm[4:8], 'little'),
                'array_uuid': bm[8:24].hex(),
                'events': int.from_bytes(bm[24:32], 'little'),
                'events_cleared': int.from_bytes(bm[32:40], 'little'),
                'sync_size': sync_size,
                'state': int.from_bytes(bm[48:52], 'little'),
                'chunksize': chunksize,
                'daemon_sleep': int.from_bytes(bm[56:60], 'little'),
                'write_behind': int.from_bytes(bm[60:64], 'little'),
                'sectors_reserved': int.from_bytes(bm[64:68], 'little'),
                'nodes': int.from_bytes(bm[68:72], 'little'),
                # bitmap.h:147 里 cluster_name 紧跟 nodes，占 64 字节（super1.c:2696-2701
                # 的 NameUpdate 就是写这一格），--update=home-cluster 的唯一可见落点。
                'cluster_name': bm[72:136].split(b'\0', 1)[0].decode('utf-8', 'replace'),
                'bits': (sync_size * 512 + chunksize - 1) // chunksize if chunksize else 0,
            }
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
        'feature_map': feature_map,
        # reshape 在途字段（super1.c:34-112）：revert-reshape 改写盘上超级块靠这
        # 六项判定（Grow.c 的备份扫描、Get.c 的 Delta Devices 行都读它们）。
        'new_level': int.from_bytes(raw[100:104], 'little'),
        'reshape_position': int.from_bytes(raw[104:112], 'little'),
        'delta_disks': int.from_bytes(raw[112:116], 'little', signed=True),
        'new_layout': int.from_bytes(raw[116:120], 'little'),
        'new_chunk': int.from_bytes(raw[120:124], 'little'),
        'new_offset': int.from_bytes(raw[124:128], 'little', signed=True),
        # resync_offset@208（events@200 与 checksum@216 之间）：super1.c:1361-1365 的
        # UOPT_NO_BITMAP 只在位图是 clustered 且不脏时把它推回 MaxSector。
        'resync_offset': int.from_bytes(raw[208:216], 'little'),
        'bitmap_offset': bitmap_offset,
        'bitmap': bitmap,
        'data_offset': int.from_bytes(raw[128:136], 'little'),
        'data_size': int.from_bytes(raw[136:144], 'little'),
        'super_offset': int.from_bytes(raw[144:152], 'little'),
        'dev_number': int.from_bytes(raw[160:164], 'little'),
        'device_uuid': raw[168:184].hex(),
        'devflags': raw[184],
        # super1.c:92-94 坏块日志三兄弟（相对 1.x 超级块首字节）：--re-add/--assemble
        # --update=bbl/no-bbl/force-no-bbl 的唯一落点，N3 parity 靠这三项判定。
        'bblog_shift': raw[185],
        'bblog_size': int.from_bytes(raw[186:188], 'little'),
        'bblog_offset': int.from_bytes(raw[188:192], 'little', signed=True),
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

# 0.90 超级块不在 1.x 那个固定 4KiB 处，而在盘尾保留区（super0.c:869-919 store_super0 用
# MD_NEW_SIZE_SECTORS 算出来的落点），save_super 那套读法根本看不到它。这里按 BLKGETSIZE64
# 重算尾部起点，读整块 4096 字节，输出成与 save_super 同形状的 JSON：四个计数、27 项盘表、
# this_disk 与 util.c:782 calc_csum 的复核位。盘表里的 major/minor 折成“在本用例设备表里的
# 第几台”，因为 loop 编号随机器状态漂移，而“这一槽指向谁”才是要钉的语义。
# 必须 O_DIRECT：内核 md_update_sb() 回写 0.90 超级块用的是自己分配的 page 走 sync_page_io，
# 不经过块设备页缓存，缓冲读会一直停在第一次读进来的那份旧字节。VM g181 三轮实测：冻住阵列
# 后缓冲读到的 L0 恒为 nr_disks=1，同一时刻 O_DIRECT 读到的是内核改过的 nr_disks=2/3；g180
# 的 D 场景一度因此被误判成两侧分叉。上游 load_super0 的 fd 同样来自 dev_open()（
# util.c:1076-1111，恒加 O_DIRECT），这么读才是和上游同一取道。
# 下面的稳态等待与 wait_super_events 同理：ADD_NEW_DISK 返回后内核自己还要再写几轮。
save_super0() {
  local case_name="$1"
  shift
  python3 - "$CURRENT_DIR/$case_name.super" "$@" <<'PY'
import fcntl
import json
import mmap
import os
import struct
import sys
import time

BLKGETSIZE64 = 0x80081272
MAGIC = 0xA92B4EFC
MD_RESERVED_SECTORS = 128
DISKS_OFFSET = 512
DISK_BYTES = 128
DISK_COUNT = 27
THIS_DISK = 3968
CSUM_FIELD = 152


def super_offset(path):
    handle = os.open(path, os.O_RDONLY)
    try:
        try:
            size = struct.unpack('<Q', fcntl.ioctl(handle, BLKGETSIZE64, b'\0' * 8))[0]
        except OSError:
            # 本套件只喂 /dev/loopN，ioctl 必定可用；这条回退分支是为了能拿普通文件
            # 验证解析本身（块设备上 lseek(SEEK_END) 同样返回容量，不会改变结果）。
            size = os.lseek(handle, 0, os.SEEK_END)
    finally:
        os.close(handle)
    sectors = size // 512
    if sectors < MD_RESERVED_SECTORS:
        return None
    return ((sectors & ~(MD_RESERVED_SECTORS - 1)) - MD_RESERVED_SECTORS) * 512


def read_raw(path, offset, length):
    # O_DIRECT 要求缓冲区页对齐，载体用匿名 mmap；tmpfs 这类不支持 O_DIRECT 的后备连 open
    # 都会 EINVAL，所以两处都补了回退（回退那份字节可就不一定是盘上的了，仅用于本地拿普通
    # 文件验证解析本身）。
    try:
        fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
        direct = True
    except OSError:
        fd = os.open(path, os.O_RDONLY)
        direct = False
    try:
        if not direct:
            return os.pread(fd, length, offset)
        buffer = mmap.mmap(-1, length)
        try:
            got = os.preadv(fd, [buffer], offset)
            if got == length:
                return bytes(buffer[:got])
        except OSError:
            pass
        finally:
            buffer.close()
        return os.pread(fd, length, offset)
    finally:
        os.close(fd)


def u32(raw, at):
    return int.from_bytes(raw[at:at + 4], 'little')


def dev_number(path):
    try:
        rdev = os.stat(path).st_rdev
    except OSError:
        return None
    return (os.major(rdev), os.minor(rdev))


def read_one(path, index, slot_of):
    offset = super_offset(path)
    if offset is None:
        return None
    raw = read_raw(path, offset, 4096)
    if len(raw) < 4096 or u32(raw, 0) != MAGIC:
        return None
    total = 0
    for position in range(0, 4096, 4):
        total += 0 if position == CSUM_FIELD else u32(raw, position)
    disks = []
    for slot in range(DISK_COUNT):
        base = DISKS_OFFSET + slot * DISK_BYTES
        major, minor = u32(raw, base + 4), u32(raw, base + 8)
        if major == 0 and minor == 0:
            target = 'empty'
        else:
            target = slot_of.get((major, minor), f'external:{minor}')
        disks.append({
            'slot': slot,
            'number': u32(raw, base),
            'target': target,
            'raid_disk': u32(raw, base + 12),
            'state': u32(raw, base + 16),
        })
    this_number = (u32(raw, THIS_DISK + 4), u32(raw, THIS_DISK + 8))
    return {
        'device': path.rsplit('/', 1)[-1],
        'index': index,
        'offset': offset,
        'magic': hex(u32(raw, 0)),
        'majver': u32(raw, 4),
        'minver': u32(raw, 8),
        'patchver': u32(raw, 12),
        'ctime': u32(raw, 24),
        'level': u32(raw, 28),
        'array_size': u32(raw, 32),
        'nr_disks': u32(raw, 36),
        'raid_disks': u32(raw, 40),
        'md_minor': u32(raw, 44),
        'not_persistent': u32(raw, 48),
        'array_uuid': '%08x:%08x:%08x:%08x' % (u32(raw, 20), u32(raw, 52), u32(raw, 56), u32(raw, 60)),
        'utime': u32(raw, 128),
        'state': u32(raw, 132),
        'active_disks': u32(raw, 136),
        'working_disks': u32(raw, 140),
        'failed_disks': u32(raw, 144),
        'spare_disks': u32(raw, 148),
        'events': u32(raw, 156) | (u32(raw, 160) << 32),
        'recovery_cp': u32(raw, 172),
        'reshape_position': int.from_bytes(raw[176:184], 'little'),
        'new_level': u32(raw, 184),
        'delta_disks': u32(raw, 188),
        'new_layout': u32(raw, 192),
        'new_chunk': u32(raw, 196),
        'layout': u32(raw, 256),
        'chunk_size': u32(raw, 260),
        'disks': disks,
        'this': {
            'number': u32(raw, THIS_DISK),
            # this_disk 就是这台盘自己的描述符（super0.c:853-861 把 disks[number] 拷过来），
            # 所以它必然落在本用例的设备表里；落在表外就说明候选把样本的 this_disk 原样写给了
            # 新盘，正是要抓的那类错。
            'target': ('empty' if this_number == (0, 0) else
                       slot_of.get(this_number, 'external:%d' % this_number[1])),
            'self': this_number == dev_number(path),
            'raid_disk': u32(raw, THIS_DISK + 12),
            'state': u32(raw, THIS_DISK + 16),
        },
        'checksum_valid': (((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF) == u32(raw, CSUM_FIELD),
    }


output = sys.argv[1]
devices = sys.argv[2:]
slot_of = {}
for position, path in enumerate(devices):
    number = dev_number(path)
    if number is not None:
        slot_of[number] = position


def fingerprint(path):
    row = read_one(path, 0, slot_of)
    if row is None:
        return None
    return (row['events'], row['nr_disks'], row['working_disks'], row['failed_disks'],
            row['spare_disks'], [(d['number'], d['target'], d['raid_disk'], d['state'])
                                 for d in row['disks']])


previous = None
stable = 0
time.sleep(0.5)
for _ in range(40):
    current = tuple(fingerprint(path) for path in devices)
    if current == previous:
        stable += 1
        if stable >= 3:
            break
    else:
        stable = 0
    previous = current
    time.sleep(0.2)

rows = []
for position, path in enumerate(devices):
    row = read_one(path, position, slot_of)
    if row is not None:
        rows.append(row)
rows.sort(key=lambda row: row['index'])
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

# 把盘上 1.x 超级块的 data_size@136 直接改写。两侧在同一块 fresh 盘上重跑同一脚本，
# 起点一致；不重算 checksum，上游 load_super1（super1.c:2315-2337）不校 checksum，
# --re-add 能正常进 attempt_re_add。
set_super_data_size() {
  local device="$1" bytes="$2"
  python3 - "$device" "$bytes" <<'PY'
import os, sys, struct, mmap
path, value = sys.argv[1], int(sys.argv[2])
# O_DIRECT 要求用户态缓冲区按块对齐；os.pread 返回的是 malloc 出来的非对齐 bytes，
# 直接喂给 pread/pwrite 会 EINVAL。改用与 save_super 同一份页对齐的匿名 mmap 作载体。
fd = os.open(path, os.O_RDWR | os.O_DIRECT)
try:
    buf = mmap.mmap(-1, 4096)
    try:
        os.preadv(fd, [buf], 8 * 512)
        struct.pack_into('<Q', buf, 136, value)
        os.pwritev(fd, [buf], 8 * 512)
    finally:
        buf.close()
finally:
    os.close(fd)
PY
}

# 把盘上 1.x 超级块（1.2，盘上偏移 4096）的 feature_map@8 与坏块日志三字段
# bblog_shift@185/bblog_size@186/bblog_offset@188 直接改写，模拟一个 “active bbl” 盘。
# 不重算 checksum：上游 re-add 的 load_super1（super1.c:2315-2337）不校 csum，候选同一。
set_super_bblog() {
  local device="$1" feat="$2" shift="$3" size="$4" offset="$5"
  python3 - "$device" "$feat" "$shift" "$size" "$offset" <<'PY'
import os, sys, struct, mmap
path, feat, shift, size, offset = sys.argv[1:6]
# 同 set_super_data_size：O_DIRECT 的读写缓冲区必须页对齐，用匿名 mmap 承载。
fd = os.open(path, os.O_RDWR | os.O_DIRECT)
try:
    buf = mmap.mmap(-1, 4096)
    try:
        os.preadv(fd, [buf], 8 * 512)
        struct.pack_into('<I', buf, 8, int(feat, 0))
        buf[185] = int(shift)
        struct.pack_into('<H', buf, 186, int(size))
        struct.pack_into('<i', buf, 188, int(offset))
        os.pwritev(fd, [buf], 8 * 512)
    finally:
        buf.close()
finally:
    os.close(fd)
PY
}

capture() {
  local case_name="$1" array="$2"
  shift 2
  set +e
  # Create.c:969 的 ask() 会读 stdin，不给重定向就会把脚本自己的 stdin 吃掉；缺省
  # /dev/null 与上游从 nohup/ssh 拿到 EOF 的情形一致，CAPTURE_STDIN 让单条用例能喂输入。
  # CAPTURE_ENV 同理，是给单条用例加环境变量用的（`ext-*-nop` 拿它复刻上游
  # check_no_platform() 那一支，super-intel-43.c:643）：两侧必须同一个变量名才谈得上对拼。
  env ${CAPTURE_ENV[@]+"${CAPTURE_ENV[@]}"} "$BIN" "$@" <"${CAPTURE_STDIN:-/dev/null}" >"$CURRENT_DIR/$case_name.stdout" 2>"$CURRENT_DIR/$case_name.stderr"
  local status=$?
  set -e
  printf '%s\n' "$status" >"$CURRENT_DIR/$case_name.exit"
  snapshot_state "$case_name" "$array"
}

stop_array() {
  local case_name="$1"
  capture "$case_name" "$ARRAY" --stop "$ARRAY"
}

# /run/mdadm/map 是 Incremental.c:263-283 分流 5a/5b 的唯一依据，也是 chosen 名字
# （mp->path ?: mp->devnm）的可见落点；行里的阵列 UUID 由 normalize 归一。
snapshot_map() {
  local case_name="$1"
  cat /run/mdadm/map >"$CURRENT_DIR/$case_name.map" 2>/dev/null || : >"$CURRENT_DIR/$case_name.map"
}

# --udev-rules=<file> 的落盘产物：Write_rules() 是 creat(0644) → 写 → fsync → rename
# （policy.c:899-927），所以内容、权限和 .temp 是否残留都得比。拍完就删，下一轮
# （ref/candidate 各一轮）从同一状态开始。
snapshot_rules() {
  local case_name="$1"
  shift
  {
    for path in "$@"; do
      printf 'mode %s=%s\n' "${path##*/}" "$(stat -c '%a' "$path" 2>/dev/null || echo missing)"
      printf 'temp %s=%s\n' "${path##*/}" "$([ -e "$path.temp" ] && echo exists || echo none)"
      printf 'content %s=\n' "${path##*/}"
      # 被解析期忽略的第二个文件名根本不会被 creat，cat 失败在 set -e 下会直接
      # 把整轮套件抬走（parity-v46 首次就停在这里），所以这一句必须吞掉退出码。
      cat "$path" 2>/dev/null || true
    done
  } >"$CURRENT_DIR/$case_name.rules"
  local path
  for path in "$@"; do
    rm -f "$path" "$path.temp"
  done
}

# --incremental 专用版 capture：命令跑完先等 dev-*/raid_disk 稳定再拍状态。
capture_inc() {
  local case_name="$1" array="$2"
  shift 2
  set +e
  "$BIN" "$@" <"${CAPTURE_STDIN:-/dev/null}" >"$CURRENT_DIR/$case_name.stdout" 2>"$CURRENT_DIR/$case_name.stderr"
  local status=$?
  set -e
  printf '%s\n' "$status" >"$CURRENT_DIR/$case_name.exit"
  snapshot_map "$case_name"
  wait_roles_stable "$array"
  snapshot_state "$case_name" "$array"
}

# --monitor 族专用：Monitor.c:228-241 在 share=1（默认）下先 check_one_sharer() 再
# write_autorebuild_pid()。上一轮留下的 pid 若已死，check_one_sharer 只 dprintf 后放行；
# 若被回收成别的 mdadm 进程（宿主常驻的 mdmonitor 就属于这种），会掺一行
# “Warning: One autorebuild process already running.”。这取决于跑测试时机器上有没有
# 服务在监控，跨两侧不可控，所以每个用例前删掉。--oneshot/--no-sharing 把
# spare_sharing 清零（mdadm.c:869-882）→ share=0，这两步都不走。
reset_monitor_state() {
  rm -f /run/mdadm/autorebuild.pid 2>/dev/null || true
}

# monitor 是常驻进程，只能靠 timeout 收尾（退出码 124 本身就是断言之一）。--delay 1 下
# 第一轮立即跑（不等 delay），spare-group 迁移就发生在这一轮；但 wait_for_events() 会被
# mdstat 变化提前唤醒（g81 实测：MoveSpare 之后的 RebuildStarted/RebuildNN 出没出现取决
# 于第二轮醒来的时机），所以只截到 MoveSpare 为止。sed 无匹配时原样输出全部，不影响
# “不迁移”的那几组。事件文本一律 pr_err（Monitor.c:712 的 alert() 在跑 alert-cmd 之前
# 就无条件打），所以 stdout 应为空、断言落在 stderr。
capture_monitor() {
  local case_name="$1" limit="$2"
  shift 2
  reset_monitor_state
  set +e
  timeout "$limit" "$BIN" "$@" </dev/null >"$CURRENT_DIR/$case_name.stdout" 2>"$CURRENT_DIR/$case_name.raw"
  local status=$?
  set -e
  sed -n '1,/MoveSpare/p' "$CURRENT_DIR/$case_name.raw" >"$CURRENT_DIR/$case_name.stderr"
  rm -f "$CURRENT_DIR/$case_name.raw"
  printf '%s\n' "$status" >"$CURRENT_DIR/$case_name.exit"
}

# Monitor.c:1167-1231 try_spare_migration() 的现场：目标要 “active < raid && spare == 0
# && spare_group != NULL”，供体要同组、不降级且 spare > 0。两台阵列一律由上游建（两侧
# 起点逐字节相同；候选写的 1.2 超级块若与上游有别，choose_spare 读的 dev-*/slot 会先分叉）。
# 目标用 --fail + --remove 造成 “raid_disks=2 / 只剩 1 个 in_sync”：只 --fail 不热删的话
# 盘还占着 slot 且 devstate 非 0，Monitor.c:1105-1108 的候选盘扫描过不去。
movspare_setup() {
  local name2="${ARRAY2#/dev/}" active spare
  reset_members
  reset_monitor_state
  "$MDADM_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --spare-devices 1 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}" "${loops[2]}" \
    >"$CURRENT_DIR/movspare-setup.log" 2>&1 || true
  "$MDADM_BIN" --create "$ARRAY2" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[3]}" "${loops[4]}" \
    >>"$CURRENT_DIR/movspare-setup.log" 2>&1 || true
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  "$MDADM_BIN" --manage "$ARRAY2" --fail "${loops[4]}" >>"$CURRENT_DIR/movspare-setup.log" 2>&1 || true
  "$MDADM_BIN" --manage "$ARRAY2" --remove "${loops[4]}" >>"$CURRENT_DIR/movspare-setup.log" 2>&1 || true
  wait_idle "$ARRAY2"
  # 现场不成立时整族用例就只在断言空转，必须先把复位本身钉住。
  spare="$(cat "/sys/block/${ARRAY#/dev/}/md/dev-"*/state 2>/dev/null | grep -cx spare || true)"
  [[ "$spare" == "1" ]] || fail "供体 $ARRAY 的 spare 成员数是 ${spare:-0}，复位没建出备用盘"
  active="$(cat "/sys/block/$name2/md/dev-"*/state 2>/dev/null | grep -cx in_sync || true)"
  [[ "$active" == "1" ]] || fail "$ARRAY2 的 in_sync 成员数是 ${active:-0}，降级复位没生效"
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

# 0.90 版造盘：形状与 create_array 一致，只把 --metadata 换成 0.90。超级块不在 1.x 那个
# 固定 4KiB 处而在盘尾保留区（super0.c:869-919），所以盘面比对一律走 save_super0。
create_array090() {
  local case_name="$1" level="$2" count="$3"
  shift 3
  local devices=("${loops[@]:0:$count}")
  capture "$case_name-create" "$ARRAY" --create "$ARRAY" --level "$level" \
    --raid-devices "$count" --metadata 0.90 --size 64M --assume-clean --run "$@" "${devices[@]}"
  wait_idle "$ARRAY"
  capture "$case_name-detail" "$ARRAY" --detail "$ARRAY"
  save_super0 "$case_name-create" "${devices[@]}"
}

# --incremental 族的造盘：一律用上游 mdadm 建完即停，两侧起点逐字节相同（g79 的
# $SETUP 同理）。超级块里的 name/uuid 决定 incremental 选哪台，所以名字固定用
# $ARRAY，随机 uuid 交给 normalize 归一。空壳决定 create_mddev 会不会打
# “Fail to create … fallback to creation via node”（create_named_array 写 new_array
# 撞 EEXIST 才打，mdopen.c:122-127），造完必须 ensure_md_shell 把空壳固定住。
inc_setup() {
  local level="$1" count="$2" metadata="$3"
  shift 3
  local devices=("${loops[@]:0:$count}")
  reset_members
  "$MDADM_BIN" --create "$ARRAY" --level "$level" --raid-devices "$count" \
    --metadata "$metadata" --size 64M --assume-clean --run "$@" "${devices[@]}" \
    >"$CURRENT_DIR/inc-setup.log" 2>&1 || true
  wait_idle "$ARRAY"
  "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
  clear_extra_shells
  reset_map
  ensure_md_shell "$ARRAY"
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

patch_events() { # patch_events <dev> <+delta|绝对值>：改 1.2 超级块的 events 并重算校验和
  python3 - "$1" "$2" <<'PY'
import os
import sys
path, spec = sys.argv[1], sys.argv[2]
with open(path, 'r+b', buffering=0) as stream:
    stream.seek(8 * 512)
    raw = bytearray(stream.read(4096))
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, \
        f"{path} 在 4KiB 处没有 1.2 超级块魔数（前 4 字节 " \
        f"0x{int.from_bytes(raw[0:4], 'little'):08x}），上一轮现场没清干净"
    base = int.from_bytes(raw[200:208], 'little')
    events = base + int(spec[1:]) if spec.startswith('+') else int(spec)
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

bump_events() {
  patch_events "$1" +1
}

# --force 的播报直接把 events 数值打进 “from N up to M”，而两侧各自建阵、create/stop
# 收尾的基线会抖（VM g113 实测 4 或 5），所以用例会把它钉成绝对值再比。
set_events() {
  patch_events "$1" "$2"
}

# 把 1.2 超级块改写成“reshape 在途”的形状：feature_map@8 OR 上调用方给的额外特征位、
# raid_disks@92、new_level@100、reshape_position@104（__u64）、delta_disks@112、
# new_layout@116、new_chunk@120、new_offset@124（super1.c:34-112 struct mdp_superblock_1）。
# 校验和按 calc_sb_1_csum 的同一规则重算（跳 +216 自己，(length-4)%4==2 再补尾 2 字节），
# 与 patch_events 同构。注意 delta_disks 在 struct 里是 __u32，候选与上游都拿它做有符号
# 判定才会出问题（super1.c:1516-1520 的 `> 0` 就是无符号比较），所以这里按补码写。
reshape_patch() { # reshape_patch <dev> <raid> <delta> <extra_feature> <new_layout> <new_chunk>
  python3 - "$1" "$2" "$3" "$4" "$5" "$6" <<'PY'
import os
import sys

path = sys.argv[1]
raid, delta, extra, new_layout, new_chunk = (int(x) for x in sys.argv[2:7])
with open(path, 'r+b', buffering=0) as stream:
    stream.seek(8 * 512)
    raw = bytearray(stream.read(4096))
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, \
        f"{path} 在 8KiB 处没有 1.2 超级块魔数，上一轮现场没清干净"
    raw[8:12] = ((int.from_bytes(raw[8:12], 'little') | 4 | extra) & 0xFFFFFFFF) \
        .to_bytes(4, 'little')
    raw[92:96] = (raid & 0xFFFFFFFF).to_bytes(4, 'little')
    raw[100:104] = (5).to_bytes(4, 'little')          # new_level = raid5
    raw[104:112] = (0).to_bytes(8, 'little')          # reshape_position
    raw[112:116] = (delta & 0xFFFFFFFF).to_bytes(4, 'little')
    raw[116:120] = (new_layout & 0xFFFFFFFF).to_bytes(4, 'little')
    raw[120:124] = (new_chunk & 0xFFFFFFFF).to_bytes(4, 'little')
    raw[124:128] = (0).to_bytes(4, 'little')          # new_offset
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

# 造一份“reshape 在途”的现场：一律用上游 mdadm 建 4 盘 raid5/1.2 再停阵，然后逐台
# 改超级块，两侧起点逐字节相同（与 inc_setup 同一手法）。空壳先 ensure_md_shell 钉住，
# 否则 create_mddev 会不会打 “fallback to creation via node” 取决于上一轮剩了什么。
reshape_setup() { # reshape_setup <raid> <delta> <extra_feature> <new_layout> <new_chunk>
  local dev
  reset_members
  "$MDADM_BIN" --create "$ARRAY" --level raid5 --raid-devices 4 --metadata 1.2 \
    --chunk=64K --layout=left-symmetric --size 64M --assume-clean --run \
    "${loops[@]:0:4}" >"$CURRENT_DIR/reshape-setup.log" 2>&1 || true
  wait_idle "$ARRAY"
  "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
  clear_extra_shells
  reset_map
  ensure_md_shell "$ARRAY"
  for dev in "${loops[@]:0:4}"; do
    reshape_patch "$dev" "$1" "$2" "$3" "$4" "$5"
  done
}

# 收尾只能拿上游 mdadm 做，两侧才共享同一个起点；候选在某些支上会真的把阵列起
# 来（revert 捷径），留着会污染下一族。
reshape_teardown() {
  "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
  reset_members
}

# ---------- cluster-md 位图现场（--nodes / --home-cluster，VM g168/g170–g172 两侧真值）----------
# Assemble.c:694-699 把 --update=home-cluster / --update=nodes 直接交给 write_bitmap 而跳过
# update_super1：1.2 上每个节点槽各自一份 bitmap_super（super1.c:2776-2815），0.90 的
# write_bitmap0 连 update 取值都不看（super0.c:1219-1266）。bitmap_super 不在超级块校验和
# 的覆盖范围内（calc_sb_1_csum 只加 256+max_dev*2 字节，而 bms 落在 MAX_SB_SIZE=4096 之后），
# 所以 craft 完不必重算 csum。
clu_offset() { # clu_offset <dev> <metadata>：位图超级块的字节偏移
  python3 - "$1" "$2" <<'PY'
import fcntl
import os
import struct
import sys

path, meta = sys.argv[1], sys.argv[2]
handle = os.open(path, os.O_RDONLY)
try:
    if meta == '0.90':
        # super0.c:1198 locate_bitmap0：尾部保留区（MD_RESERVED_SECTORS=128 扇区）起点再
        # +4096。块设备的 fstat().st_size 恒为 0，容量只能问内核 ioctl(BLKGETSIZE64)。
        size = struct.unpack('<Q', fcntl.ioctl(handle, 0x80081272, b'\0' * 8))[0]
        print((((size // 512) & ~127) - 128) * 512 + 4096)
    else:
        base = 0 if meta in ('1.0', '1.1') else 8 * 512
        raw = os.pread(handle, 4096, base)
        assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, \
            f"{path}@{base} 没有 1.x 超级块魔数，上一轮现场没清干净"
        super_offset = int.from_bytes(raw[144:152], 'little')
        bitmap_offset = int.from_bytes(raw[96:100], 'little', signed=True)
        # super1.c:2669 locate_bitmap1：偏移按 (super_offset + bitmap_offset) 扇区算。
        print((super_offset + bitmap_offset) * 512)
finally:
    os.close(handle)
PY
}

# 把 0 号节点槽的 bitmap_super 改成 clustered 形状，按 calc_bitmap_size 槽距把同一份头
# 复制到 nodes 个槽，数据区按调用方给的字节填（0=干净、255=脏），并清掉 nodes 之后到
# data_offset 的残留（上一轮多写的槽）。不碰超级块校验和——bms 不在 csum 覆盖范围内。
clu_craft() { # clu_craft <dev> <metadata> <nodes> <name> <version> [area_byte]
  local offset
  offset="$(clu_offset "$1" "$2")" || return 1
  python3 - "$1" "$2" "$offset" "$3" "$4" "$5" "${6:-0}" <<'PY'
import struct, sys
path, meta, off = sys.argv[1], sys.argv[2], int(sys.argv[3])
nodes, name, ver, area = int(sys.argv[4]), sys.argv[5], int(sys.argv[6]), int(sys.argv[7])
with open(path, 'rb+', buffering=0) as fh:
    base = 0 if meta in ('1.0', '1.1') else 8 * 512
    fh.seek(base)
    sup = fh.read(4096)
    data_end = int.from_bytes(sup[128:136], 'little') * 512
    fh.seek(off)
    head = bytearray(fh.read(256))
    struct.pack_into('<I', head, 68, nodes)
    raw = name.encode()
    head[72:136] = bytearray(64)
    head[72:72 + len(raw)] = raw
    struct.pack_into('<I', head, 4, ver)
    sync = struct.unpack_from('<Q', head, 40)[0]
    chunk = struct.unpack_from('<I', head, 52)[0]
    bits = (sync * 512 + chunk - 1) // chunk if chunk else 0
    stride = ((bits + 7) // 8 + 256 + 4095) // 4096 * 4096
    for i in range(nodes):
        page = bytearray([area]) * stride
        page[:256] = head
        fh.seek(off + stride * i)
        fh.write(bytes(page))
    if data_end > off + stride * nodes:
        fh.seek(off + stride * nodes)
        fh.write(bytes(data_end - (off + stride * nodes)))
PY
}

# 改 1.2 超级块的 resync_offset@208 并重算校验和，让 UOPT_NO_BITMAP 的 MaxSector
# 推回可被观测到（--assume-clean 建出来的阵列 resync 先天就是 MaxSector）。
clu_resync() { # clu_resync <dev> <metadata> <value>
  python3 - "$1" "$2" "$3" <<'PY'
import os, sys
path, meta, value = sys.argv[1], sys.argv[2], int(sys.argv[3])
base = 0 if meta in ('1.0', '1.1') else 8 * 512
with open(path, 'r+b', buffering=0) as fh:
    fh.seek(base)
    raw = bytearray(fh.read(4096))
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, f'{path}@{base} 没有 1.x 魔数'
    raw[208:216] = value.to_bytes(8, 'little')
    raw[216:220] = b'\0' * 4
    max_dev = int.from_bytes(raw[220:224], 'little')
    length = 256 + max_dev * 2
    total = 0
    for pos in range(0, length - 3, 4):
        word = 0 if pos == 216 else int.from_bytes(raw[pos:pos + 4], 'little')
        total += word
    if (length - 4) % 4 == 2:
        total += int.from_bytes(raw[length - 2:length], 'little')
    raw[216:220] = (((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF).to_bytes(4, 'little')
    fh.seek(base)
    fh.write(bytes(raw))
    os.fsync(fh.fileno())
PY
}

# 逐节点槽拍 bitmap_super 头。槽距取 locate_bitmap1 的那一步（0 号槽的 sync_size/chunksize
# 按 4096 边界上取整，super1.c:2672-2676），uuid/events/events_cleared 与脏位数都由内核
# 异步回写，不进判定；能进判定的只有 --update= 改过的那几格和“第 i 槽有没有被重写”。
clu_snap() { # clu_snap <case> <metadata> <slots> <dev...>
  local case_name="$1" metadata="$2" slots="$3"
  shift 3
  python3 - "$CURRENT_DIR/$case_name.bms" "$metadata" "$slots" "$@" <<'PY'
import fcntl
import json
import mmap
import os
import struct
import sys

output, meta, want = sys.argv[1], sys.argv[2], int(sys.argv[3])
devices = sys.argv[4:]
rows = []
for device in devices:
    try:
        handle = os.open(device, os.O_RDONLY | os.O_DIRECT)
    except OSError:
        continue
    buffer = mmap.mmap(-1, 4096)
    try:
        # O_DIRECT 要求偏移、长度与用户态缓冲区三者都对齐，所以一律拿 mmap 页做 preadv。
        def read(at):
            try:
                length = os.preadv(handle, [buffer], at)
            except OSError:
                return b''
            return buffer[:length]

        if meta == '0.90':
            size = struct.unpack('<Q', fcntl.ioctl(handle, 0x80081272, b'\0' * 8))[0]
            offset = (((size // 512) & ~127) - 128) * 512 + 4096
        else:
            block = 0 if meta in ('1.0', '1.1') else 8 * 512
            raw = read(block)
            if int.from_bytes(raw[0:4], 'little') != 0xA92B4EFC:
                continue
            offset = (int.from_bytes(raw[144:152], 'little') +
                      int.from_bytes(raw[96:100], 'little', signed=True)) * 512
        head = read(offset)
        if len(head) < 72:
            continue
        sync_size = int.from_bytes(head[40:48], 'little')
        chunksize = int.from_bytes(head[52:56], 'little')
        bits = (sync_size * 512 + chunksize - 1) // chunksize if chunksize else 0
        stride = ((bits + 7) // 8 + 256 + 4095) // 4096 * 4096
        for slot in range(want):
            record = read(offset + stride * slot)
            if len(record) < 72:
                continue
            rows.append({
                'device': device.rsplit('/', 1)[-1],
                'slot': slot,
                'stride': stride,
                'magic': hex(int.from_bytes(record[0:4], 'little')),
                'version': int.from_bytes(record[4:8], 'little'),
                'sync_size': int.from_bytes(record[40:48], 'little'),
                'state': int.from_bytes(record[48:52], 'little'),
                'chunksize': int.from_bytes(record[52:56], 'little'),
                'daemon_sleep': int.from_bytes(record[56:60], 'little'),
                'write_behind': int.from_bytes(record[60:64], 'little'),
                'sectors_reserved': int.from_bytes(record[64:68], 'little'),
                'nodes': int.from_bytes(record[68:72], 'little'),
                'cluster_name': record[72:136].split(b'\0', 1)[0].decode('utf-8', 'replace'),
            })
    finally:
        buffer.close()
        os.close(handle)
rows.sort(key=lambda row: (row['device'], row['slot']))
with open(output, 'w', encoding='utf-8') as stream:
    json.dump(rows, stream, ensure_ascii=False, indent=2, sort_keys=True)
    stream.write('\n')
PY
}

# SYSFS 族的公共换算：把内核 %pU 形态的 uuid 改成 %08x:%08x:%08x:%08x（每四个字节反一次）。
# 这是 sysfs.c:1001-1002 那句裸 `memcmp(dev->uuid, rules->uuid, sizeof(int[4]))` 的后果——上游
# 不走 same_uuid(..., st->ss->swapuuid)，比的是内核那块 int[4] 的小端内存镜像，所以能命中的
# 拼写永远是“反组”那一种：1.x 上等于 /run/mdadm/map 行，0.90 上等于 --examine 行（g179 两侧实测）。
revgroups() { # revgroups <md/uuid>
  local raw=${1//-/} out= g grp
  for g in 0 1 2 3; do
    grp=${raw:$((g * 8)):8}
    out+="${out:+:}${grp:6:2}${grp:4:2}${grp:2:2}${grp:0:2}"
  done
  printf '%s' "$out"
}

# SYSFS 装配一次：写 conf → 固定空壳 → --assemble → 立即与静置两份快照 → 停阵。
# 族内用例之间只 stop 不 reset_members，超级块要留给下一条用例复用。
sysfs_asm() { # sysfs_asm <case> <SYSFS 行...>
  local case_name="$1"
  shift
  local conf="$SUITE_TMP/$case_name.conf" line
  : >"$conf"
  for line in "$@"; do
    printf 'SYSFS %s\n' "$line" >>"$conf"
  done
  ensure_md_shell "$ARRAY"
  capture "$case_name" "$ARRAY" --assemble -c "$conf" "$ARRAY" "${loops[@]:0:3}"
  wait_idle "$ARRAY"
  snapshot_state "${case_name}-idle" "$ARRAY"
  stop_if_active "$ARRAY"
}

# 造一份集群位图现场：一律由上游建阵（两侧起点逐字节相同）、clu_craft 覆写 bms，然后停阵。
# 空壳照 inc_setup 的做法先钉住，assemble 的落点才不取决于上一轮剩了什么。
clu_setup() { # clu_setup <metadata> <bitmap> <nodes> <name> <version> [area_byte]
  local metadata="$1" bitmap="$2" nodes="$3" name="$4" version="$5" area="${6:-0}" dev
  reset_members
  "$MDADM_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata "$metadata" \
    --size 64M --assume-clean --bitmap="$bitmap" --run "${loops[@]:0:2}" \
    >"$CURRENT_DIR/clu-setup.log" 2>&1 || true
  wait_idle "$ARRAY"
  "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
  clear_extra_shells
  reset_map
  ensure_md_shell "$ARRAY"
  [[ "$nodes" == "-" ]] && return 0
  for dev in "${loops[@]:0:2}"; do
    clu_craft "$dev" "$metadata" "$nodes" "$name" "$version" "$area"
  done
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

  # 上游 util.c:351 parse_size() 的缺省单位是 KiB（只有显式 `s` 才是 512 字节扇区），
  # 且 Create.c:687-695 对未给 --size 的 RAID1 再把尺寸取整到 64 KiB；既有用例都用
  # 带后缀的 --chunk=64K 和 --size 64M，看不出这两条，必须用无后缀值钉住。
  create_array units-chunk raid5 3 --chunk 64
  stop_array units-chunk-stop
  reset_members
  capture units-doffset "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --data-offset 32 --assume-clean --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  capture units-doffset-detail "$ARRAY" --detail "$ARRAY"
  save_super units-doffset "${loops[@]:0:2}"
  cross_examine units-doffset "$OTHER_BIN" "${loops[@]:0:2}"
  stop_array units-doffset-stop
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
  # Create.c:858 的 check_raid() 只置 warn，--run（runstop==1）会跳过 Create.c:969 的 ask()
  # 直接覆盖旧超级块；候选此前先拒绝，现在两边都要建得起来。
  capture create-existing "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}"
  stop_if_active "$ARRAY"
  # 不带 --run 时 warn 会走到 ask()：stdin 是 EOF ⇒ “Continue creating array? ” 后接
  # “mdadm: create aborted.” 退 1，设备与 md124 都不许动（Create.c:969-973）。
  capture create-ask-abort "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean "${loops[0]}" "${loops[1]}"
  stop_if_active "$ARRAY"
  # 回答 y 就照常建阵（util.c:736 只看首字符），提示串同样留在 stderr 里。
  printf 'y\n' >"$CURRENT_DIR/ask-yes.in"
  CAPTURE_STDIN="$CURRENT_DIR/ask-yes.in"
  capture create-ask-yes "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean "${loops[0]}" "${loops[1]}"
  unset CAPTURE_STDIN
  wait_idle "$ARRAY"
  capture create-ask-yes-detail "$ARRAY" --detail "$ARRAY"
  stop_array create-ask-yes-stop
  # create-existing/ask 之后成员盘还带着超级块，正好用来校 --force 路径；空壳状态先钉死，
  # 否则两侧 new_array 成败不同会多打两行回退提示。
  ensure_md_shell "$ARRAY"
  capture create-force "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --force --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  save_super create-force "${loops[@]:0:2}"
  stop_array create-force-stop
  reset_members

  # 🔍-A / g178-B1 后半：成员盘被在役阵列独占时，默认元数据（不给 -e/--metadata）的
  # --create 要先跑完 Create.c:747-788 的 superlist 探测（super0 不认领 default，
  # super1.x / ddf / imsm 各打一行占用提示），才落到 Create.c:780 的兜底 open
  # 报 “cannot open” 退 2。三支提示的 verbose 门是 Create.c:764 传的 `c->verbose > 0`，
  # 所以缺 -v 只有兜底那句、-v 多三行。用上游建一台跑着的 raid1 把 loops[0] 占成
  # busy（同 inc_setup 的造盘口径，两侧起点一致），目标用不会命中的 /dev/md7（失败排在
  # create_mddev 之前，目标名不会被碰）。
  "$MDADM_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 \
    --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}" >/dev/null 2>&1
  wait_idle "$ARRAY"
  capture create-busy-quiet "$ARRAY" --create /dev/md7 --level raid1 --raid-devices 2 \
    --run --force "${loops[0]}" "${loops[2]}"
  capture create-busy-verbose "$ARRAY" --create /dev/md7 --level raid1 --raid-devices 2 \
    --run --force --verbose "${loops[0]}" "${loops[2]}"
  stop_array create-busy-holder
  reset_members

  # udev 阻塞文件的三个可观察分支：建阵成功会删（Create.c:1325）、--build 根本不建
  # （Build.c:78 传 block_udev=0）、目标节点上已有在跑的阵列时走 abort_locked 不删
  # （Create.c:1040）。
  create_array udevblock-base raid1 2
  snapshot_creating udevblock-ok
  clear_creating
  stop_array udevblock-base-stop
  reset_members
  capture udevblock-build "$ARRAY" --build "$ARRAY" --level raid1 --raid-devices 2 --run \
    "${loops[2]}" "${loops[3]}"
  snapshot_creating udevblock-build
  clear_creating
  stop_array udevblock-build-stop
  reset_members
  create_array udevblock-running-base raid1 2
  ensure_md_shell "$ARRAY"
  capture udevblock-running "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --force --run "${loops[2]}" "${loops[3]}"
  snapshot_creating udevblock-running
  clear_creating
  stop_array udevblock-running-stop
  reset_members

  # Create.c:1257：列出的子设备数（含 missing 占位）本来就 >= raid_disks，所以没给 --run
  # 也照样降级拉起，这里专门校那条启动门。必须用空盘且不带 --size：残留超级块或
  # “largest drive exceeds size” 都会先置 warn，没 --run 就只会走到 ask() 而放弃。
  capture create-missing-norun "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --assume-clean "${loops[0]}" missing
  wait_idle "$ARRAY"
  capture create-missing-norun-detail "$ARRAY" --detail "$ARRAY"
  stop_array create-missing-norun-stop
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
  # 非持久阵列的 sysfs metadata_version 是 none，上游 brief/export 的 metadata 段是空的；
  # 没有成员超级块时 export 的 MD_UUID 来自 map_by_devnm（全 0）。
  capture build-detail-brief "$ARRAY" --detail --brief "$ARRAY"
  capture build-detail-export "$ARRAY" --detail --export "$ARRAY"
  capture build-examine "" --examine "${loops[0]}"
  save_super build "${loops[@]:0:2}"
  stop_array build-stop
  capture build-test "$ARRAY" --build "$ARRAY" --level raid1 --raid-devices 2 --run --test \
    "${loops[0]}" "${loops[1]}"
  reset_members
  # Build.c 不复用 Create.c:912-936 的 pr_err，--build -v 上游不报 “size set to”，
  # 候选要限定 persistent 才打。本例钉住这一行 stderr 不出现。
  capture build-verbose "$ARRAY" --build "$ARRAY" --level raid1 --raid-devices 2 --run \
    --force --verbose "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  stop_array build-verbose-stop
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

  # --force 的 force_array()（Assemble.c:868-1010）：选盘只在主盘槽（偶数槽）里挑“事件数
  # 最大的那块落伍盘”，抬到 most_recent 写回盘上；同 vintage 的落伍盘由 add_another
  # （Assemble.c:987-1007）顺带一起抬，所以 raid5 三盘是两行、raid6 四盘是三行。级别本身
  # 就够启动的（raid1，util.c:530-535 的 avail>=1）一行都不打，落伍盘照旧不算 okcnt。
  # --force 还会把 start_partial_ok 打开（Assemble.c:1418），所以不带 --run 也启动。
  create_array force-r5-base raid5 3
  stop_array force-r5-base-stop
  set_events "${loops[0]}" 105
  set_events "${loops[1]}" 100
  set_events "${loops[2]}" 100
  capture force-r5-run "$ARRAY" --assemble "$ARRAY" --force --run "${loops[@]:0:3}"
  wait_idle "$ARRAY"
  snapshot_state force-r5-run-idle "$ARRAY"
  wait_super_events "${loops[@]:0:3}"
  save_super force-r5-run "${loops[@]:0:3}"
  stop_array force-r5-run-stop
  set_events "${loops[0]}" 105
  set_events "${loops[1]}" 100
  set_events "${loops[2]}" 100
  capture force-r5-norun "$ARRAY" --assemble "$ARRAY" --force "${loops[@]:0:3}"
  wait_idle "$ARRAY"
  snapshot_state force-r5-norun-idle "$ARRAY"
  stop_array force-r5-norun-stop
  set_events "${loops[0]}" 105
  set_events "${loops[1]}" 100
  set_events "${loops[2]}" 100
  # -q 同时压掉 forcing 行（Assemble.c:945）与 started 行（Assemble.c:1213），阵列照起。
  capture force-r5-quiet "$ARRAY" --assemble "$ARRAY" --force --run -q "${loops[@]:0:3}"
  wait_idle "$ARRAY"
  snapshot_state force-r5-quiet-idle "$ARRAY"
  stop_array force-r5-quiet-stop
  # 事件容忍度（Assemble.c:1655 的 event_margin=1）：落后一个事件的盘仍算 okcnt，所以三盘
  # raid5 整台按 “3 drives” 启动且不会打 rebuilding 行（VM g129 M1 两侧逐字 diff=0，且 stdout
  # 为空——started 行走的是 pr_err/Assemble.c:1213-1216）；落后超一个时不计 okcnt，不带 --run
  # 只报 “assembled from 1 drive”，带 --run 则由内核拒收 RUN_ARRAY（g129 M2/M3 两侧 diff=0）。
  # 绝对事件数同时把 “from N up to M” 与两侧起点钉死。
  set_events "${loops[0]}" 101
  set_events "${loops[1]}" 100
  set_events "${loops[2]}" 100
  capture marg-r5-run "$ARRAY" --assemble "$ARRAY" --run "${loops[@]:0:3}"
  wait_idle "$ARRAY"
  snapshot_state marg-r5-run-idle "$ARRAY"
  save_super marg-r5-run "${loops[@]:0:3}"
  stop_array marg-r5-run-stop
  set_events "${loops[0]}" 106
  set_events "${loops[1]}" 100
  set_events "${loops[2]}" 100
  capture marg-r5-norun "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:3}"
  stop_if_active "$ARRAY"
  set_events "${loops[0]}" 106
  set_events "${loops[1]}" 100
  set_events "${loops[2]}" 100
  capture marg-r5-behind-run "$ARRAY" --assemble "$ARRAY" --run "${loops[@]:0:3}"
  stop_if_active "$ARRAY"
  reset_members

  create_array force-r6-base raid6 4
  stop_array force-r6-base-stop
  set_events "${loops[0]}" 105
  for index in 1 2 3; do set_events "${loops[$index]}" 100; done
  capture force-r6-run "$ARRAY" --assemble "$ARRAY" --force --run "${loops[@]:0:4}"
  wait_idle "$ARRAY"
  snapshot_state force-r6-run-idle "$ARRAY"
  stop_array force-r6-run-stop
  reset_members

  # Assemble.c:1274-1285：raid6 + 恰好缺一台 + 这一轮 force 真抬成过盘（was_forced），
  # RUN_ARRAY 之后上游写 sync_action=repair——缺的那台留下的奇偶不可信，整条带要重算。
  # 齐盘 force（上面 force-r6-run）和 raid5 缺盘 force 都不进这条链（VM g119 R1/R3/R4 两侧
  # 实测：R1 repair、R3/R4 idle），三个条件由 R1/force-r6-run/force-r5-run 三例分别钉住。
  # .recovery 才是这条链的判定点：repair 落在 RUN_ARRAY 之后、内核 sync_work 把线程起来
  # 之前才算得进去（action_store 在 MD_RECOVERY_RUNNING 已置时直接返 -EBUSY，md.c:5152-5227，
  # 上游不重试也不看返回值），所以 idle 快照两侧的 sync_action 都该是 idle，不能拿它判这条链。
  create_array force-r6d-base raid6 4
  stop_array force-r6d-base-stop
  set_events "${loops[0]}" 105
  for index in 1 2 3; do set_events "${loops[$index]}" 100; done
  capture force-r6d-run "$ARRAY" --assemble "$ARRAY" --force --run "${loops[@]:0:3}"
  observe_action force-r6d-run "$ARRAY" repair
  wait_idle "$ARRAY"
  snapshot_state force-r6d-run-idle "$ARRAY"
  stop_array force-r6d-run-stop
  reset_members

  create_array force-r1-base raid1 2
  stop_array force-r1-base-stop
  set_events "${loops[0]}" 105
  set_events "${loops[1]}" 100
  capture force-r1-run "$ARRAY" --assemble "$ARRAY" --force --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  snapshot_state force-r1-run-idle "$ARRAY"
  stop_array force-r1-run-stop
  reset_members

  # raid0 没有冗余：force 只能抬“在场的落伍盘”，缺的那台压根不在 devlist 里，avail 永远
  # 凑不齐 → 门过不了但 start_partial_ok 已开，RUN_ARRAY 由内核 EINVAL 拒收，
  # Assemble.c:1293 的补句随之打出（与不带 --force 的 --run 同构）。
  create_array force-r0-base raid0 3
  stop_array force-r0-base-stop
  capture force-r0-missing-run "$ARRAY" --assemble "$ARRAY" --force --run "${loops[@]:0:2}"
  stop_if_active "$ARRAY"
  reset_members

  # Manage.c:191-227 的独占门（VM g124 U1/U2/U3）：Manage_stop 先 close(fd) 再重开
  # O_RDONLY|O_EXCL，能挡住它的只有内核的 bd_claim 类持有者（挂载的文件系统）——普通
  # O_RDONLY 与 O_RDONLY|O_EXCL 的后台持有者两侧都挡得住（g122/g123）。抢不到时上游只打
  # “Cannot get exclusive access …” rc=1：STOP_ARRAY 不下发、map 条目保留、阵列照旧
  # active；--quiet 时全静默但退出码不变。卸掉之后重停即成功。
  create_array stopbusy-base raid1 2
  stop_array stopbusy-base-stop
  capture stopbusy-assemble "$ARRAY" --assemble "$ARRAY" --run "${loops[@]:0:2}"
  mkfs.ext4 -q -F -m 0 "$ARRAY" >"$CURRENT_DIR/stopbusy-mkfs.log" 2>&1 ||
    fail "stopbusy：mkfs.ext4 失败"
  mkdir -p /mnt/raidman-parity
  mount "$ARRAY" /mnt/raidman-parity || fail "stopbusy：挂载 parity 阵列失败"
  capture stopbusy-stop "$ARRAY" --stop "$ARRAY"
  snapshot_map stopbusy-map
  capture stopbusy-stop-quiet "$ARRAY" --stop --quiet "$ARRAY"
  capture stopbusy-manage "$ARRAY" --manage "$ARRAY" --stop
  umount /mnt/raidman-parity || fail "stopbusy：卸载 parity 阵列失败"
  capture stopbusy-release "$ARRAY" --stop "$ARRAY"
  reset_members

  # uuid.c:29 same_uuid() 的 0.90 分支：super0.c 的 supertype 没写 swapuuid（缺省 0），
  # Assemble.c:142 走逐字相等 —— 只有 --examine 打的那套 %08x 拼写认得回来；sysfs 的
  # md/uuid 是四个字的主机内存序（每组反一次），上游判 “has wrong uuid”。
  capture m90-uuid-base "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 0.90 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  local m90_sysfs_uuid m90_super_uuid
  m90_sysfs_uuid="$(cat /sys/block/md124/md/uuid)"
  m90_super_uuid="$("$MDADM_BIN" --examine "${loops[0]}" | sed -n 's/^ *UUID : \([^ ]*\).*/\1/p' | head -1)"
  stop_array m90-uuid-base-stop
  ensure_md_shell "$ARRAY"
  capture m90-uuid-sysfs "$ARRAY" --assemble "$ARRAY" --run --uuid "$m90_sysfs_uuid" \
    "${loops[0]}" "${loops[1]}"
  stop_if_active "$ARRAY"
  ensure_md_shell "$ARRAY"
  capture m90-uuid-super "$ARRAY" --assemble "$ARRAY" --run --uuid "$m90_super_uuid" \
    "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  snapshot_state m90-uuid-super-idle "$ARRAY"
  stop_array m90-uuid-super-stop
  reset_members

  # scan_assemble（mdadm.c:1701-1782）：带身份的 ARRAY 行走 Assemble(a->devname, a, NULL)，
  # 一次只装那一台、cnt++ 所以不进自动装配分支；devices= 是 ident 的硬过滤
  # （Assemble.c:243-251 的 “is not one of”，它不标 used，下一轮还会重打）；<ignore> 行
  # 连 cnt 都不加（mdadm.c:1712-1713）；一台都没装成退 2（Assemble.c:1461）。
  create_array scanconf-base raid1 2
  local scanconf_uuid
  scanconf_uuid="$(cat /sys/block/md124/md/uuid)"
  stop_array scanconf-base-stop
  reset_members
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nDEVICE %s\nARRAY /dev/md124 uuid=%s\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" "${loops[3]}" "$scanconf_uuid" \
    >"$SUITE_TMP/scan-uuid.conf"
  ensure_md_shell "$ARRAY"
  capture scanconf-uuid "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scan-uuid.conf"
  wait_idle "$ARRAY"
  snapshot_state scanconf-uuid-idle "$ARRAY"
  stop_array scanconf-uuid-stop
  reset_members
  # 只列前两块盘：后两块既不在 devices= 里也没超级块，先被 ident 过滤挡下。
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nDEVICE %s\nARRAY /dev/md124 devices=%s,%s\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" "${loops[3]}" "${loops[0]}" "${loops[1]}" \
    >"$SUITE_TMP/scan-filter.conf"
  ensure_md_shell "$ARRAY"
  capture scanconf-devices "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scan-filter.conf"
  wait_idle "$ARRAY"
  snapshot_state scanconf-devices-idle "$ARRAY"
  stop_array scanconf-devices-stop
  reset_members
  # <ignore> 在前、真身份在后：只装第二行那一台，且 cnt=1 让它不进自动装配的 do-while。
  printf 'DEVICE %s\nDEVICE %s\nARRAY <ignore> uuid=%s\nARRAY /dev/md124 uuid=%s\n' \
    "${loops[0]}" "${loops[1]}" "$scanconf_uuid" "$scanconf_uuid" \
    >"$SUITE_TMP/scan-ignore.conf"
  ensure_md_shell "$ARRAY"
  capture scanconf-ignore "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scan-ignore.conf"
  wait_idle "$ARRAY"
  snapshot_state scanconf-ignore-idle "$ARRAY"
  stop_array scanconf-ignore-stop
  reset_members
  # 身份对不上任何盘：ARRAY 行照样占一次 cnt，所以收尾不会打 “No arrays found …”。
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nDEVICE %s\nARRAY /dev/md124 uuid=11111111:22222222:33333333:44444444\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" "${loops[3]}" \
    >"$SUITE_TMP/scan-miss.conf"
  ensure_md_shell "$ARRAY"
  capture scanconf-miss "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scan-miss.conf"
  stop_array scanconf-miss-stop
  reset_members

  # ---------- POLICY 行的 auto= 也进 AUTO 门（Assemble.c:312-319）----------
  # 取证脚本 .state/vm-g86.sh / .state/vm-g87.sh 的上游实测：autoline()→policy_add() 与
  # policyline() 往同一条 config_rules 里头插（config.c:852-859、policy.c:479-503），AUTO
  # 与 POLICY 的 auto= 因此在同一份清单里被 conf_test_metadata 扫（config.c:1166-1190）：
  # yes 立即放行、homehost 优先于 no，规则先后不影响结果。两个方向都要钉住：
  #   - conf 里没有 AUTO 行时，load_conffile() 末尾无条件补跑 autoline("AUTO")
  #     （config.c:1029-1034），四个版本全给 auto=yes → 单写 POLICY auto=no 压不动它；
  #   - 写过 AUTO 行后 auto_seen 已置位（config.c:745-748），POLICY auto=yes 能把 AUTO 的
  #     no 反过来放行，前提是 pol_match（policy.c:260-298）真命中这台设备：type= 看
  #     /sys/dev/block/M:m/partition，path= 只在写过 path= 时才去扫 /dev/disk/by-path 而且
  #     比的是裸符号链接名；metadata= 走 pol_new 的 strcmp 归一（policy.c:43-60），不认的
  #     值报一句后把规则钉在 “unknown”，等于没写。
  # 门文案受 report_mismatch 管（Assemble.c:205），conf 来的设备 inargv=0 → 只有 -v 才说。
  # 这一批与 scanconf-* 的区别是成员盘不能 reset_members：门只作用在能读出超级块的盘上。
  create_array scanpol-base raid1 2
  stop_array scanpol-base-stop
  # 只有 POLICY auto=no：隐式 AUTO 行的 yes 短路，盘照样装配（g86 的核心发现）。
  printf 'DEVICE %s\nDEVICE %s\nPOLICY type=disk auto=no\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-implicit.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-implicit-yes "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-implicit.conf"
  stop_array scanpol-implicit-stop
  # AUTO -1.x 单独存在是拦住的（scanpol-baseline），叠上命中的 POLICY auto=yes 又放行。
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-baseline.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-autoblocked "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-baseline.conf"
  stop_if_active "$ARRAY"
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-yes.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-yes-override "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-yes.conf"
  wait_idle "$ARRAY"
  stop_array scanpol-yes-stop
  # type=part 对整盘不命中（pol_match 的 typeok 停在 -1），整行作废 → 仍然拦住。
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY type=part auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-part.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-part-miss "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-part.conf"
  stop_if_active "$ARRAY"
  # 写过 path= 就置 config_rules_has_path，但 loop 盘在 /dev/disk/by-path 里没有条目，
  # 整行匹配不上 → 照样拦住。
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY path=/dev/disk/by-path/pci-99 auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-path.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-path-miss "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-path.conf"
  stop_if_active "$ARRAY"
  # metadata=9.9 认不出来：报一句 “ignoring rule”，规则钉在 unknown 上 → 还是拦住。
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY metadata=9.9 type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-badmeta.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-bad-meta "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-badmeta.conf"
  stop_if_active "$ARRAY"
  # prev 是按指针去重的（policy.c:62-68）：两条同文本的规则各报一句。
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY metadata=9.9 type=disk auto=yes\nPOLICY metadata=9.9 type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-badmeta2.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-bad-meta-dup "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-badmeta2.conf"
  stop_if_active "$ARRAY"
  # metadata=1.2 归一到 superlist 的 “1.x”（policy.c:50-56 的四个数字写法）→ 放行；
  # 注意归一是 strcmp，`metadata=IMSM` 这种大小写变体算不认识（与 AUTO 行不同）。
  printf 'DEVICE %s\nDEVICE %s\nAUTO -all\nPOLICY metadata=1.2 type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/scanpol-alias.conf"
  ensure_md_shell "$ARRAY"
  capture scanpol-meta-alias "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/scanpol-alias.conf"
  wait_idle "$ARRAY"
  stop_array scanpol-alias-stop
  reset_members

  # ---------- mdadm.c:757 的 --update=byteorder × --metadata argv 顺序依赖 ----------
  # 上游在 getopt 单遍循环的 case 'U' 处读 c.metadata，只在 `-e`/`--metadata` 令牌先于本条
  # `-U` 被解析时才置位，所以这条互斥退 2 是 argv 顺序相关的（VM g177 两侧实测）：
  # metadata 在前 → 退 2 “must not set metadata type with --update=byteorder.”；
  # byteorder 在前 → 放行到运行期的 --scan 门，退 1 “--update not meaningful with a --scan
  # assembly.”。配 --scan 时两道门都排在设备扫描之前，无副作用。
  capture assemble-byteorder-meta-first "$ARRAY" --assemble --metadata=1.2 --update=byteorder --scan
  capture assemble-byteorder-first "$ARRAY" --assemble --update=byteorder --metadata=1.2 --scan

  # ---------- sysfs.c:1041-1101 解析 + 989-1015 消费（唯一可达点 Assemble.c:1212）----------
  # 消费侧挂在 start_array 里 RUN_ARRAY 成功、reopen_mddev() 之后、“has been started” 之前，
  # 所以用例形态是“SYSFS 行 + 一次真装配”，看 pr_err 的位置、两份头插的遍历序、属性是否真写进去。
  # 命中一律用 uuid= 驱动：上游 name= 比的是命令行那串 mddev（Assemble.c:1909 原样下传），而
  # sysfsline 又要求 name= 必须 /dev/md/ 开头（sysfs.c:1047-1057），harness 全用数字名 `/dev/md124`，
  # 两者永远比不上——这条限制本身是要留档的上游行为，见 sysfs-name-miss。具名阵列的 name= 命中
  # 路径（含 pr_err 相对启动提示的次序）由 .state/vm-g179-sysfs.sh 取证，VM 上十个用例全 SAME。
  local sysfs_uuid sysfs_rev
  create_array sysfs-base raid5 3 --chunk=64K
  sysfs_uuid="$(cat "/sys/block/${ARRAY#/dev/}/md/uuid")"
  sysfs_rev="$(revgroups "$sysfs_uuid")"
  stop_array sysfs-base-stop
  # 内核 %pU 原样（正组）匹配不上，反组才匹配：裸 memcmp 的端序方向。
  sysfs_asm sysfs-uuid-kern "uuid=$sysfs_uuid nosuchattr=7"
  sysfs_asm sysfs-uuid-rev "uuid=$sysfs_rev nosuchattr=7"
  # 真写：过得了 sysfs_rules_apply_check（sysfs.c:951-987 realpath 纯字节前缀）就交给
  # sysfs_set_str 落地，静置快照里 stripe_cache_size 应当被改成 8192。
  sysfs_asm sysfs-write "uuid=$sysfs_rev stripe_cache_size=8192"
  # 两条规则 × 行内两个词：规则表与属性表都是头插（sysfs.c:1087-1088/1099-1100），
  # 所以 pr_err 序是文件倒序 + 词序倒序，即 c、a、b。
  sysfs_asm sysfs-order "uuid=$sysfs_rev b=2 a=1" "uuid=$sysfs_rev c=3"
  # 过了 check 但内核拒绝写的属性在 4.3 是静默的：sysfs_set_str 的失败只进 dprintf
  # （sysfs.c:474-477），而 mdadm.h:1877-1878 在非 DEBUG 编译下把 dprintf 编成空语句；
  # 4.5 才换成真报错。这一条同时用来确认基线确实是 4.3。
  sysfs_asm sysfs-ro "uuid=$sysfs_rev array_state=readonly"
  sysfs_asm sysfs-name-miss "name=/dev/md/parity nosuchattr=7"
  # 有身份没属性 → 整条规则空转；有属性没身份 → 整行作废（sysfs.c:1093-1098）。
  sysfs_asm sysfs-identity "uuid=$sysfs_rev"
  # 解析侧六条告警走的是 conf 读取路径，不需要真阵列；目标给一个不存在的具名阵列，
  # 告警必须排在任何装配尝试之前（主机与 g179 实测同位置）。
  local sysfsp_conf="$SUITE_TMP/sysfs-parse.conf"
  {
    printf 'SYSFS name=relative x=1\n'
    printf 'SYSFS name=/dev/md/a name=/dev/md/b x=1\n'
    printf 'SYSFS uuid=zz x=1\n'
    printf 'SYSFS name=/dev/md/c noequals x=1\n'
    printf 'SYSFS name=/dev/md/d empty= x=1\n'
    printf 'SYSFS uuid=00000000:00000000:00000000:00000000 x=1\n'
    printf 'SYSFS x=1\n'
  } >"$sysfsp_conf"
  capture sysfs-parse-warn "$ARRAY" --assemble -c "$sysfsp_conf" /dev/md/sysfs-nonexistent "${loops[@]:0:3}"
  reset_members

  # ---------- policy.c:463-928 POLICY 行 → --udev-rules ----------
  # 取证脚本 .state/vm-g85.sh 的上游实测：Write_rules() 自己不读配置，能不能出规则
  # 取决于 mdadm.c:1329-1330 那道 --homehost 门；规则序是文件倒序（policyline 头插）、
  # action 门是 map_act(...)>=4（未知值 act_err=6 反而过）、同 path 只留链表上第一条、
  # PART-POLICY 强制 ENV{DEVTYPE}=="part"、write_rule 的 char line[1024] 截到 1022 字节
  # 并吃掉行尾换行（下一条接在同一行）。注意 -c 不设置模式，必须写在 --udev-rules 后。
  local policy_conf="$SUITE_TMP/policy.conf"
  {
    printf 'POLICY action=spare-same-slot path=/dev/disk/by-path/pci-1\n'
    printf 'POLICY action=force-spare path=/dev/disk/by-path/pci-2 type=disk\n'
    printf 'POLICY action=include path=/dev/disk/by-path/pci-3\n'
    printf 'POLICY action=spare path=/dev/disk/by-path/pci-4\n'
    printf 'POLICY action=bogus path=/dev/disk/by-path/pci-5\n'
    printf 'POLICY path=/dev/disk/by-path/pci-6\n'
    printf 'POLICY action=force-spare\n'
    printf 'POLICY action=force-spare path=/dev/disk/by-path/pci-2\n'
    printf 'PART-POLICY action=force-spare path=/dev/disk/by-path/pci-7\n'
    printf 'PART-POLICY action=force-spare path=/dev/disk/by-path/pci-1\n'
    printf 'POLICY action=FORCE-SPARE path=/dev/disk/by-path/pci-8\n'
    printf 'POLICY metadata=9.9 domain=local auto=+md path=/dev/disk/by-path/pci-9\n'
    printf 'POLICY junk=1 action=force-spare path=/dev/disk/by-path/pci-10\n'
    printf 'POLICY action=force-spare path=/dev/disk/by-path/pci-A path=/dev/disk/by-path/pci-B\n'
    printf 'PART-POLICY action=force-spare type=disk path=/dev/disk/by-path/pci-C\n'
    printf 'POLICY action=force-spare path=/dev/disk/by-path/%s\n' "$(printf 'a%.0s' $(seq 1 1200))"
  } >"$policy_conf"
  capture urules-stdout "" --udev-rules -c "$policy_conf"
  # 给了 --homehost=<值>/<ignore> 时 mdadm.c:1329 不成立 → 配置根本没解析，只剩模板头。
  capture urules-homehost "" --udev-rules --homehost=parityhost -c "$policy_conf"
  capture urules-ignore "" --udev-rules --homehost='<ignore>' -c "$policy_conf"
  capture urules-none "" --udev-rules -c none
  capture urules-missing-conf "" --udev-rules -c "$SUITE_TMP/no-such.conf"
  capture urules-file "" --udev-rules="$SUITE_TMP/ur.rules" -c "$policy_conf"
  snapshot_rules urules-file "$SUITE_TMP/ur.rules"
  # 第二个文件名在解析期就被忽略（mdadm.c:1027-1031）；creat 失败只退 1、没有文案。
  capture urules-twice "" --udev-rules="$SUITE_TMP/ur1.rules" \
    --udev-rules="$SUITE_TMP/ur2.rules" -c "$policy_conf"
  snapshot_rules urules-twice "$SUITE_TMP/ur1.rules" "$SUITE_TMP/ur2.rules"
  capture urules-creat-fail "" --udev-rules="$SUITE_TMP/no-dir/ur.rules" -c "$policy_conf"
  # 有设备名时不进 Write_rules，走 misc_list（mdadm.c:1932-1935 的 open_mddev）。
  capture urules-device "" --udev-rules /dev/raidman-urules-none -c "$policy_conf"
  rm -rf "$policy_conf"

  # ---------- Incremental.c:76-644 --incremental <dev> ----------
  # 取证脚本 .state/vm-g79.sh（A 前置门 / B raid1 5a+5b / C raid5 逐盘 / D conf 门 /
  # E 0.90 / F 异 homehost / G 边角）已确认这些路径两侧逐字一致。两类组合不进用例：
  # 显式 -e/--metadata 会让上游 4.3 在 mdadm.c:1693-1696 把 Incremental 已经 free_super
  # 过的 ss 再 free 一次（SIGSEGV，rc=139），拿它当基线没有意义；--metadata=imsm 属
  # external metadata 缺口。create_mddev 的 “Fail to create … fallback to creation via
  # node” 那两行依赖 new_array 写 EEXIST，inc_setup 已经把空壳状态固定住。
  reset_map
  capture inc-missing "" --incremental /dev/raidman-no-such-dev
  capture inc-nonblock "" --incremental -v /dev/null
  capture inc-image "" --incremental -v "$tmp/disk-1.img"
  capture inc-nosb "" --incremental -v "${loops[0]}"
  capture inc-nosb-quiet "" --incremental -q "${loops[0]}"
  # mdadm.c:1649-1687 的三条 --scan 前置门 + 无设备，全是解析期文案。
  capture inc-nodev "" --incremental
  capture inc-scan-norun "" --incremental --scan
  capture inc-scan-fail "" --incremental --scan --run --fail
  capture inc-scan-dev "" --incremental --scan --run "${loops[0]}"
  # 上游 mdadm 4.3 在 Incremental.c 的 --run --scan 分支持续因 mdstat 未初始化而
  # SIGSEGV（rc=139），候选保持 rc=0 静默不跟随；登记为 PARITY-UPSTREAM-CRASH。
  capture inc-run-scan-known "" --incremental --run --scan
  # Incremental.c:118 must_be_container()（util.c:1416-1431）：size=0 的 md 空壳算
  # 容器，但不是可识别的容器 → Incremental.c:143，无 verbose 门。
  ensure_md_shell /dev/md127
  if [[ -f /sys/block/md127/dev ]]; then
    [[ -b /dev/md127 ]] || mknod /dev/md127 b 9 "$(cut -d: -f2 /sys/block/md127/dev)" || true
    capture inc-shell "" --incremental -v /dev/md127
    "$MDADM_BIN" --stop /dev/md127 >/dev/null 2>&1 || true
    rm -f /dev/md127
  fi

  inc_setup raid1 2 1.2
  capture_inc inc1-5a "$ARRAY" --incremental -v "${loops[0]}"
  capture_inc inc1-5b "$ARRAY" --incremental -v "${loops[1]}"
  # 对运行中的阵列本身跑 --incremental：md 设备读不出超级块（g79 G6）。
  capture_inc inc1-self "$ARRAY" --incremental -v "$ARRAY"

  inc_setup raid1 2 1.2
  capture_inc inc2-run5a "$ARRAY" --incremental --run -v "${loops[0]}"
  capture_inc inc2-notadding "$ARRAY" --incremental -v "${loops[1]}"
  capture_inc inc2-run5b "$ARRAY" --incremental --run -v "${loops[1]}"
  capture_inc inc2-busy "$ARRAY" --incremental -v "${loops[0]}"

  inc_setup raid1 2 1.2
  capture_inc inc3-plain "$ARRAY" --incremental "${loops[0]}"
  # IncrementalScan（Incremental.c:1308-1423）只遍历 map，把没跑起来的条目逐个拉起；
  # --build 阵列那种 metadata="none" 的条目要跳过。
  capture_inc inc3-scanrun "$ARRAY" --incremental --scan --run -v

  inc_setup raid1 2 1.2
  capture_inc inc4-vv "$ARRAY" --incremental -vv "${loops[0]}"

  inc_setup raid1 2 1.2
  capture_inc inc5-export "$ARRAY" --incremental --export -v "${loops[0]}"

  inc_setup raid1 2 1.2
  capture_inc inc6-exportrun "$ARRAY" --incremental --export --run "${loops[0]}"

  # raid5：util.c:510 enough() 要求 clean 时 raid_disks-1 块，所以第二块盘仍是
  # “not enough to start safely”，第三块才走 RUN_ARRAY。
  inc_setup raid5 3 1.2
  capture_inc inc7-5a "$ARRAY" --incremental -v "${loops[0]}"
  capture_inc inc7-5b "$ARRAY" --incremental -v "${loops[1]}"
  capture_inc inc7-5c "$ARRAY" --incremental -v "${loops[2]}"

  # D 组：mdadm.conf 门。DEVICE 行不含该盘 → “not permitted by mdadm.conf.”；
  # <ignore> 行 → “explicitly ignored”，两处都退 1。
  inc_setup raid1 2 1.2
  local inc_uuid
  inc_uuid="$($MDADM_BIN --examine "${loops[0]}" | awk '/Array UUID/ {print $4}')"
  printf 'DEVICE %s\n' "${loops[1]}" >"$SUITE_TMP/inc-dev.conf"
  capture incconf-dev "" --incremental -v -c "$SUITE_TMP/inc-dev.conf" "${loops[0]}"
  printf 'DEVICE %s\nDEVICE %s\nARRAY <ignore> uuid=%s\n' \
    "${loops[0]}" "${loops[1]}" "$inc_uuid" >"$SUITE_TMP/inc-ignore.conf"
  capture incconf-ignore "" --incremental -v -c "$SUITE_TMP/inc-ignore.conf" "${loops[0]}"
  # config.c:1310-1320：两条 ARRAY 行都命中，消息按 mddevlist 的文件序给名字，rv=2。
  printf 'DEVICE %s\nDEVICE %s\nARRAY /dev/md254 uuid=%s\nARRAY /dev/md255 uuid=%s\n' \
    "${loops[0]}" "${loops[1]}" "$inc_uuid" "$inc_uuid" >"$SUITE_TMP/inc-dup.conf"
  capture incconf-dup "" --incremental -v -c "$SUITE_TMP/inc-dup.conf" "${loops[0]}"
  # ARRAY 行给定名字 → 5a 建成 /dev/md126；AUTO -1.x 那句要 verbose>=1 才说（225 行）。
  printf 'DEVICE %s\nDEVICE %s\nARRAY /dev/md126 uuid=%s\n' \
    "${loops[0]}" "${loops[1]}" "$inc_uuid" >"$SUITE_TMP/inc-one.conf"
  ensure_md_shell "$ARRAY2"
  capture_inc incconf-one "$ARRAY2" --incremental -v -c "$SUITE_TMP/inc-one.conf" "${loops[0]}"
  printf 'AUTO -1.x\n' >"$SUITE_TMP/inc-auto.conf"
  capture_inc incconf-auto "$ARRAY2" --incremental -v -c "$SUITE_TMP/inc-auto.conf" "${loops[0]}"
  capture_inc incconf-auto-quiet "$ARRAY2" --incremental -c "$SUITE_TMP/inc-auto.conf" "${loops[0]}"

  # ---------- Incremental.c:171/225-229：disk_policy 的 auto= 门 ----------
  # incremental 在认超级块之前就算 disk_policy（171 行），所以 `metadata=… unrecognised`
  # 那句 pr_err 早于 “no recognisable superblock”；门本身在 225-229，文案要 verbose>=1。
  # 与 scan 侧共用 pol_match/pol_new 的同一套语义（上面的 scanpol-* 注释），但这里必须
  # 带 DEVICE 行，否则先被 conf_test_dev 拦住，测不到门。
  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nPOLICY type=disk auto=no\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-implicit.conf"
  capture_inc incpol-implicit-yes "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-implicit.conf" "${loops[0]}"

  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-baseline.conf"
  capture_inc incpol-autoblocked "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-baseline.conf" "${loops[0]}"
  capture_inc incpol-autoblocked-quiet "$ARRAY" --incremental -c "$SUITE_TMP/incpol-baseline.conf" "${loops[0]}"

  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-yes.conf"
  capture_inc incpol-yes-override "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-yes.conf" "${loops[0]}"

  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY type=part auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-part.conf"
  capture_inc incpol-part-miss "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-part.conf" "${loops[0]}"

  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY path=/dev/disk/by-path/pci-99 auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-path.conf"
  capture_inc incpol-path-miss "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-path.conf" "${loops[0]}"

  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY metadata=9.9 type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-badmeta.conf"
  capture_inc incpol-bad-meta "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-badmeta.conf" "${loops[0]}"

  # prev 按指针去重（policy.c:62-68）：两条同文本规则各报一句；同一条规则被同一设备
  # 扫掠多次（门一次 + loop: 一次）只报一句。
  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -1.x\nPOLICY metadata=9.9 type=disk auto=yes\nPOLICY metadata=9.9 type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-badmeta2.conf"
  capture_inc incpol-bad-meta-dup "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-badmeta2.conf" "${loops[0]}"

  # metadata=0.90 的规则只钉住 super0：碰到 1.2 阵列不算命中，仍然拦住。
  inc_setup raid1 2 1.2
  printf 'DEVICE %s\nDEVICE %s\nAUTO -all\nPOLICY metadata=0.90 type=disk auto=yes\n' \
    "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/incpol-90.conf"
  capture_inc incpol-scope-12 "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-90.conf" "${loops[0]}"
  # 同一份规则碰到真正的 0.90 阵列就放行，门文案里的版本名是 superlist 的 “0.90”。
  inc_setup raid1 2 0.90
  capture_inc incpol-scope-90 "$ARRAY" --incremental -v -c "$SUITE_TMP/incpol-90.conf" "${loops[0]}"
  reset_members
  
  # ---------- Incremental.c:1234/836 domain= 门族 (incdom-*) ----------
  # array_try_spare 需要目标阵列 **正在运行** 且 map 里有行；而 inc_setup 建完就停，
  # 所以这一族单独走 inodom_run：建→fail→remove→保持降级运行，建完即拆。
  # by-path 符号链接令 POLICY path= 匹配到阵列成员（阵列域集来自 devid_policy(L0)），
  # 也匹配到备用盘候选（备用盘域集来自 disk_policy(L2)）。
  # g153/g154 实测文案族：added…as spare / not bare / repair(静默) / 无 path 规则(静默) /
  # 无 by-path 链接(静默) / compatible domain。
  inodom_run() { # inodom_run <metadata>：建降级运行阵列，符号链接就绪，L2 保持 bare
    reset_members
    # 尾 4KiB 归零：0.90 超级块在尾，wipefs 只清 magic 不清整个 4KiB，is_bare 可能误判
    local tail=$(( 256 * 1024 * 2 - 8 ))  # 256 MiB 在 sectors - 8
    for loop in "${loops[0]}" "${loops[1]}" "${loops[2]}"; do
      dd if=/dev/zero of="$loop" bs=512 count=8 seek="$tail" conv=notrunc status=none
    done
    "$MDADM_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 \
      --metadata "$1" --size 64M --assume-clean --run \
      "${loops[0]}" "${loops[1]}" >"$CURRENT_DIR/inodom-setup.log" 2>&1 || true
    wait_idle "$ARRAY"
    "$MDADM_BIN" --manage "$ARRAY" --fail "${loops[1]}" \
      >>"$CURRENT_DIR/inodom-setup.log" 2>&1 || true
    "$MDADM_BIN" --manage "$ARRAY" --remove "${loops[1]}" \
      >>"$CURRENT_DIR/inodom-setup.log" 2>&1 || true
    wait_idle "$ARRAY"
    ln -sf "${loops[0]}" /dev/disk/by-path/inodom-mem-0 2>/dev/null
    ln -sf "${loops[2]}" /dev/disk/by-path/inodom-bare-0 2>/dev/null
    sync
  }
  inodom_teardown() {
    "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
    rm -f /dev/disk/by-path/inodom-mem-0 /dev/disk/by-path/inodom-bare-0 \
      /dev/disk/by-path/inodom-small-0
    reset_map
  }
  
  # 域匹配 + bare → 应成功加 spare，文案 "added ... as spare for ..."
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare domain=A\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-match.conf"
  capture_inc inodom-match "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-match.conf" "${loops[2]}"
  inodom_teardown
  
  # 域不符（备盘 domain=B，阵列成员 domain=A）→ "not in a compatible domain"
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare domain=B\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-mis.conf"
  capture_inc inodom-mismatch "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-mis.conf" "${loops[2]}"
  inodom_teardown
  
  # 备盘首 4K 有数据 → 不 bare，无 cookie → "is not bare, so not considering as a spare"
  inodom_run 1.2
  printf 'DATA' | dd of="${loops[2]}" bs=1 count=4 conv=notrunc status=none
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare domain=A\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-nb.conf"
  capture_inc inodom-notbare "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-nb.conf" "${loops[2]}"
  inodom_teardown
  
  # action=repair（非 spare）+ domain=A → policy_action_allows(act_spare) 假 → 静默 return 1
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=repair domain=A\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-rep.conf"
  capture_inc inodom-repair "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-rep.conf" "${loops[2]}"
  inodom_teardown
  
  # 上面 1412-1416 行已经记过：显式 -e/--metadata 撞上 “认不出 RAID 超级块” 那一支时，
  # Incremental.c:193 的 free(st) 与 mdadm.c:1691-1694 的 free_super()+free() 是同一块内存，
  # 上游必崩（g153 Q3/g154 A5、A6 三次实测都是 rc=139，文案倒是先打完了）。所以这一族
  # 不建带 -e 的用例，“metadata type doesn't match” 那句只留在取证记录里。
  # 0.90 阵列 + 域不符（不给 -e）：st==NULL 时 Incremental.c:901-921 要拿 sysfs 的
  # text_version 反推 st2（superlist 里 super0 的 match_metadata_desc 才认 "0.90"），再按
  # 那个版本名重问 action 门、进域门。这一支不碰写侧，两侧逐字全等。
  inodom_run 0.90
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare domain=B\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-90mis.conf"
  capture_inc inodom-90-domain "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-90mis.conf" "${loops[2]}"
  inodom_teardown

  # 0.90 阵列 + 域匹配（g154 A4 → g180/g181）：门全过，最后要 Manage_subdevs 真把盘加进去
  # 才有 “added … as spare for md124”。写侧已按上游落码：样本取自槽位号最小那块 SYNC 盘上
  # 的超级块（Manage.c:742-766），add_to_super0（super0.c:839-866）只改 disks[number] 五个字
  # + this_disk + sb_csum，不抬计数也不抬 events，再由 write_init_super0（super0.c:921-949）
  # 整块 4096 字节回写。域门本身仍由上面那条 inodom-90-domain 逐字钉住。
  inodom_run 0.90
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare domain=A\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-90.conf"
  capture_inc inodom-90 "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-90.conf" "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state inodom-90-idle "$ARRAY"
  save_super0 inodom-90 "${loops[@]:0:3}"
  inodom_teardown

  # 同一条链的直给版：--manage --add 走完整写侧。盘表取的是内核收敛后的形状——mdadm 写
  # 的那份只是中间态（g181 的 O_DIRECT 轮询实测：刚落盘 L3 上仍是样本的 nr_disks=1/
  # working=1/spare=0，几百毫秒后就被内核 md_update_sb 抬到 nr=3/working=3/spare=2），
  # 所以比对排在 wait_idle 之后。-idle.state 顺手钉住 sysfs_freeze_array 的收尾
  # （Manage.c:1718-1720：只有 frozen>0 才写回 idle；外部已经冻住时 sysfs_freeze_array 返 0
  # → frozen=-1 → 不写，两侧同样残留，由 .state/vm-g181-freeze.sh 取证）。
  inodom_run 0.90
  capture manage-add090 "$ARRAY" --manage "$ARRAY" --add "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state manage-add090-idle "$ARRAY"
  save_super0 manage-add090 "${loops[@]:0:3}"
  inodom_teardown
  
  # 备盘规则不写 domain=：path= 规则在场 + 这块盘有 by-path 链接 → policy.c:386-393 的
  # imsm 控制器域注入让 pol_find(pol_domain) 非空，try_spare 的静默门跨过去，最后
  # array_try_spare 报 “not in a compatible domain”（g154 A1）。
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-nd.conf"
  capture_inc inodom-nodomain "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-nd.conf" "${loops[2]}"
  inodom_teardown
  
  # 整份配置一条 path= 都没有 → config_rules_has_path==0 → 上游不扫 by-path → 无注入
  # → pol_find(pol_domain)==NULL → try_spare 静默 return 1（g154 A2）。
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY type=disk action=spare\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-np.conf"
  capture_inc inodom-noopath "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-np.conf" "${loops[2]}"
  inodom_teardown
  
  # 规则里有 path=（has_path==1），但这台盘在 by-path 下没有任何链接 → paths[0]==NULL
  # → 同样不注入 → 同样静默（g154 A3）。拿 loops[3] 当这台盘。
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY type=disk action=spare\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" "${loops[3]}" >"$SUITE_TMP/inodom-nl.conf"
  capture_inc inodom-nolink "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-nl.conf" "${loops[3]}"
  inodom_teardown
  
  # domain=A,B 不拆逗号（阵列域集 {A}，备盘 "A,B" 整串 → domain_test 命中 "A" 后找 "B" 失败）
  inodom_run 1.2
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-bare* action=spare domain=A,B\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" >"$SUITE_TMP/inodom-comma.conf"
  capture_inc inodom-comma "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-comma.conf" "${loops[2]}"
  inodom_teardown
  
  # 24 MiB 裸盘 vs 64 MiB 阵列 → “not adding … as it is too small”（g153 Q4）。小盘不
  # 进 loops[]，所以这里自己把它洗成 is_bare() 能过的全零，再挂上 by-path 链接。
  inodom_run 1.2
  wipefs -a -f "$SMALL_LOOP" >/dev/null 2>&1 || true
  dd if=/dev/zero of="$SMALL_LOOP" bs=512 count=16 conv=notrunc status=none
  small_sectors="$(blockdev --getsize "$SMALL_LOOP")"
  dd if=/dev/zero of="$SMALL_LOOP" bs=512 count=8 \
    seek="$(( small_sectors - 8 ))" conv=notrunc status=none
  ln -sf "$SMALL_LOOP" /dev/disk/by-path/inodom-small-0 2>/dev/null
  printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\nDEVICE %s\nPOLICY path=inodom-mem* action=spare domain=A\nPOLICY path=inodom-small* action=spare domain=A\n' \
    "${loops[0]}" "${loops[1]}" "${loops[2]}" "$SMALL_LOOP" >"$SUITE_TMP/inodom-small.conf"
  capture_inc inodom-toosmall "$ARRAY" --incremental -vv -c "$SUITE_TMP/inodom-small.conf" "$SMALL_LOOP"
  inodom_teardown
  reset_members

  # ---------- Assemble.c:488-499/560-603 的浮动 spare（used=3）族 (flo-*) ----------
  # 造盘一律拿上游：md124 = raid1 两盘，再 --manage --add 进 loops[2] 让内核把
  # raid_disk=-1 写回盘上（--manage --fail/--remove 造不出这种盘，那两个动作不改盘上
  # dev_number，g163 实测 --examine 仍是 “Active device 1”），停阵后只抹备盘的 set_uuid
  # → 一块几何完全对得上、只是没有阵列身份的浮动 spare。
  # 两道发落（.state/vm-g164.sh / vm-g165.sh 两侧真值）：
  #   收养门 Assemble.c:560-565 —— groups 空且（自动装配 或 --uuid 显式全 0）才收；
  #   域门 Assemble.c:587-601 —— inargv 只排除 dt==0，扫描只认 dt==1。dt 的 metadata 传
  #     NULL，所以 path_policy() 末尾注入的 imsm 控制器域（loop 盘恒为 "unknown"）也算
  #     一条域；注入要同时满足“配置里有 path= 规则”和“这块盘有 by-path 链接”。
  # 观察点是 stderr 里那句 “failed to add <spare> to <array>: Invalid argument” 在不在：
  # 收下才会去 ADD_NEW_DISK，而这块备盘的 raid_disk=-1 落在 i<raid_disks*2 的槽位上，
  # 内核必拒 EINVAL —— 顺带把 Assemble.c:1103-1107 那个 okcnt-- 钉成 “-1 drives”
  # （g165 I 组，C 的 `unsigned int` 回绕，不是 0 drives）。
  # 整族冻住 udev 执行队列：停阵触发的 64-md-raid-assembly.rules 会拿 IMPORT{program}
  # 跑 `mdadm --incremental --export`，把刚停的阵抬回来（g160 的现场就是这么废的）。
  flo_zero_uuid() { # 抹掉 1.2 超级块的 set_uuid（16..32）并重算校验和，与 reshape_patch 同构
    python3 - "$1" <<'PY'
import os
import sys

path = sys.argv[1]
with open(path, 'r+b', buffering=0) as stream:
    stream.seek(8 * 512)
    raw = bytearray(stream.read(256))
    assert int.from_bytes(raw[0:4], 'little') == 0xA92B4EFC, \
        f"{path} 在 8KiB 处没有 1.2 超级块魔数，上一轮现场没清干净"
    raw[16:32] = bytes(16)
    max_dev = int.from_bytes(raw[220:224], 'little')
    stream.seek(8 * 512)
    body = bytearray(stream.read(256 + max_dev * 2))
    body[216:220] = b'\0' * 4
    total = 0
    for position in range(0, len(body) - 3, 4):
        total += 0 if position == 216 else int.from_bytes(body[position:position + 4], 'little')
    if (len(body) - 4) % 4 == 2:
        total += int.from_bytes(body[len(body) - 2:len(body)], 'little')
    raw[216:220] = (((total & 0xFFFFFFFF) + (total >> 32)) & 0xFFFFFFFF).to_bytes(4, 'little')
    stream.seek(8 * 512)
    stream.write(raw)
    os.fsync(stream.fileno())
PY
  }
  # flo_setup <policy-body> <spare-by-path-link:0|1>：三行 DEVICE 固定给 loops[0..2]，
  # 调用方需要 ARRAY 行时自己往 $SUITE_TMP/flo.conf 追加（uuid 在造完之后才取得到）。
  flo_setup() {
    "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
    for dev in "${loops[@]:0:3}"; do
      "$MDADM_BIN" --zero-superblock -f "$dev" >/dev/null 2>&1 || true
    done
    "$MDADM_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 \
      --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}" \
      >"$CURRENT_DIR/flo-setup.log" 2>&1 || true
    wait_idle "$ARRAY"
    "$MDADM_BIN" --manage "$ARRAY" --add "${loops[2]}" >>"$CURRENT_DIR/flo-setup.log" 2>&1 || true
    wait_roles_stable "$ARRAY"
    "$MDADM_BIN" --stop "$ARRAY" >>"$CURRENT_DIR/flo-setup.log" 2>&1 || true
    flo_zero_uuid "${loops[2]}"
    rm -f /run/mdadm/map /dev/disk/by-path/flo-spare-0 /dev/disk/by-path/flo-mem-0
    if [[ "$2" == 1 ]]; then
      ln -sf "${loops[2]}" /dev/disk/by-path/flo-spare-0 2>/dev/null || true
    fi
    {
      printf 'DEVICE %s\nDEVICE %s\nDEVICE %s\n' "${loops[0]}" "${loops[1]}" "${loops[2]}"
      printf '%s\n' "$1"
    } >"$SUITE_TMP/flo.conf"
    ensure_md_shell "$ARRAY"
  }
  flo_teardown() {
    "$MDADM_BIN" --stop "$ARRAY" >/dev/null 2>&1 || true
    rm -f /dev/disk/by-path/flo-spare-0 /dev/disk/by-path/flo-mem-0
    reset_map
  }

  udevadm control --stop-exec-queue >/dev/null 2>&1 || true
  # A：无 POLICY 行、无链接 → spare 一条域都没有 → dt=-1 → inargv 收下。
  flo_setup '' 0
  capture flo-inargv-nodomain "$ARRAY" --assemble --force --run "$ARRAY" \
    -c "$SUITE_TMP/flo.conf" "${loops[@]:0:3}"
  flo_teardown
  # B：type=disk domain=A 给到域，阵列域集也是 {A} → dt=1 → 收下。
  flo_setup 'POLICY type=disk domain=A' 0
  capture flo-inargv-match "$ARRAY" --assemble --force --run "$ARRAY" \
    -c "$SUITE_TMP/flo.conf" "${loops[@]:0:3}"
  flo_teardown
  # C：链接 + 一条 path= 规则 → 注入 "unknown"（成员侧 domain_merge 按 "1.x" 把它过滤掉，
  # 备盘侧 domain_test(…, NULL) 不过滤）→ 域集 {A} 对不上 {A,unknown} → dt=0 → 丢。
  flo_setup 'POLICY path=flo-spare* domain=A
POLICY type=disk domain=A' 1
  capture flo-inargv-inject "$ARRAY" --assemble --force --run "$ARRAY" \
    -c "$SUITE_TMP/flo.conf" "${loops[@]:0:3}"
  flo_teardown
  # D：C 再给成员补一条 domain=unknown → 域集 {A,unknown} 全命中 → dt=1 → 收下，
  # 顺带证明注入值字面就是 "unknown"。
  flo_setup 'POLICY path=flo-spare* domain=A
POLICY type=disk domain=A
POLICY type=disk domain=unknown' 1
  capture flo-inargv-unknown "$ARRAY" --assemble --force --run "$ARRAY" \
    -c "$SUITE_TMP/flo.conf" "${loops[@]:0:3}"
  flo_teardown
  # E：--scan（inargv=0）+ 域匹配 → dt=1 → 收下。
  flo_setup 'POLICY type=disk domain=A' 0
  printf 'ARRAY %s uuid=%s\n' "$ARRAY" \
    "$($MDADM_BIN --examine "${loops[0]}" | awk '/Array UUID/ {print $4}')" \
    >>"$SUITE_TMP/flo.conf"
  capture flo-scan-match "$ARRAY" --assemble --scan -c "$SUITE_TMP/flo.conf"
  flo_teardown
  # F：--scan + 无 POLICY → dt=-1，扫描这一支只认 dt==1 → 丢（A 的对照组）。
  flo_setup '' 0
  printf 'ARRAY %s uuid=%s\n' "$ARRAY" \
    "$($MDADM_BIN --examine "${loops[0]}" | awk '/Array UUID/ {print $4}')" \
    >>"$SUITE_TMP/flo.conf"
  capture flo-scan-nodomain "$ARRAY" --assemble --scan -c "$SUITE_TMP/flo.conf"
  flo_teardown
  # G：只给这块浮动 spare（inargv=1）—— 收养门两条都不满足，域门又没有成员域可比，
  # 备盘自己成不了阵 → select_devices 交回空表 → Assemble.c:1461 静默返 2。
  flo_setup '' 0
  capture flo-only-spare "$ARRAY" --assemble --force --run "$ARRAY" \
    -c "$SUITE_TMP/flo.conf" "${loops[2]}"
  flo_teardown
  # H：备盘排在真成员之前 —— st 由第一块盘定下但 st->sb 仍是 NULL，真成员那几次的
  # compare_super 在 `!st->sb` 上全部放行，阵列照样装配（顺序无关）。
  flo_setup '' 0
  capture flo-spare-first "$ARRAY" --assemble --force --run "$ARRAY" \
    -c "$SUITE_TMP/flo.conf" "${loops[2]}" "${loops[0]}" "${loops[1]}"
  flo_teardown
  # I：--scan 自动装配 —— 第一轮收 L0+L1，第二轮只剩这块浮动 spare：auto_assem 让收养
  # 门过去，ADD_NEW_DISK 必拒 → “assembled from -1 drives and 1 spare”。
  flo_setup '' 0
  capture flo-scan-only-spare "$ARRAY" --assemble --scan -c "$SUITE_TMP/flo.conf"
  flo_teardown
  clear_extra_shells
  udevadm control --start-exec-queue >/dev/null 2>&1 || true
  reset_members
  
  # ARRAY 行的 bitmap=：文件打不开 → "Could not open bitmap file"；能打开但不是位图 →
  # SET_BITMAP_FILE 失败 “Failed to set bitmapfile for”，两句都无 verbose 门。
  inc_setup raid1 2 1.2
  local inc_bm_uuid
  inc_bm_uuid="$($MDADM_BIN --examine "${loops[0]}" | awk '/Array UUID/ {print $4}')"
  printf 'DEVICE %s\nDEVICE %s\nARRAY /dev/md126 uuid=%s bitmap=/dev/raidman-no-such-bm\n' \
    "${loops[0]}" "${loops[1]}" "$inc_bm_uuid" >"$SUITE_TMP/inc-bm.conf"
  ensure_md_shell "$ARRAY2"
  capture_inc incconf-bm-missing "$ARRAY2" --incremental --run -v \
    -c "$SUITE_TMP/inc-bm.conf" "${loops[0]}"
  inc_setup raid1 2 1.2
  local inc_bm2_uuid
  inc_bm2_uuid="$($MDADM_BIN --examine "${loops[0]}" | awk '/Array UUID/ {print $4}')"
  : >"$SUITE_TMP/inc-bmfile"
  printf 'DEVICE %s\nDEVICE %s\nARRAY /dev/md126 uuid=%s bitmap=%s/inc-bmfile\n' \
    "${loops[0]}" "${loops[1]}" "$inc_bm2_uuid" "$SUITE_TMP" >"$SUITE_TMP/inc-bm2.conf"
  ensure_md_shell "$ARRAY2"
  capture_inc incconf-bm-bad "$ARRAY2" --incremental --run -v \
    -c "$SUITE_TMP/inc-bm2.conf" "${loops[0]}"

  # 0.90：super0 的 name 也是数字，incremental 照样能找回 /dev/md/124。
  inc_setup raid1 2 0.90
  capture_inc inc90-5a "$ARRAY" --incremental -v "${loops[0]}"
  capture_inc inc90-5b "$ARRAY" --incremental --run -v "${loops[1]}"

  # 异 homehost：名字带 host: 前缀，devnm 由内核挑第一个空闲编号 → chosen 走
  # /dev/md/<host>:124，--export 的 MD_FOREIGN=yes。空壳由 clear_extra_shells 归零，
  # MD_DEVICE 才稳定在 md127。
  inc_setup raid1 2 1.2 --homehost raidman-foreign
  capture_inc incho-5a "" --incremental -v "${loops[0]}"
  inc_setup raid1 2 1.2 --homehost raidman-foreign
  capture_inc incho-export "" --incremental --export -v "${loops[0]}"
  inc_setup raid1 2 1.2 --homehost any
  capture_inc incho-any "" --incremental -v "${loops[0]}"

  # 空 conf（-c 指到空文件）：devlist 为空 → conf_test_dev 全放行，走回默认命名。
  inc_setup raid1 2 1.2
  : >"$SUITE_TMP/inc-empty.conf"
  capture_inc incconf-empty "$ARRAY" --incremental -v -c "$SUITE_TMP/inc-empty.conf" "${loops[0]}"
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
  # Examine.c:64 走 dev_open(O_RDONLY|O_DIRECT)，字符设备与 procfs 在 open 就是 EINVAL；
  # --brief 分支也要同样拒绝，--scan 只跳过。
  capture brief-examine-zero "" --examine --brief /dev/zero
  capture brief-examine-null "" --examine --brief /dev/null
  capture brief-examine-proc "" --examine --brief /proc/sys/vm/overcommit_memory
  capture brief-examine-scan-zero "" --examine --brief --scan /dev/zero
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

  # --re-add --update=devicesize：super1.c:1484-1495 UOPT_DEVICESIZE 只在 super_offset<
  # data_offset 时把 sb->data_size 重算为 device_size - data_offset（misc->device_size
  # 由 load_super1 从 get_dev_size(fd)>>9 填进）。造盘后先把 loops[0] 的 data_size@136
  # 手动降到 1000 模拟“盘被缩过水”，assemble 只挂 loops[1] 让 kernel 不再持 loops[0]，
  # 下游的 --re-add 就能落到 Manage.c:642 的 dev_open(O_RDWR)+update_super+store_super。
  # VM g175 T1/T2 两侧真值。
  create_array readd-devicesize-base raid1 2
  stop_array readd-devicesize-stop
  set_super_data_size "${loops[0]}" 1000
  save_super readd-devicesize-pre "${loops[@]:0:2}"
  capture readd-devicesize-asm "$ARRAY" --assemble "$ARRAY" --run --force "${loops[1]}"
  capture readd-devicesize "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=devicesize
  wait_idle "$ARRAY"
  snapshot_state readd-devicesize-idle "$ARRAY"
  save_super readd-devicesize "${loops[@]:0:2}"
  stop_array readd-devicesize-end
  reset_members

  # parse 期三道门（mdadm.c:768-786）：--add 配 --update、白名单外、重复 --update。
  # 都发生在进模式之前，阵列存在与否不影响结果，拿 loops[0] 的写法就够。
  capture readd-devicesize-add "$ARRAY" --manage "$ARRAY" --add "${loops[0]}" --update=devicesize
  capture readd-devicesize-bogus "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=bogus
  capture readd-devicesize-dup "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=devicesize --update=name
  capture readd-devicesize-superminor "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=super-minor
  reset_members

  # ---------- --re-add --update=bbl/no-bbl/force-no-bbl (super1.c:1366-1427) ----------
  # 造法同 devicesize：建 2 盘 raid1 → stop → assemble --force 只挂 loops[1]（kernel 不再持
  # loops[0]）→ --re-add loops[0] --update=X 落到 update_super+store_super。VM g176 T0-T5 两侧真值。
  # BBL（无位图）：bb_off 从 create 的 16 重算到 80，bblog_size 保持 8、feature_map 不动。
  create_array readd-bbl-base raid1 2
  stop_array readd-bbl-stop
  save_super readd-bbl-pre "${loops[@]:0:2}"
  capture readd-bbl-asm "$ARRAY" --assemble "$ARRAY" --run --force "${loops[1]}"
  capture readd-bbl "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=bbl
  wait_idle "$ARRAY"
  snapshot_state readd-bbl-idle "$ARRAY"
  save_super readd-bbl "${loops[@]:0:2}"
  stop_array readd-bbl-end
  reset_members

  # NO_BBL（无 active bbl，feature 0）：bblog_size/shift/offset 归零。
  create_array readd-nobbl-base raid1 2
  stop_array readd-nobbl-stop
  capture readd-nobbl-asm "$ARRAY" --assemble "$ARRAY" --run --force "${loops[1]}"
  capture readd-nobbl "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=no-bbl
  wait_idle "$ARRAY"
  snapshot_state readd-nobbl-idle "$ARRAY"
  save_super readd-nobbl "${loops[@]:0:2}"
  stop_array readd-nobbl-end
  reset_members

  # FORCE_NO_BBL（无 active bbl）：清 BAD_BLOCKS 位 + 归零 bblog_*（与 NO_BBL 同结果）。
  create_array readd-forcenobbl-base raid1 2
  stop_array readd-forcenobbl-stop
  capture readd-forcenobbl-asm "$ARRAY" --assemble "$ARRAY" --run --force "${loops[1]}"
  capture readd-forcenobbl "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=force-no-bbl
  wait_idle "$ARRAY"
  snapshot_state readd-forcenobbl-idle "$ARRAY"
  save_super readd-forcenobbl "${loops[@]:0:2}"
  stop_array readd-forcenobbl-end
  reset_members

  # FORCE_NO_BBL 撞 active bbl（loops[0] 预置 feat=0x8 shift=3 size=8 off=72）：清位 + 归零。
  create_array readd-force-active-base raid1 2
  stop_array readd-force-active-stop
  set_super_bblog "${loops[0]}" 0x8 3 8 72
  capture readd-force-active-asm "$ARRAY" --assemble "$ARRAY" --run --force "${loops[1]}"
  capture readd-force-active "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=force-no-bbl
  wait_idle "$ARRAY"
  snapshot_state readd-force-active-idle "$ARRAY"
  save_super readd-force-active "${loops[@]:0:2}"
  stop_array readd-force-active-end
  reset_members

  # NO_BBL 撞 active bbl：super1.c:1414-1415 只 pr_err “Cannot remove active bbl”、字段不动，
  # 随后 ADD_NEW_DISK 被内核拒 → rc=1 not_possible。VM g176 T5 两侧真值。
  create_array readd-nobbl-active-base raid1 2
  stop_array readd-nobbl-active-stop
  set_super_bblog "${loops[0]}" 0x8 3 8 72
  capture readd-nobbl-active-asm "$ARRAY" --assemble "$ARRAY" --run --force "${loops[1]}"
  capture readd-nobbl-active "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=no-bbl
  save_super readd-nobbl-active "${loops[@]:0:2}"
  stop_array readd-nobbl-active-end
  reset_members

  # parse 门：--add 配 --update=bbl 仍 only allowed with --re-add；--update=bblhelp 白名单外拒。
  capture readd-bbl-add "$ARRAY" --manage "$ARRAY" --add "${loops[0]}" --update=bbl
  capture readd-bbl-bogus "$ARRAY" --manage "$ARRAY" --re-add "${loops[0]}" --update=bbl-not-a-value
  reset_members

  create_array manage-flags-base raid1 2
  capture manage-add-flags "$ARRAY" --manage "$ARRAY" --add --write-mostly --failfast "${loops[3]}"
  wait_idle "$ARRAY"
  snapshot_state manage-add-flags-idle "$ARRAY"
  save_super manage-add-flags "${loops[@]:0:4}"
  capture manage-readwrite "$ARRAY" --manage "$ARRAY" --readwrite "${loops[3]}"
  snapshot_state manage-readwrite-idle "$ARRAY"
  # 上面 -W -F 同给落在 super1.c:1724-1734 add_to_super1() 的最后一支（dev_roles 写
  # 0xfffe FAULTY），内核 super_1_validate 再按这个值 set_bit(Faulty)，write_init_super1()
  # （super1.c:2012-2013）又把非 journal 盘的 events 归零、faulty 盘的超级块内核不回写。
  # 只给一个位时结果不同：FAILFAST 在映射前就被抹掉 → 仍是 spare，WRITEMOSTLY → 仍是
  # FAULTY（VM g130 A1-A4 两侧真值）。
  capture manage-add-wm "$ARRAY" --manage "$ARRAY" --add --write-mostly "${loops[4]}"
  wait_idle "$ARRAY"
  snapshot_state manage-add-wm-idle "$ARRAY"
  save_super manage-add-wm "${loops[@]:0:5}"
  capture manage-add-ff "$ARRAY" --manage "$ARRAY" --add --failfast "${loops[5]}"
  wait_idle "$ARRAY"
  snapshot_state manage-add-ff-idle "$ARRAY"
  save_super manage-add-ff "${loops[@]:0:6}"
  stop_array manage-flags-stop
  reset_members

  # ---------- is_remove_safe() 的“目标是谁”(mansel-*) ----------
  # Manage.c:1299 排除的那台是 devnm2devid(devname + 5)：选择子**削掉前 5 个字符**再去
  # /sys/block/<尾巴>/dev 查号。整盘路径 "/dev/loop19" 削完是 "loop19"（查得到，目标真的
  # 被排掉）；号码写法 "7:19" 削完越界、裸名 "loop19" 削完是 "9"、分区路径削完是
  # "loop19p1"（/sys/block 下没这目录）—— 这三种都是 devid=0，一台也排不掉。
  # 在“只剩一台 SYNC”的降级 raid1 上差别就可见了：前者 avail 全零 → enough() 假 →
  # “Cannot remove %s from %s, array will be failed.” + abort rc=1，阵列一个事件都不抬；
  # 后者预检放行 → SET_DISK_FAULTY 照发，内核 md.c:7739-7758 先 md_error() 把最后一台
  # SYNC 打下去再因 MD_BROKEN 回 EBUSY，于是“set device faulty failed for %s:  %s”（冒号后
  # 两个空格）+ busy=1 → Manage.c:1729 退 2（VM g156 E/g157 B-F 两侧真值）。
  mansel_setup() { # 建 2 盘 raid1 → fail+remove 掉第二台，留一台 SYNC 的降级运行阵列
    reset_members
    "$MDADM_BIN" --create "$ARRAY" --level raid1 --raid-devices 2 --metadata 1.2 \
      --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}" \
      >"$CURRENT_DIR/mansel-setup.log" 2>&1 || true
    wait_idle "$ARRAY"
    "$MDADM_BIN" --manage "$ARRAY" --fail "${loops[1]}" >>"$CURRENT_DIR/mansel-setup.log" 2>&1 || true
    "$MDADM_BIN" --manage "$ARRAY" --remove "${loops[1]}" >>"$CURRENT_DIR/mansel-setup.log" 2>&1 || true
    wait_idle "$ARRAY"
  }
  # 整盘 loop 的号是 major 7 + 固定 minor，不随重建变动（分区节点的 259:* 会变，所以
  # 这一族一律用整盘）。
  mansel_numbers() { cat "/sys/class/block/${1#/dev/}/dev"; }

  mansel_setup
  capture mansel-fail-num "$ARRAY" --manage "$ARRAY" --fail "$(mansel_numbers "${loops[0]}")"
  wait_idle "$ARRAY"
  snapshot_state mansel-fail-num-idle "$ARRAY"

  mansel_setup
  capture mansel-fail-path "$ARRAY" --manage "$ARRAY" --fail "${loops[0]}"
  wait_idle "$ARRAY"
  snapshot_state mansel-fail-path-idle "$ARRAY"

  # 裸 kernel-internal name：Manage.c:1509-1537 先试 dev-<名>/block/dev 拿号，拿到就
  # sysfd=-1 继续走 ioctl，文案仍是命令行的原拼写。这一条同时钉住 sysfs_open() 的
  # /md/ 层（sysfs.c:77-90，VM g158 实测目录名形如 dev-loop19）。
  mansel_setup
  capture mansel-fail-bare "$ARRAY" --manage "$ARRAY" --fail "${loops[0]#/dev/}"
  wait_idle "$ARRAY"
  snapshot_state mansel-fail-bare-idle "$ARRAY"

  # 裸名在阵列的 dev-* 里找不到 → “does not appear to be a component of %s” + rc=1。
  mansel_setup
  capture mansel-fail-bare-miss "$ARRAY" --manage "$ARRAY" --fail raidman-no-such-name
  wait_idle "$ARRAY"
  snapshot_state mansel-fail-bare-miss-idle "$ARRAY"

  # 路径写法连 stat 都失败 → util.c:717-723 stat_is_blkdev() 先打“stat failed for %s: %s”
  # 再 abort（候选以前静默退 1）。
  mansel_setup
  capture mansel-fail-stat "$ARRAY" --manage "$ARRAY" --fail /dev/raidman-nosuch-dev
  snapshot_state mansel-fail-stat-idle "$ARRAY"

  # 普通文件：dev_open(O_RDONLY|O_DIRECT) 开得动，而 Manage.c:1543 不看 fstat_is_blkdev()
  # 的返回值 → 先“is not a block device.”，再带着初值为 0 的 dev_t rdev（Manage.c:1416）
  # 下发，内核找不到那台 rdev → 两句一起出去，rc=1。
  mansel_setup
  printf 'not-a-device\n' >"$SUITE_TMP/mansel-plain"
  capture mansel-fail-file "$ARRAY" --manage "$ARRAY" --fail "$SUITE_TMP/mansel-plain"
  snapshot_state mansel-fail-file-idle "$ARRAY"
  stop_array mansel-stop
  reset_members

  # write_init_super1()（super1.c:2145-2149）写完新盘超级块后紧接着调 write_bitmap1
  # (NodeNumUpdate)，把样本盘那份 bitmap_super 连同整片脏位（super1.c:2764-2818）写到新盘
  # 的位区上。parity-v48 的 csumrun12-manage-add 抓到候选漏了这一步（新盘位区全零、super
  # 里 bitmap 为 null），这里再用一台干净的带位图阵列把结论钉住：新盘同一偏移必须解析出
  # 与在盘成员同样的 bits/chunksize/sync_size。
  capture addbm-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --bitmap=internal --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  capture addbm-add "$ARRAY" --manage "$ARRAY" --add "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state addbm-add-idle "$ARRAY"
  save_super addbm-add "${loops[@]:0:3}"
  stop_array addbm-stop
  reset_members

  # Monitor.c:1167-1231 的 spare-group 迁移。conf 的 ARRAY 行必须带身份关键字
  # （config.c:634-646：uuid=/devices=/super-minor=/container=+member= 之一），否则整行
  # 被丢弃；name= 在 ARRAY 行是被显式忽略的（config.c:583-586），不能当身份。选
  # super-minor= 是因为它跟 harness 的固定编号一致，不引入需要归一的随机 uuid。
  local mdp_conf mdn_conf mdd_conf mdi_conf
  mdp_conf="$SUITE_TMP/movspare-same.conf"
  mdn_conf="$SUITE_TMP/movspare-nogroup.conf"
  mdd_conf="$SUITE_TMP/movspare-diffgroup.conf"
  mdi_conf="$SUITE_TMP/movspare-idless.conf"
  {
    printf 'ARRAY %s super-minor=%s spare-group=grp1\n' "$ARRAY" "${ARRAY#/dev/md}"
    printf 'ARRAY %s super-minor=%s spare-group=grp1\n' "$ARRAY2" "${ARRAY2#/dev/md}"
  } >"$mdp_conf"
  {
    printf 'ARRAY %s super-minor=%s\n' "$ARRAY" "${ARRAY#/dev/md}"
    printf 'ARRAY %s super-minor=%s\n' "$ARRAY2" "${ARRAY2#/dev/md}"
  } >"$mdn_conf"
  {
    printf 'ARRAY %s super-minor=%s spare-group=grp1\n' "$ARRAY" "${ARRAY#/dev/md}"
    printf 'ARRAY %s super-minor=%s spare-group=grp2\n' "$ARRAY2" "${ARRAY2#/dev/md}"
  } >"$mdd_conf"
  {
    printf 'ARRAY %s spare-group=grp1\n' "$ARRAY"
    printf 'ARRAY %s spare-group=grp1\n' "$ARRAY2"
  } >"$mdi_conf"

  # ① 同组：目标拿到供体的备用盘。三行里第二行 “hot removed <major>:<minor> from …” 是
  # 上游 Manage.c:1646 把 verbose/force 传反的产物（形参表在 Manage.c:1060，两个形参同为
  # int，所以编译器查不出来）：move_spare 的 verbose=-1 落到 force 位、force=0 落到
  # verbose 位，于是“成功也要打印”，而 dv->devname 是 move_spare 自造的 "%d:%d"
  # （Manage.c:1833）。上游的缺陷也照搬，g81 双侧实测上游确实打这一行。
  movspare_setup
  capture_monitor movspare-same 2 --monitor -c "$mdp_conf" --delay 1 "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-same-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-same-take "$ARRAY2" --detail "$ARRAY2"

  # ② 无 spare-group：迁移门的第一项就不成立。
  movspare_setup
  capture_monitor movspare-nogroup 2 --monitor -c "$mdn_conf" --delay 1 "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-nogroup-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-nogroup-take "$ARRAY2" --detail "$ARRAY2"

  # ③ 组名不同：pol_add()+domain_test() 只在两边字符串相等时返回 1
  # （Monitor.c:1121-1141），internal 元数据下域表别无其它来源。
  movspare_setup
  capture_monitor movspare-diffgroup 2 --monitor -c "$mdd_conf" --delay 1 "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-diffgroup-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-diffgroup-take "$ARRAY2" --detail "$ARRAY2"

  # ④ ARRAY 行缺身份：整行被 config.c:634-646 丢弃，连 “has no identity information.”
  # 一起进 stderr 断言，拿不到 spare-group 也就不会搬盘。
  movspare_setup
  capture_monitor movspare-idless 2 --monitor -c "$mdi_conf" --delay 1 "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-idless-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-idless-take "$ARRAY2" --detail "$ARRAY2"

  # ⑤ --test：info.test 只在首轮为 1（Monitor.c:334 每轮末尾清零），每台阵列各一条
  # TestMessage，顺序是 statelist 的头插序（命令行后给的排前面）。
  movspare_setup
  capture_monitor movspare-test 2 --monitor --test -c "$mdp_conf" --delay 1 "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-test-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-test-take "$ARRAY2" --detail "$ARRAY2"

  # ⑥ --oneshot / ⑦ --no-sharing：mdadm.c:869-882 把 spare_sharing 清零 → share=0 →
  # Monitor.c:322 整个迁移分支不走，即使组名相同也不搬盘。oneshot 自己退出（rc 0），
  # no-sharing 仍是常驻（rc 124）。
  movspare_setup
  capture_monitor movspare-oneshot 2 --monitor --oneshot -c "$mdp_conf" "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-oneshot-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-oneshot-take "$ARRAY2" --detail "$ARRAY2"
  capture_monitor movspare-nosharing 2 --monitor --no-sharing -c "$mdp_conf" --delay 1 \
    "$ARRAY" "$ARRAY2"
  wait_idle "$ARRAY"
  wait_idle "$ARRAY2"
  capture movspare-nosharing-donor "$ARRAY" --detail "$ARRAY"
  capture movspare-nosharing-take "$ARRAY2" --detail "$ARRAY2"

  # ⑧ 两道不需要现场的前置门（Monitor.c:191-192/204-207）排在复位之后跑，
  # 让 snapshot_state 落在“无阵列”的确定分支上。
  reset_members
  capture monitor-scan-devs "" --monitor --scan "$ARRAY"
  capture monitor-scan-nomail "" --monitor --scan -c "$mdp_conf"
  # Monitor 的 --increment 范围门（mdadm.c:1573-1582）与 banner（Monitor.c 入口）
  # 都靠 stderr 落字；oneshot 单轮即退，不需 timeout。
  capture monitor-increment-zero "" --monitor --scan --oneshot --increment=0
  capture monitor-increment-hundred "" --monitor --scan --oneshot --increment=100
  capture monitor-increment-nonnum "" --monitor --scan --oneshot --increment=abc
  capture monitor-increment-neg "" --monitor --scan --oneshot --increment=-1
  capture monitor-banner-verbose "" --monitor -v --scan --oneshot --mail=me@x.y
  capture monitor-banner-quiet "" --monitor -q --scan --oneshot --mail=me@x.y
  capture monitor-banner-program "" --monitor -v --scan --oneshot --program=/bin/true
  capture monitor-repeat-program "" --monitor --oneshot "$ARRAY" --program=/bin/echo --alert=/bin/true
  capture monitor-repeat-mail "" --monitor --oneshot "$ARRAY" --mail=a@b.c --mail=d@e.f
  capture monitor-repeat-delay "" --monitor --oneshot "$ARRAY" --delay=10 --delay=20
  capture monitor-repeat-pidfile "" --monitor --oneshot "$ARRAY" --pid-file=/tmp/p1 --pid-file=/tmp/p2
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
  # 上游 mdadm.c:407-427 只给 MANAGE/BUILD/CREATE 分派 -W/--write-mostly 与 -F/--failfast，
  # GROW 分支没有 → mdadm.c:1185 的 “:option --write-mostly not valid in grow mode” 退 2，
  # 整个 reshape 不会发生。拼成 --writemostly 只能测 getopt 报错，测不到模式门。
  capture grow-flags "$ARRAY" --grow "$ARRAY" --level raid5 --raid-devices 5 \
    --add --write-mostly --failfast "${loops[4]}" --backup-file "$SUITE_TMP/grow-flags.json"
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

  # 收缩 reshape 的第二批（VM g191/g194 两侧真值，逐字对齐后摘掉 PARITY-GROW-SHRINK）：
  #   grow-shrink-nobk 不带 --backup-file → Grow.c:3347 的 set_new_data_offset（2478-2691），
  #     成员 data_offset 被持久抬高、备份文件不落盘（g191 r6-4-53nb）；
  #   grow-shrink-r5 raid5 5→4 把数据盘从 4 缩到 3 → 命中 Grow.c:3315-3323 的 reduce 门，
  #     退 1、三行文案、阵列形状不变（g191 r5-5-4）；
  #   grow-shrink-r0 raid0 4→3 先被 Grow.c:1470-1476 定成 raid4 中间形态，于是 level of …
  #     changed to raid4 抢在 reduce 三行之前，且阵列确实留在 raid4/5 盘（g194 r0-4-3）。
  create_array grow-shrink-nobk-base raid6 4
  reset_backup_link
  capture grow-shrink-nobk "$ARRAY" --grow "$ARRAY" --level raid5 --raid-devices 3
  sleep 0.5
  snapshot_state grow-shrink-nobk "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-shrink-nobk-idle "$ARRAY"
  save_super grow-shrink-nobk-prestop "${loops[@]:0:4}"
  stop_array grow-shrink-nobk-stop
  save_super grow-shrink-nobk "${loops[@]:0:4}"
  reset_members

  create_array grow-shrink-r5-base raid5 5
  reset_backup_link
  capture grow-shrink-r5 "$ARRAY" --grow "$ARRAY" --raid-devices 4 \
    --backup-file "$SUITE_TMP/grow-shrink-r5.json"
  sleep 0.5
  snapshot_state grow-shrink-r5 "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-shrink-r5-idle "$ARRAY"
  save_super grow-shrink-r5-prestop "${loops[@]:0:5}"
  stop_array grow-shrink-r5-stop
  save_super grow-shrink-r5 "${loops[@]:0:5}"
  reset_members

  create_array grow-shrink-r0-base raid0 4
  reset_backup_link
  capture grow-shrink-r0 "$ARRAY" --grow "$ARRAY" --raid-devices 3 \
    --backup-file "$SUITE_TMP/grow-shrink-r0.json"
  sleep 0.5
  snapshot_state grow-shrink-r0 "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-shrink-r0-idle "$ARRAY"
  save_super grow-shrink-r0-prestop "${loops[@]:0:4}"
  stop_array grow-shrink-r0-stop
  save_super grow-shrink-r0 "${loops[@]:0:4}"
  reset_members

  # set_new_data_offset 的 delta_disks < 0 一支（Grow.c:2566-2571）：raid5 5→4 时
  # before.data_disks=4 / after=3，新 data_offset = 当前值 + min_offset_change，
  # 不需要任何 space_before/space_after 判定，也不会写 reshape_direction。VM g194 的
  # r5-5-4nb 证明“不先截容量”两侧都只会撞上 Grow.c:3315-3323 的 reduce 门，所以这一
  # 例必须先用 --array-size 196608（= 3 × Used Dev Size）把阵列截到收缩后装得下的
  # 大小，才轮得到快路。两侧真值已在 parity-v68 取回、v69 全绿收口（`.state/parity-v69.txt:396-400`，
  # 见 feature-audit §35.9/§35.10：分歧只出在 readdir 序与 map_dev 全名，不是几何）。
  create_array grow-shrink-nobk-r5-base raid5 5
  reset_backup_link
  capture grow-shrink-nobk-r5-trunc "$ARRAY" --grow "$ARRAY" --array-size 196608
  capture grow-shrink-nobk-r5 "$ARRAY" --grow "$ARRAY" --raid-devices 4
  sleep 0.5
  snapshot_state grow-shrink-nobk-r5 "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-shrink-nobk-r5-idle "$ARRAY"
  save_super grow-shrink-nobk-r5-prestop "${loops[@]:0:5}"
  stop_array grow-shrink-nobk-r5-stop
  save_super grow-shrink-nobk-r5 "${loops[@]:0:5}"
  reset_members

  # 0.90 reshape 族（VM g232 D1–D8 两侧真值，见 feature-audit §37.2）。这一族的门全部在
  # Grow.c 的 CLI/sysfs 面上，不看元数据版本：
  #   grow-090-level      raid5→raid4 纯级别变化，三门全过 → rc=0 + “level of … changed to raid4”；
  #   grow-090-spare      raid5→raid6 需要多一块奇偶盘 → Grow.c:3134-3161 的备盘门；
  #   grow-090-nobk       raid6→raid5 扩容但不给备份 → Grow.c:3449-3451 的 need backup-file 两行；
  #   grow-090-shrink     raid-devices 4→3 → Grow.c:3315-3323 的 reduce 门三行；
  #   grow-090-data-offset --data-offset 与 reshape 同用 → Grow.c:2522-2529 的 fallback 先改
  #     级别、再撞 3401-3405 的 “Cannot update data_offset”、最后 aborting level change；
  #   grow-090-shrink-bk  同 shrink 但带 --backup-file → 备份文件挡不住 reduce 门（rc 与文案不变）；
  #   grow-090-r6-5-bk    raid6→raid5 带备份 → 真重塑，fork child_monitor（Grow.c:4453）；
  #   grow-090-layout-bk  同级改 layout 带备份 → 真重塑，只动 new_layout。
  # 两支真重塑排在 wait_idle 之后才拍快照：child_monitor 只 load_super/uuid_from_super 取
  # UUID 定位备份，不写任何超级块，落盘的 reshape 字段全靠内核 md_update_sb 回写。
  create_array090 grow-090-level-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-level "$ARRAY" --grow "$ARRAY" --level 4
  sleep 0.5
  snapshot_state grow-090-level "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-level-idle "$ARRAY"
  save_super0 grow-090-level-prestop "${loops[@]:0:4}"
  stop_array grow-090-level-stop
  save_super0 grow-090-level "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-spare-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-spare "$ARRAY" --grow "$ARRAY" --level 6
  sleep 0.5
  snapshot_state grow-090-spare "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-spare-idle "$ARRAY"
  save_super0 grow-090-spare-prestop "${loops[@]:0:4}"
  stop_array grow-090-spare-stop
  save_super0 grow-090-spare "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-nobk-base raid6 4
  reset_backup_link
  capture grow-090-nobk "$ARRAY" --grow "$ARRAY" --level 5
  sleep 0.5
  snapshot_state grow-090-nobk "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-nobk-idle "$ARRAY"
  save_super0 grow-090-nobk-prestop "${loops[@]:0:4}"
  stop_array grow-090-nobk-stop
  save_super0 grow-090-nobk "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-shrink-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-shrink "$ARRAY" --grow "$ARRAY" --raid-devices 3
  sleep 0.5
  snapshot_state grow-090-shrink "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-shrink-idle "$ARRAY"
  save_super0 grow-090-shrink-prestop "${loops[@]:0:4}"
  stop_array grow-090-shrink-stop
  save_super0 grow-090-shrink "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-data-offset-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-data-offset "$ARRAY" --grow "$ARRAY" --level 4 --data-offset 4096
  sleep 0.5
  snapshot_state grow-090-data-offset "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-data-offset-idle "$ARRAY"
  save_super0 grow-090-data-offset-prestop "${loops[@]:0:4}"
  stop_array grow-090-data-offset-stop
  save_super0 grow-090-data-offset "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-shrink-bk-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-shrink-bk "$ARRAY" --grow "$ARRAY" --raid-devices 3 \
    --backup-file "$SUITE_TMP/grow-090-shrink-bk.json"
  sleep 0.5
  snapshot_state grow-090-shrink-bk "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-shrink-bk-idle "$ARRAY"
  save_super0 grow-090-shrink-bk-prestop "${loops[@]:0:4}"
  stop_array grow-090-shrink-bk-stop
  save_super0 grow-090-shrink-bk "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-r6-5-bk-base raid6 4
  reset_backup_link
  capture grow-090-r6-5-bk "$ARRAY" --grow "$ARRAY" --level 5 \
    --backup-file "$SUITE_TMP/grow-090-r6-5-bk.json"
  sleep 0.5
  snapshot_state grow-090-r6-5-bk "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-r6-5-bk-idle "$ARRAY"
  save_super0 grow-090-r6-5-bk-prestop "${loops[@]:0:4}"
  stop_array grow-090-r6-5-bk-stop
  save_super0 grow-090-r6-5-bk "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-layout-bk-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-layout-bk "$ARRAY" --grow "$ARRAY" --layout parity-first \
    --backup-file "$SUITE_TMP/grow-090-layout-bk.json"
  sleep 0.5
  snapshot_state grow-090-layout-bk "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-layout-bk-idle "$ARRAY"
  save_super0 grow-090-layout-bk-prestop "${loops[@]:0:4}"
  stop_array grow-090-layout-bk-stop
  save_super0 grow-090-layout-bk "${loops[@]:0:4}"
  reset_members

  # 0.90 阵列的 `--grow --add` 族（VM g235/g237 两侧真值，见 feature-audit §38.6/§38.7）。
  # 路由在 mdadm.c:1615-1643：`devs_found > 1 && raiddisks == 0 && level == UnSet` 先进
  # Grow_Add_device()，那道门的第一句就是 “can only add devices to linear arrays”
  #（Grow.c:98-123，只服务 linear）；给了 --raid-devices/--level 才进 Grow_reshape()。而
  # reshape 里的加盘没有第二套代码 —— Grow.c:3224-3231 在 impose_level(3163) +
  # sysfs_freeze_array(3170) 之后直接 Manage_subdevs()，与 --manage --add 走同一条 super0
  # 写链（第 33 节已闭）：
  #   grow-090-add-plain  只给 --add（阵列本身也算一个 position arg，devs_found=2）→ 进
  #     Grow_Add_device 的门，rc=1 且阵列形状/盘上一字不动；
  #   grow-090-add-level  --level 4 + --add → raid4/4 与 raid5/4 的数据盘数都是 3，
  #     Grow.c:3414 判等成立 → 不打 Need to backup，新盘按 spare 进阵（slot=none）；
  #   grow-090-add-disks  --raid-devices 5 + --add → 数据盘 3→4，Grow.c:3413-3423 走 pr_err
  #     那一支。chunk 默认 512K → (1024×4×3)/(1024×4×5) 的 LCM = 12288 扇区 → 6144K。这一支
  #     无 --backup-file 也真重塑到底（上游把关键区写进 spare 盘，候选是 README 已记在案的
  #     自造 /run/mdadm 备份，同 1.x 那一支），所以 .state 两拍都排在 wait_idle 之后：重塑中
  #     间态的 sync_completed 是内核进度，两侧采样窗不同（VM g236 E3 残差即此）。
  create_array090 grow-090-add-plain-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-add-plain "$ARRAY" --grow "$ARRAY" --add "${loops[4]}"
  sleep 0.5
  snapshot_state grow-090-add-plain "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-add-plain-idle "$ARRAY"
  save_super0 grow-090-add-plain-prestop "${loops[@]:0:4}"
  stop_array grow-090-add-plain-stop
  save_super0 grow-090-add-plain "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-add-level-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-add-level "$ARRAY" --grow "$ARRAY" --level 4 --add "${loops[4]}"
  sleep 0.5
  snapshot_state grow-090-add-level "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state grow-090-add-level-idle "$ARRAY"
  save_super0 grow-090-add-level-prestop "${loops[@]:0:5}"
  stop_array grow-090-add-level-stop
  save_super0 grow-090-add-level "${loops[@]:0:5}"
  reset_members

  create_array090 grow-090-add-disks-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-add-disks "$ARRAY" --grow "$ARRAY" --raid-devices 5 --add "${loops[4]}"
  wait_idle "$ARRAY"
  snapshot_state grow-090-add-disks "$ARRAY"
  snapshot_state grow-090-add-disks-idle "$ARRAY"
  save_super0 grow-090-add-disks-prestop "${loops[@]:0:5}"
  stop_array grow-090-add-disks-stop
  save_super0 grow-090-add-disks "${loops[@]:0:5}"
  reset_members

  # 0.90 的 `--grow --size` 与同值几何族（VM g238/g239 上游真值 + g240 两侧复验，见
  # feature-audit §38.8/§38.9/§38.10）。上游的容量段长在 Grow_reshape() 自己身上
  #（Grow.c:1985-2165），做完之后 Grow.c:2171-2181 那道 “See if there is anything else to
  # do” 门五项全命中就 `goto release` —— reshape_array()（调用点 Grow.c:2373）与它内部的
  # 两道 spare 门、`Need to backup …K`、关键区备份、fork monitor 一道都轮不到，所以
  # **只给 --size 时 0.90 不需要 --backup-file**：
  #   grow-090-size        --size=16M（现值 64M）→ rc=0 + “component size of … has been set
  #     to 16384K”，四台超级块的 Used Dev Size/Array Size 跟着缩；
  #   grow-090-size-max    --size=max → 同一支的 MAX_SIZE 分支，内核能给多少给多少，余量按条带
  #     向下取整（g239 U2：64M 成员给出 65024K，正好少一个 512K 条带）；
  #   grow-090-size-same   --size=64M（与现值同）→ Grow.c:1985 的进入条件不成立 →
  #     “<array>: no change requested”，阵列一字不动；
  #   grow-090-chunk-same  --chunk=512K（与现值同）→ mdadm.c:379-387 把 s.chunk 定成 KiB、
  #     Grow.c:2173 拿它比 array.chunk_size（字节），单位错配让 no-change 门不成立，改由
  #     analyse_change 的三门（Grow.c:1694-1702）+ 捷径里的 chunk 写分支
  #    （Grow.c:3246-3248）判定 → 静默 rc=0、Events 不变；
  #   grow-090-layout-same --layout=parity-last（与现值同）→ 三门比的是 before/after 布局是否
  #     相等，同值 → backup_blocks = 0 → 捷径里 layout 写分支还要求 new_layout != array.layout
  #    （Grow.c:3246-3248）→ 同样静默 rc=0；
  #   grow-090-size-enospc --size=512M（256M 成员装不下）→ 容量段照写、SET_ARRAY_INFO 被内核
  #     update_size() 否决 → rc=1 + “Cannot set device size for …: No space left on device”
  #    （Grow.c:2123-2135），component_size 不变但超级块 Events 仍被内核 +1（g239 U6）。
  # 六支的两拍都排在 wait_idle 之后：`--size=max` 会触发一次整场 resync（g239 U2 立即态是
  # `sync_completed=65536 / 130048` + `State : clean, resyncing`），中间态属于内核进度。
  create_array090 grow-090-size-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-size "$ARRAY" --grow "$ARRAY" --size=16M
  wait_idle "$ARRAY"
  snapshot_state grow-090-size "$ARRAY"
  snapshot_state grow-090-size-idle "$ARRAY"
  save_super0 grow-090-size-prestop "${loops[@]:0:4}"
  stop_array grow-090-size-stop
  save_super0 grow-090-size "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-size-max-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-size-max "$ARRAY" --grow "$ARRAY" --size=max
  wait_idle "$ARRAY"
  snapshot_state grow-090-size-max "$ARRAY"
  snapshot_state grow-090-size-max-idle "$ARRAY"
  save_super0 grow-090-size-max-prestop "${loops[@]:0:4}"
  stop_array grow-090-size-max-stop
  save_super0 grow-090-size-max "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-size-same-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-size-same "$ARRAY" --grow "$ARRAY" --size=64M
  wait_idle "$ARRAY"
  snapshot_state grow-090-size-same "$ARRAY"
  snapshot_state grow-090-size-same-idle "$ARRAY"
  save_super0 grow-090-size-same-prestop "${loops[@]:0:4}"
  stop_array grow-090-size-same-stop
  save_super0 grow-090-size-same "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-chunk-same-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-chunk-same "$ARRAY" --grow "$ARRAY" --chunk=512K
  wait_idle "$ARRAY"
  snapshot_state grow-090-chunk-same "$ARRAY"
  snapshot_state grow-090-chunk-same-idle "$ARRAY"
  save_super0 grow-090-chunk-same-prestop "${loops[@]:0:4}"
  stop_array grow-090-chunk-same-stop
  save_super0 grow-090-chunk-same "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-layout-same-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-layout-same "$ARRAY" --grow "$ARRAY" --layout=parity-last
  wait_idle "$ARRAY"
  snapshot_state grow-090-layout-same "$ARRAY"
  snapshot_state grow-090-layout-same-idle "$ARRAY"
  save_super0 grow-090-layout-same-prestop "${loops[@]:0:4}"
  stop_array grow-090-layout-same-stop
  save_super0 grow-090-layout-same "${loops[@]:0:4}"
  reset_members

  create_array090 grow-090-size-enospc-base raid5 4 --layout parity-last
  reset_backup_link
  capture grow-090-size-enospc "$ARRAY" --grow "$ARRAY" --size=512M
  wait_idle "$ARRAY"
  snapshot_state grow-090-size-enospc "$ARRAY"
  snapshot_state grow-090-size-enospc-idle "$ARRAY"
  save_super0 grow-090-size-enospc-prestop "${loops[@]:0:4}"
  stop_array grow-090-size-enospc-stop
  save_super0 grow-090-size-enospc "${loops[@]:0:4}"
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

  # --grow 的“没得可改”门族与 raid1 盘数捷径（VM g137 两侧真值）：
  #   mdadm.c:1644-1647   什么几何都没给 → “no changes to --grow”（rc0，无 verbose 门槛）
  #   Grow.c:2171-2181    几何与现状同值 → “/dev/md127: no change requested”（rc0）
  #   mdadm.c:431-450     --size 0 在解析期就 invalid size（rc2）
  #   Grow.c:1257-1281    raid1 没有 chunk 语义 → chunk size not meaningful for this level
  #   Grow.c:1883-1888    --size 与其它几何变更互斥
  #   Grow.c:1944-1956    抬盘数先算 spare 预算 → Need 1 spare to avoid degraded array
  #   mdadm.c:1617-1628   只给 --add 走 Grow_Add_device，只对 linear 有效
  create_array growgate-base raid1 2
  capture grow-none "$ARRAY" --grow "$ARRAY"
  capture grow-samelevel "$ARRAY" --grow "$ARRAY" --level raid1
  capture grow-samedisks "$ARRAY" --grow "$ARRAY" --raid-devices 2
  capture grow-samedisks-add "$ARRAY" --grow "$ARRAY" --raid-devices 2 --add "${loops[2]}"
  capture grow-size-same "$ARRAY" --grow "$ARRAY" --size 64M
  capture grow-size-zero "$ARRAY" --grow "$ARRAY" --size 0
  capture grow-raid1-chunk "$ARRAY" --grow "$ARRAY" --chunk 128
  capture grow-size-disks "$ARRAY" --grow "$ARRAY" --size 32M --raid-devices 3
  capture grow-nospare "$ARRAY" --grow "$ARRAY" --raid-devices 3
  capture grow-add-plain "$ARRAY" --grow "$ARRAY" --add "${loops[2]}"
  snapshot_state grow-gate-end "$ARRAY"
  stop_array grow-gate-stop
  reset_members

  # Grow.c:3229-3268 的 backup_blocks==0 捷径：raid1 改盘数不备份不重塑，三行
  # “… set to …” 是 printf（stdout），失败时只报 mdadm: failed to set raid disks（rc1）。
  # VM g137 p2/q2/r1 两侧真值：无 spare 时 --force 直接把 raid_disks 抬到 3（阵列随即
  # 变 degraded），有 spare 时先 --manage --add 再抬盘数会走一次重建。
  create_array growr1f-base raid1 2
  capture growr1-force "$ARRAY" --grow "$ARRAY" --raid-devices 3 --force
  wait_idle "$ARRAY"
  snapshot_state growr1-force-idle "$ARRAY"
  capture growr1-cut "$ARRAY" --grow "$ARRAY" --raid-devices 2
  snapshot_state growr1-cut-end "$ARRAY"
  stop_array growr1f-stop
  reset_members

  create_array growr1s-base raid1 2
  capture growr1-spare "$ARRAY" --manage "$ARRAY" --add "${loops[2]}"
  wait_idle "$ARRAY"
  capture growr1-disks "$ARRAY" --grow "$ARRAY" --raid-devices 3
  wait_idle "$ARRAY"
  snapshot_state growr1-disks-idle "$ARRAY"
  capture growr1-detail "$ARRAY" --detail "$ARRAY"
  save_super growr1-detail "${loops[@]:0:3}"
  stop_array growr1s-stop
  reset_members

  # linear 的 --grow 族（VM g137 s1-s9/t1 两侧真值）：
  #   Grow.c:98-272        Grow_Add_device 只改新盘槽位与 raid_disks，成功时一个字都不输出
  #   super1.c:1292-1350   新盘 dev_roles[i]=i、每台回写 raid_disks=nd+1
  #   mdadm.c:1620-1623    --add 与 --size/--bitmap 同给 → --add cannot be used with …
  #   Grow.c:1285-1292     LINEAR 只认 --add：--raid-devices/--level 各报一句（rc1）
  #   Grow.c:1985-2165     --size 仍先进容量段，由内核否决 → Cannot set device size …
  #   Grow.c:1257-1281     --chunk 在级别 switch 之前 → chunk size not meaningful
  #   super1.c:370-391     examine 的 `level > 0` 是无符号比较，linear 只缺 Array Size
  #                        一行，Used Dev Size 仍在（capture 里的 --examine 靠 cross_examine 比对）
  create_array growlin-base linear 2
  capture growlin-add "$ARRAY" --grow "$ARRAY" --add "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state growlin-add "$ARRAY"
  save_super growlin-add "${loops[@]:0:3}"
  capture growlin-add2 "$ARRAY" --grow "$ARRAY" --add "${loops[3]}"
  wait_idle "$ARRAY"
  snapshot_state growlin-add2 "$ARRAY"
  save_super growlin-add2 "${loops[@]:0:4}"
  capture growlin-add-size "$ARRAY" --grow "$ARRAY" --add "${loops[4]}" --size 32M
  capture growlin-disks "$ARRAY" --grow "$ARRAY" --raid-devices 4
  capture growlin-size "$ARRAY" --grow "$ARRAY" --size 32M
  capture growlin-level "$ARRAY" --grow "$ARRAY" --level raid1
  capture growlin-chunk "$ARRAY" --grow "$ARRAY" --chunk 128
  capture growlin-disks-same "$ARRAY" --grow "$ARRAY" --raid-devices 2
  capture growlin-bitmap-add "$ARRAY" --grow "$ARRAY" --bitmap=internal --add "${loops[5]}"
  snapshot_state growlin-end "$ARRAY"
  save_super growlin-prestop "${loops[@]:0:5}"
  stop_array growlin-stop
  reset_members

  # ---- reshape 在途超级块的装配族（VM g143 两侧真值逐字对齐）----
  # 只测三类不会让内核真起 reshape 的形状：
  #   1) Assemble.c:1846-1894 的 restore 块就地 goto out（SET_ARRAY_INFO 都没发，
  #      Grow.c:4691-4745 只在备盘尾部扫备份）；
  #   2) Assemble.c:1186-1196 start_array 的 Need a backup file 门；
  #   3) super1.c:1516-1523 的 revert 捷径先清掉 RESHAPE_ACTIVE 再按普通阵列启动。
  # 反例（带着 RESHAPE_ACTIVE 交给 RUN_ARRAY）一律不测：g135 那样会把 VM 打成内核 hang。
  # S 族：缩容途中（sb->raid_disks=3 是新值，getinfo_super1 按 delta<0 抬回 4，
  # super1.c:1135-1152），critical section 在盘尾，old_disks==cnt 使扫描一轮都不跑。
  reshape_setup 3 -1 0 1 64
  capture res-shrink-plain "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:4}"
  save_super res-shrink-plain "${loops[@]:0:4}"
  reshape_teardown

  # -vv 才打得出的 Grow_restart 播报族（“has an active reshape - checking …”、
  # “Failed to find backup of critical section”）。
  reshape_setup 3 -1 0 1 64
  capture res-shrink-verbose "$ARRAY" --assemble -vv "$ARRAY" "${loops[@]:0:4}"
  save_super res-shrink-verbose "${loops[@]:0:4}"
  reshape_teardown

  # --invalid-backup 只抹 Grow_restart 失败带来的 err（Assemble.c:1891-1893）：错误
  # 消失后装配继续往下走，落到 start_array 的备份门上（Assemble.c:1186-1196）。这里
  # 不带 --update，所以只有两行，没有那句 revert 补句（VM g143 s3 真值）。
  reshape_setup 3 -1 0 1 64
  capture res-shrink-invalid "$ARRAY" --assemble --invalid-backup "$ARRAY" "${loops[@]:0:4}"
  save_super res-shrink-invalid "${loops[@]:0:4}"
  reshape_teardown

  # --update=revert-reshape 的普通支（super1.c:1526-1578）：delta<0 时不能走捷径，
  # 盘上改成 new_* 换向后的布局，再卡在备份门上。
  reshape_setup 3 -1 0 1 64
  capture res-shrink-revert "$ARRAY" --assemble --update=revert-reshape "$ARRAY" "${loops[@]:0:4}"
  save_super res-shrink-revert "${loops[@]:0:4}"
  reshape_teardown

  # delta_disks 是 __u32（super1.c:45），所以 delta=-1 也过 `> 0` 门——这一支盘上
  # 写成 fm=0 / raid_disks 抬回新值且不换 layout、chunk（VM g143 s5 真值：会真的起阵）。
  reshape_setup 3 -1 0 1 64
  capture res-shrink-revert-invalid "$ARRAY" --assemble --update=revert-reshape \
    --invalid-backup "$ARRAY" "${loops[@]:0:4}"
  wait_idle "$ARRAY"
  snapshot_state res-shrink-revert-invalid-idle "$ARRAY"
  save_super res-shrink-revert-invalid "${loops[@]:0:4}"
  reshape_teardown

  # 给了 --backup-file 但文件不存在：只报一句 inaccessible，且不再补
  # “Possibly you needed to specify the --backup-file”（Assemble.c:4733-4741）。
  reshape_setup 3 -1 0 1 64
  capture res-shrink-backupfile "$ARRAY" --assemble \
    --backup-file="$SUITE_TMP/no-such-backup" "$ARRAY" "${loops[@]:0:4}"
  save_super res-shrink-backupfile "${loops[@]:0:4}"
  reshape_teardown

  # G 族：扩容途中（sb->raid_disks=4 已是新值）。old_disks=4 时扫槽位 3 那一台备盘，
  # -vv 能看到唯一一句 “No backup metadata on device-3”。
  reshape_setup 4 1 0 1 64
  capture res-expand-plain "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:4}"
  save_super res-expand-plain "${loops[@]:0:4}"
  reshape_teardown

  reshape_setup 4 1 0 1 64
  capture res-expand-verbose "$ARRAY" --assemble -vv "$ARRAY" "${loops[@]:0:4}"
  save_super res-expand-verbose "${loops[@]:0:4}"
  reshape_teardown

  reshape_setup 4 1 0 1 64
  capture res-expand-revert "$ARRAY" --assemble --update=revert-reshape "$ARRAY" "${loops[@]:0:4}"
  save_super res-expand-revert "${loops[@]:0:4}"
  reshape_teardown

  # delta>0 且位还开着 → NOBACKUP 捷径把超级块清成普通阵列，装配真的会启动。
  reshape_setup 4 1 0 1 64
  capture res-expand-revert-invalid "$ARRAY" --assemble --update=revert-reshape \
    --invalid-backup "$ARRAY" "${loops[@]:0:4}"
  wait_idle "$ARRAY"
  snapshot_state res-expand-revert-invalid-idle "$ARRAY"
  capture res-expand-revert-invalid-detail "$ARRAY" --detail "$ARRAY"
  save_super res-expand-revert-invalid "${loops[@]:0:4}"
  reshape_teardown

  # B 族：只换 layout/chunk（delta==0）。带 BACKWARDS 位（32）时 super1.c:1516 的
  # 捷径不适用，落普通反转支，RESHAPE_ACTIVE 位还在 -> 卡在 start_array 的备份门上，
  # 三行（第三行是 --update=revert-reshape 的补句）；不带 BACKWARDS 时 delta==0 也过
  # 捷径，位被清成普通阵列，装配真的会启动（VM g143 b1/b3 真值）。
  reshape_setup 4 0 32 1 64
  capture res-back-revert-invalid "$ARRAY" --assemble --update=revert-reshape \
    --invalid-backup "$ARRAY" "${loops[@]:0:4}"
  save_super res-back-revert-invalid "${loops[@]:0:4}"
  reshape_teardown

  reshape_setup 4 0 32 1 64
  capture res-back-revert "$ARRAY" --assemble --update=revert-reshape "$ARRAY" "${loops[@]:0:4}"
  save_super res-back-revert "${loops[@]:0:4}"
  reshape_teardown

  reshape_setup 4 0 0 1 64
  capture res-nooffset-revert-invalid "$ARRAY" --assemble --update=revert-reshape \
    --invalid-backup "$ARRAY" "${loops[@]:0:4}"
  wait_idle "$ARRAY"
  snapshot_state res-nooffset-revert-invalid-idle "$ARRAY"
  capture res-nooffset-revert-invalid-detail "$ARRAY" --detail "$ARRAY"
  save_super res-nooffset-revert-invalid "${loops[@]:0:4}"
  reshape_teardown

  # 纯读侧：在途 reshape 的超级块必须改变 --examine/--query 的文本（Get.c 的
  # Reshape pos'n / Delta Devices / New Layout / New Chunksize 四段）。
  reshape_setup 4 1 0 1 64
  capture res-examine "$ARRAY" --examine "${loops[0]}"
  cross_examine res-examine "$OTHER_BIN" "${loops[0]}"
  capture res-query "$ARRAY" --query "${loops[0]}"
  reshape_teardown

  # F 族：--freeze-reshape 在 1.x 上是死参数（VM g145）。c->freeze_reshape 只有一个
  # 消费者——Assemble.c:1200-1202 递给 Grow_continue 的那个入参，而那一支必须先让
  # Grow_restart 成功（Assemble.c:1893 失败就 goto out）；能到的形状里上游的输出与
  # 不带该旗标逐字相同（与上面的 res-shrink-* 互为对照）。
  reshape_setup 3 -1 0 1 64
  capture res-frz-plain "$ARRAY" --assemble --freeze-reshape "$ARRAY" "${loops[@]:0:4}"
  save_super res-frz-plain "${loops[@]:0:4}"
  reshape_teardown

  reshape_setup 3 -1 0 1 64
  capture res-frz-invalid "$ARRAY" --assemble --freeze-reshape --invalid-backup \
    "$ARRAY" "${loops[@]:0:4}"
  save_super res-frz-invalid "${loops[@]:0:4}"
  reshape_teardown

  # I 族：逐台 --incremental 到第四台才过 enough()（Incremental.c:518-525），然后
  # 撞上 Incremental.c:551-556 的 reshape 拒绝门：两行文案 + rc1，而且 out:（630-640）
  # 只 close，没有 STOP_ARRAY 回滚，阵列留在 inactive 四盘（VM g146 真值）。
  reshape_setup 3 -1 0 1 64
  capture incres-a "$ARRAY" --incremental "${loops[0]}"
  capture incres-b "$ARRAY" --incremental "${loops[1]}"
  capture incres-c "$ARRAY" --incremental "${loops[2]}"
  capture incres-d "$ARRAY" --incremental --freeze-reshape "${loops[3]}"
  capture incres-detail "$ARRAY" --detail "$ARRAY"
  save_super incres-d "${loops[@]:0:4}"
  reshape_teardown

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

  # WaitClean() 对内部元数据阵列是“立即退 0”的 no-op（Monitor.c:1383-1386 的
  # !is_subarray(text_version)，sysfs.c:155-163 把 1.x 原样存成 “1.2”），即使正在同步
  # 也不等。为避免“两侧都在毫秒内跑完”的竞态，先把同步限速到 1KiB/s 再发 check。
  create_array wait-clean-base raid1 2
  echo 1 >"/sys/block/${ARRAY#/dev/}/md/sync_speed_max" 2>/dev/null || true
  capture wait-clean-check "$ARRAY" --action=check "$ARRAY"
  capture wait-clean-busy "$ARRAY" --wait-clean "$ARRAY"
  stop_array wait-clean-stop
  reset_members

  # --quiet/-q 的上游门槛是 c->verbose >= 0（Create/Manage/Stop 的常规提示）以及
  # verbose > 0（brief 的 level=/devices= 附加字段）：两侧必须同样静默，
  # 但退出码与阵列状态必须保持一致。
  capture quiet-create "$ARRAY" --quiet --create "$ARRAY" --level 1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  capture quiet-brief "$ARRAY" --detail --brief --verbose --quiet "$ARRAY"
  capture quiet-manage-fail "$ARRAY" --quiet --manage "$ARRAY" --fail "${loops[1]}"
  # VM g147：--fail 返回瞬间上游自己也会拍到 faulty,blocked（6 轮里 5 轮），两侧谁
  # 被拍到取决于时序而不是语义。跟 inspect-fail / manage-fail 同一惯例：等 sync_action
  # 回 idle 后再拍一张作为判定用，立即那张只留作诊断。
  wait_idle "$ARRAY"
  snapshot_state quiet-manage-fail-idle "$ARRAY"
  capture quiet-stop "$ARRAY" --quiet --stop "$ARRAY"
  save_super quiet "${loops[@]:0:2}"
  reset_members

  create_array incremental-base raid1 2
  stop_array incremental-base-stop
  capture incremental "$ARRAY" --incremental "$ARRAY"
  # 内核异步启动阵列节点，轮询避免刚返回时目录未出现的竞态。4s 在 VM 上会偶发不够：
  # 上游那一轮超时后整条 incremental-stop 对比直接消失（案例数从 152 变成 151），
  # 而候选那一轮又能看到节点，形成只在参考侧缺失的假差异。放宽到 10s。
  for _ in $(seq 1 100); do
    [[ -e /sys/block/md124 ]] && break
    sleep 0.1
  done
  if [[ -e /sys/block/md124 ]]; then
    wait_idle "$ARRAY"
    stop_array incremental-stop
  fi
  reset_members

  # --- 本轮对齐入口的真设备对跑 ---
  # 裸设备名默认 Query（mdadm.c:1257）、--detail --no-devices（Detail.c:277）、
  # --examine-badblocks（super1.c:897）、-X 无内部位图（bitmap.c:183）、
  # --run 的三种形态（已运行/已装配未运行/节点不存在）。
  create_array align-base raid1 2
  capture align-query-bare "$ARRAY" "$ARRAY"
  capture align-detail-nodev "$ARRAY" --detail --no-devices "$ARRAY"
  capture align-detail-nodev-export "$ARRAY" --detail --no-devices --export "$ARRAY"
  capture align-badblocks-v1 "" --examine-badblocks "${loops[0]}"
  capture align-bitmap-none "$ARRAY" -X "$ARRAY"
  capture align-bitmap-none-brief "$ARRAY" --examine-bitmap --brief "$ARRAY"
  capture align-run-active "$ARRAY" --run "$ARRAY"
  # 已装配但未运行：阵列节点还在、块设备大小为 0，上游按 map、候选按 mdstat 都要
  # 把它以 read-auto 拉起（Incremental.c:1406）。
  write_array_state "$ARRAY" inactive
  capture align-run-inactive "$ARRAY" --run "$ARRAY"
  wait_idle "$ARRAY"
  snapshot_state align-run-inactive-idle "$ARRAY"
  capture align-run-gone "$ARRAY" --run /dev/md254
  # --stop --scan 与设备名同时给出：misc_list 打开设备后才报错，且不会真的停阵列。
  capture align-stop-scan-dev "$ARRAY" --stop --scan "$ARRAY"
  capture align-wait-clean-scan "$ARRAY" --wait-clean --scan
  # 非 md 块设备：open 成功但不是 md 阵列，与 “error opening” 是两条不同文案。
  capture align-stop-nonmd "$ARRAY" --stop "${loops[0]}"
  capture align-run-nonmd "$ARRAY" --run "${loops[0]}"
  capture align-detail-nonmd "$ARRAY" --detail "${loops[0]}"
  stop_array align-base-stop
  reset_members

  # --- 内部位图（Create.c:1167 / Grow.c:275 Grow_addbitmap）---
  # 位图只有“落盘算术 + 内核装载”两处都对齐才算真对齐，所以每步同时留三类证据：
  # save_super 里的 bitmap_super 原始字段、-X / --examine / --detail 文本、
  # snapshot_state 记录的 /sys/block/mdX/md/bitmap/*。
  create_array bitmap-internal raid1 2 --bitmap=internal
  capture bitmap-internal-x "" --examine-bitmap "${loops[0]}"
  stop_array bitmap-internal-stop
  save_super bitmap-internal-stopped "${loops[@]:0:2}"
  reset_members

  # 显式 chunk + write-behind + delay：三个参数分别落在 bitmap_super 的
  # chunksize / write_behind / daemon_sleep，并与 sysfs 的装载结果一致。
  create_array bitmap-chunk raid1 2 --bitmap=internal --bitmap-chunk=128K \
    --write-behind=256 --delay=10
  capture bitmap-chunk-x "" --examine-bitmap "${loops[0]}"
  stop_array bitmap-chunk-stop
  reset_members

  # raid10 的位图容量要按 ncopies 折算（Grow.c:368-370），漏了会得到 4 倍的
  # chunksize；同时 raid10 的 layout=f2 会让 ncopies = (layout&255)*((layout>>8)&255)。
  create_array bitmap-raid10 raid10 4 --chunk=32K --layout=f2 --bitmap=internal
  capture bitmap-raid10-x "" --examine-bitmap "${loops[0]}"
  stop_array bitmap-raid10-stop
  reset_members

  # 在线增删位图：同轮两次添加、与几何变更叠加、去掉不存在的位图、去掉后再加。
  create_array bitmap-grow-base raid1 2
  capture bitmap-grow-add "$ARRAY" --grow "$ARRAY" --bitmap=internal
  wait_idle "$ARRAY"
  snapshot_state bitmap-grow-add-idle "$ARRAY"
  save_super bitmap-grow-add "${loops[@]:0:2}"
  capture bitmap-grow-add-detail "$ARRAY" --detail "$ARRAY"
  capture bitmap-grow-add-x "" --examine-bitmap "${loops[0]}"
  capture bitmap-grow-twice "$ARRAY" --grow "$ARRAY" --bitmap=internal
  capture bitmap-grow-conflict "$ARRAY" --grow "$ARRAY" --bitmap=internal --chunk=64K
  capture bitmap-grow-disks "$ARRAY" --grow "$ARRAY" --bitmap=internal --raid-devices 3
  # 只给 --add 不给几何变更时上游走 Grow_Add_device（mdadm.c:1617），而它只服务
  # linear 阵列；位图与之同轮只能报 “--add cannot be used with other geometry changes”。
  capture bitmap-grow-with-add "$ARRAY" --grow "$ARRAY" --bitmap=none --add "${loops[2]}"
  capture grow-add-plain "$ARRAY" --grow "$ARRAY" --add "${loops[2]}"
  # --array-size 是 “always impose first”（mdadm.c:1584）：与位图同轮时先生效再改位图。
  capture bitmap-grow-arraysize "$ARRAY" --grow "$ARRAY" --bitmap=internal --array-size 32768
  snapshot_state bitmap-grow-arraysize-idle "$ARRAY"
  capture bitmap-grow-none "$ARRAY" --grow "$ARRAY" --bitmap=none
  wait_idle "$ARRAY"
  snapshot_state bitmap-grow-none-idle "$ARRAY"
  save_super bitmap-grow-none "${loops[@]:0:2}"
  capture bitmap-none-detail "$ARRAY" --detail "$ARRAY"
  capture bitmap-none-x "" --examine-bitmap "${loops[0]}"
  capture bitmap-grow-none-twice "$ARRAY" --grow "$ARRAY" --bitmap=none
  # 去掉后再加：offset_setable 退化路径与 create 路径的 chunk 默认值必须一致。
  capture bitmap-grow-readd "$ARRAY" --grow "$ARRAY" --bitmap=internal
  wait_idle "$ARRAY"
  snapshot_state bitmap-grow-readd-idle "$ARRAY"
  save_super bitmap-grow-readd "${loops[@]:0:2}"
  capture bitmap-readd-detail "$ARRAY" --detail "$ARRAY"
  stop_array bitmap-grow-stop
  save_super bitmap-grow-stopped "${loops[@]:0:2}"
  # 停阵后用 --assemble --bitmap=internal：上游在选项解析阶段只给一句提示然后无视
  # （mdadm.c:1047），位图本身靠超级块的 feature_map 重新装载。
  capture bitmap-assemble "$ARRAY" --assemble "$ARRAY" --run --bitmap=internal \
    "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  snapshot_state bitmap-assemble-idle "$ARRAY"
  capture bitmap-assemble-detail "$ARRAY" --detail "$ARRAY"
  capture bitmap-assemble-x "" --examine-bitmap "${loops[0]}"
  # 已有内部位图时再加外部位图：GET_BITMAP_FILE 为空但 BITMAP_PRESENT 已置，
  # 上游只报 bitmap already present（Grow.c:322-336），不会碰文件。
  capture bitmap-external-conflict "$ARRAY" --grow "$ARRAY" --bitmap "$SUITE_TMP/conflict-bitmap"
  stop_array bitmap-external-conflict-stop
  reset_members

  # --- 外部位图文件（bitmap.c:428 CreateBitmap + md.c:7336 set_bitmap_file）---
  # create / build / grow 三个入口各自建文件：UUID 分别来自超级块模板、全 0（
  # Build.c:163 传 NULL）、成员盘 load_super；文件字节用 -X 逐字段对跑，装载
  # 状态看 --detail 的 Intent Bitmap 与 /sys/block/mdX/md/bitmap/*。
  create_array bitmap-external-create raid1 2 --bitmap "$SUITE_TMP/create-bitmap"
  capture bitmap-external-create-x "" --examine-bitmap "$SUITE_TMP/create-bitmap"
  # Create.c:1330 的 abort_locked 不做 STOP_ARRAY，位图挂载失败后节点以 0 盘 inactive
  # 形态留下，detail 走 Detail.c:111 的 sysfs 兜底；brief/export 同样不能补 UUID。
  capture bitmap-external-create-brief "$ARRAY" --detail --brief "$ARRAY"
  capture bitmap-external-create-export "$ARRAY" --detail --export "$ARRAY"
  snapshot_state bitmap-external-create-idle "$ARRAY"
  stop_array bitmap-external-create-stop
  reset_members

  capture bitmap-external-build "$ARRAY" --build "$ARRAY" --level raid1 --raid-devices 2 \
    --run --bitmap "$SUITE_TMP/build-bitmap" "${loops[0]}" "${loops[1]}"
  capture bitmap-external-build-x "" --examine-bitmap "$SUITE_TMP/build-bitmap"
  capture bitmap-external-build-detail "$ARRAY" --detail "$ARRAY"
  stop_array bitmap-external-build-stop
  reset_members

  create_array bitmap-external-base raid1 2
  # 目录不存在 → fopen 失败文案；空文件已存在且没 --force → already exists。
  capture bitmap-external-nodir "$ARRAY" --grow "$ARRAY" --bitmap "$SUITE_TMP/no-dir/bitmap"
  : >"$SUITE_TMP/used-bitmap"
  capture bitmap-external-exists "$ARRAY" --grow "$ARRAY" --bitmap "$SUITE_TMP/used-bitmap"
  capture bitmap-external "$ARRAY" --grow "$ARRAY" --bitmap "$SUITE_TMP/external-bitmap"
  wait_idle "$ARRAY"
  snapshot_state bitmap-external-idle "$ARRAY"
  capture bitmap-external-x "" --examine-bitmap "$SUITE_TMP/external-bitmap"
  capture bitmap-external-detail "$ARRAY" --detail "$ARRAY"
  # 已挂外部位图再加一次 → already has a bitmap（Grow.c:322）；--bitmap=none 走
  # SET_BITMAP_FILE(-1)，而外部位图不会置 BITMAP_PRESENT（md.c:6920 只认 offset）。
  capture bitmap-external-twice "$ARRAY" --grow "$ARRAY" --bitmap "$SUITE_TMP/external-bitmap"
  capture bitmap-external-none "$ARRAY" --grow "$ARRAY" --bitmap=none
  wait_idle "$ARRAY"
  snapshot_state bitmap-external-none-idle "$ARRAY"
  capture bitmap-external-none-detail "$ARRAY" --detail "$ARRAY"
  capture bitmap-external-none-twice "$ARRAY" --grow "$ARRAY" --bitmap=none
  stop_array bitmap-external-stop
  # 停阵后用 -b 重新装配：解析阶段 open(O_RDWR) 的句柄直接交给 SET_BITMAP_FILE
  # （mdadm.c:1047 / Assemble.c:1052），位图文件的 UUID 必须与阵列一致。
  # 空壳先钉住：start_array 在 ADD_NEW_DISK 之前就被 SET_BITMAP_FILE 打回来
  # （Assemble.c:1052-1056），Assemble.c:1917-1918 的 STOP_ARRAY 回滚把刚建的 mddev
  # 拆掉；壳不在时这一步会不会留下 /dev/md124 残节点，取决于 udev 有没有在最后一个
  # fd 关掉前后重建过节点（parity-v31 的 bitmap-external-final 就是这样一侧报
  # “stopped”、一侧报 “error opening”）。
  ensure_md_shell "$ARRAY"
  capture bitmap-external-assemble "$ARRAY" --assemble "$ARRAY" --run \
    --bitmap "$SUITE_TMP/external-bitmap" "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  snapshot_state bitmap-external-assemble-idle "$ARRAY"
  capture bitmap-external-assemble-detail "$ARRAY" --detail "$ARRAY"
  stop_array bitmap-external-final
  reset_members

  # --incremental 的三个入口：--scan 需要 --run、--scan 与设备名互斥、--fail 走
  # IncrementalRemove（先 read-auto 降级，再 fail + 热移除）。
  create_array incfail-base raid1 2
  capture align-inc-scan-norun "$ARRAY" --incremental --scan
  capture align-inc-scan-dev "$ARRAY" --incremental --scan --run "$ARRAY"
  capture align-inc-scan-run "$ARRAY" --incremental --scan --run
  capture align-inc-scan-fail "$ARRAY" --incremental --scan --run --fail
  capture align-inc-fail-file "$ARRAY" --incremental --fail "${loops[0]}"
  capture align-inc-fail-noarray "$ARRAY" --incremental --fail raidman-nosuch-dev
  capture align-inc-fail "$ARRAY" --incremental --fail "${loops[0]#/dev/}"
  wait_idle "$ARRAY"
  snapshot_state align-inc-fail-idle "$ARRAY"
  stop_array incfail-base-stop
  reset_members

  # ReadMe.c 里与规范拼写共用同一个 val 的长选项必须走同一条建阵路径，
  # 超级块逐字段一致；最后用 --stop --scan 拆掉（上游会因此静默，候选也必须静默）。
  capture alias-create "$ARRAY" --create "$ARRAY" --level raid5 --parity left-asymmetric \
    --raid-disks 3 --spare-disks 1 --rounding 64K --metadata 1.2 --size 64M \
    --assume-clean --run "${loops[@]:0:4}"
  wait_idle "$ARRAY"
  capture alias-detail "$ARRAY" --detail "$ARRAY"
  save_super alias-create "${loops[@]:0:4}"
  capture alias-stop-scan "$ARRAY" --stop --scan
  reset_members

  # util.c:351 parse_size 的语法在 getopt 阶段就定生死（mdadm.c:371-482）：非法取值退 2
  # 且不碰设备，合法取值必须一路走到建阵。真值表来自 .state/size-grammar-probe.sh。
  capture grammar-size-lower "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size 4g "${loops[0]}" "${loops[1]}"
  capture grammar-size-sector-floor "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size 1s "${loops[0]}" "${loops[1]}"
  capture grammar-size-upper-max "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size MAX "${loops[0]}" "${loops[1]}"
  capture grammar-size-hex "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size 0x1000 "${loops[0]}" "${loops[1]}"
  capture grammar-size-trailing-space "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size "16384 " "${loops[0]}" "${loops[1]}"
  capture grammar-size-repeated "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size 64 --size 32 "${loops[0]}" "${loops[1]}"
  capture grammar-chunk-lower "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --chunk 4k "${loops[0]}" "${loops[1]}" "${loops[2]}"
  capture grammar-chunk-odd "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --chunk 3s "${loops[0]}" "${loops[1]}" "${loops[2]}"
  capture grammar-chunk-repeated "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --chunk 64K --chunk 128K "${loops[0]}" "${loops[1]}" "${loops[2]}"
  capture grammar-data-offset-zero "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --data-offset 0 "${loops[0]}" "${loops[1]}"
  capture grammar-data-offset-repeated "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --data-offset 8s --data-offset 16s "${loops[0]}" "${loops[1]}"
  capture grammar-array-size-upper "$ARRAY" --grow "$ARRAY" --array-size MAX
  capture grammar-array-size-lower "$ARRAY" --grow "$ARRAY" --array-size 64k
  capture grammar-array-size-repeated "$ARRAY" --grow "$ARRAY" --array-size 64 --array-size 128
  # --data-offset variable 只在 mode == CREATE 时被认（mdadm.c:473），GROW 下落到 parse_size。
  capture grammar-grow-data-offset-variable "$ARRAY" --grow "$ARRAY" --data-offset variable
  reset_members

  # 解析阶段放行的写法必须真走得下去：--chunk 非 2 的幂交给内核 RUN_ARRAY 拒绝，
  # 上游还要补一行 cont_err（Build.c:187/Create.c:1300）。raid0 和 raid5 的 run 都会
  # 先校 chunk_size，两边文案不同（Create 是 “RUN_ARRAY failed”、Build 同句但走 stderr），
  # 所以 build 走 raid0、create 走 raid5 各覆盖一处。
  capture grammar-build-chunk-not-pow2 "$ARRAY" --build "$ARRAY" --level raid0 --raid-devices 3 \
    --chunk 100 --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
  capture grammar-build-chunk-not-pow2-detail "$ARRAY" --detail "$ARRAY"
  stop_array grammar-build-chunk-stop
  reset_members
  capture grammar-create-chunk-not-pow2 "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --metadata 1.2 --size 64M --chunk 100 --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
  capture grammar-create-chunk-not-pow2-detail "$ARRAY" --detail "$ARRAY"
  stop_array grammar-create-chunk-stop
  reset_members

  # mdadm.c:485-512 的 --level 三道检查：dup 用第二次出现的原始文本、非法级别照 maps.c:88
  # pers[] 表、BUILD 只允许 0/linear/1/multipath/faulty/10，三句都 exit(2) 且不碰设备。
  capture grammar-level-invalid "$ARRAY" --create "$ARRAY" --level bogus --raid-devices 2 \
    "${loops[0]}" "${loops[1]}"
  capture grammar-level-repeated "$ARRAY" --create "$ARRAY" --level raid1 --level raid5 --raid-devices 2 \
    "${loops[0]}" "${loops[1]}"
  capture grammar-build-level-not-permitted "$ARRAY" --build "$ARRAY" --level raid5 --raid-devices 3 \
    --chunk 64K --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
  reset_members

  # maps.c:92/95 的 stripe/mirror 是 raid0/raid1 的别名，必须与 raid0/raid1 建出同样的阵。
  capture grammar-level-alias-mirror "$ARRAY" --create "$ARRAY" --level mirror --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  capture grammar-level-alias-mirror-detail "$ARRAY" --detail "$ARRAY"
  save_super grammar-level-alias-mirror "${loops[0]}" "${loops[1]}"
  stop_array grammar-level-alias-mirror-stop
  reset_members

  # --size max（Build.c:89/Create.c:654 归 0）与 --data-offset variable（VARIABLE_OFFSET）
  # 都要与不给该选项一样能建阵，超级块逐字段对齐。这里必须带 --assume-clean：否则两侧都
  # 会起后台 recovery，events/utime 随进度每秒变一次（md.c:9320-9340），盖过本例要校的语法。
  capture grammar-create-size-max "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --size max --assume-clean --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  capture grammar-create-size-max-detail "$ARRAY" --detail "$ARRAY"
  save_super grammar-create-size-max "${loops[0]}" "${loops[1]}"
  stop_array grammar-create-size-max-stop
  reset_members

  capture grammar-create-variable-offset "$ARRAY" --create "$ARRAY" --level raid1 \
    --raid-devices 2 --data-offset variable --assume-clean --run "${loops[0]}" "${loops[1]}"
  wait_idle "$ARRAY"
  capture grammar-create-variable-offset-detail "$ARRAY" --detail "$ARRAY"
  save_super grammar-create-variable-offset "${loops[0]}" "${loops[1]}"
  stop_array grammar-create-variable-offset-stop

  # G5：不给 --assume-clean 的满盘 raid1 是脏的（Create.c:1055-1066 的四条 clean 判据都
  # 不命中），必须真触发一轮内核 recovery；只比“是否起过同步”和同步结束后的快照。
  capture create-sync-raid1 "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --run "${loops[0]}" "${loops[1]}"
  observe_recovery create-sync-raid1 "$ARRAY"
  wait_idle "$ARRAY"
  capture create-sync-raid1-idle "$ARRAY" --detail "$ARRAY"
  stop_array create-sync-raid1-stop
  reset_members

  # raid10 同样落在判据之外（level>0、无缺盘）；raid5 满盘则由 Create.c:982-996 把最后
  # 一块在役盘改成缺盘走 reconstruct，超级块是 clean 但内核照旧跑一轮 recover。
  capture create-sync-raid10 "$ARRAY" --create "$ARRAY" --level raid10 --raid-devices 4 \
    --metadata 1.2 --size 32M --run "${loops[0]}" "${loops[1]}" "${loops[2]}" "${loops[3]}"
  observe_recovery create-sync-raid10 "$ARRAY"
  wait_idle "$ARRAY"
  capture create-sync-raid10-idle "$ARRAY" --detail "$ARRAY"
  stop_array create-sync-raid10-stop
  reset_members

  capture create-sync-raid5 "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --metadata 1.2 --size 32M --run "${loops[0]}" "${loops[1]}" "${loops[2]}"
  observe_recovery create-sync-raid5 "$ARRAY"
  wait_idle "$ARRAY"
  capture create-sync-raid5-idle "$ARRAY" --detail "$ARRAY"
  stop_array create-sync-raid5-stop
  reset_members

  # ---- Create.c:849-881 的四条盘检（g72 取证）----
  # check_ext2：两行“appears to contain an ext2fs file system / size=..K  mtime=..”，
  # 位置在 check_reiser/check_raid 之前，且只在几何合格的盘上跑。
  reset_fs_members
  mkfs.ext4 -q -F -m 0 -L parity "${loops[0]}" >/dev/null 2>&1 || fail "mkfs.ext4 失败"
  capture create-fs-ext4 "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array create-fs-ext4-stop

  # check_reiser：cont_err 是“size = %lluK”（等号两边都有空格），值 = 头 4 字节 * 4。
  reset_fs_members
  make_reiser_magic "${loops[0]}"
  capture create-fs-reiser "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array create-fs-reiser-stop

  # check_raid 的 mbr 支 + check_partitions(0,0)（1.2 是前置元数据）：连打两条 partition table。
  reset_fs_members
  make_dos_table "${loops[0]}"
  capture create-fs-dos "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array create-fs-dos-stop

  # 同现场不给 --run：warn 走到 Create.c:969 的 ask()，EOF → create aborted. 且不碰盘。
  make_dos_table "${loops[0]}"
  capture create-fs-dos-norun "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean "${loops[@]:0:2}"
  stop_if_active "$ARRAY"

  # 回答 y 则照常建（util.c:736 只看首字符），提示串排在所有告警之后。
  make_dos_table "${loops[0]}"
  printf 'y\n' >"$CURRENT_DIR/fs-dos-yes.in"
  CAPTURE_STDIN="$CURRENT_DIR/fs-dos-yes.in"
  capture create-fs-dos-yes "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean "${loops[@]:0:2}"
  unset CAPTURE_STDIN
  wait_idle "$ARRAY"
  capture create-fs-dos-yes-detail "$ARRAY" --detail "$ARRAY"
  stop_array create-fs-dos-yes-stop

  # --run --quiet 使 Create.c:848 的整段门槛为假：四条 check 与 Note 都不跑。
  make_dos_table "${loops[0]}"
  capture create-fs-dos-quiet "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run --quiet "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array create-fs-dos-quiet-stop

  # GPT：get_last_partition_end 经 get_gpt_last_partition_end（loop 上 BLKSSZGET 可用）；
  # super-gpt/super-mbr 的 getinfo ctime 都是 0，guess_super 平手时按 superlist 序取 mbr。
  reset_fs_members
  make_gpt_table "${loops[0]}"
  capture create-fs-gpt "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array create-fs-gpt-stop

  # 0.90 不是 “1.x”，raid1 走 (freesize*2, s->size*2)：endofpart=524288 压得上盘尾
  # 预留（freesize*2=524160）→ “metadata will over-write last partition”。
  reset_fs_members
  make_dos_table "${loops[0]}"
  capture create-fs-m90-dos "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 0.90 --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  capture create-fs-m90-dos-detail "$ARRAY" --detail "$ARRAY"
  save_super create-fs-m90-dos "${loops[@]:0:2}"
  stop_array create-fs-m90-dos-stop

  # 1.0 + 小分区：endofpart=34816 比得上本盘空闲容量，也没给 --size → 三条都不成立，
  # 只剩 check_raid 的“partition table exists on”。
  reset_fs_members
  make_dos_small "${loops[0]}"
  capture create-fs-m10-dos-small "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.0 --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array create-fs-m10-dos-small-stop

  # raid5 的分区“没有意义”→ 第三支 (0,0)，两条 partition table 与 1.2 的前置支同形。
  reset_fs_members
  make_dos_table "${loops[0]}"
  capture create-fs-raid5-dos "$ARRAY" --create "$ARRAY" --level raid5 --raid-devices 3 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[0]}" "${loops[1]}" missing
  wait_idle "$ARRAY"
  stop_array create-fs-raid5-dos-stop
  reset_fs_members

  # ---- 盘上超级块校验和被抹掉（g90/g91 取证）----
  # 上游读侧不校 csum：load_super1（super1.c:2315-2337）与 load_super0
  # （super0.c:1055-1069）只看 magic/major_version（1.x 再多查 super_offset），
  # 所以坏盘仍然“认出身份”→ identified as a member，真正把它拒之出局的是内核
  # super_1_load/super_90_load 的 csum 比对（drivers/md/md.c:1759 与 1322），上游
  # 因此打 “failed to add %s to %s: Invalid argument”（A1/A3）而不是“没有超级块”。
  # --dump 是唯一在 mdadm 自己手里失败的链：load_super 放行、copy_metadata 拒接，
  # 所以转储文件先建好再被 unlink（D1）。
  printf 'DEVICE %s\nDEVICE %s\n' "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/csum12.conf"
  capture csum12-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array csum12-stop
  csum_break1 "${loops[0]}" 2
  csum_break1 "${loops[1]}" 2
  save_super csum12-broken "${loops[@]:0:2}"
  capture csum12-examine "" --examine "${loops[@]:0:2}"
  capture csum12-examine-brief "" --examine --brief "${loops[@]:0:2}"
  capture csum12-examine-export "" --examine --export "${loops[0]}"
  capture csum12-query "" --query "${loops[0]}"
  capture csum12-incremental "" --incremental -v -c "$SUITE_TMP/csum12.conf" "${loops[0]}"
  capture csum12-assemble "$ARRAY" --assemble --verbose "$ARRAY" "${loops[@]:0:2}"
  capture csum12-detail "$ARRAY" --detail "$ARRAY"
  stop_array csum12-assemble-stop
  mkdir -p "$SUITE_TMP/csum-dump"
  capture csum12-dump "" --dump "$SUITE_TMP/csum-dump" "${loops[0]}"
  ls -1 "$SUITE_TMP/csum-dump" >"$CURRENT_DIR/csum12-dump.dir" 2>/dev/null || : >"$CURRENT_DIR/csum12-dump.dir"
  capture csum12-zero "" --zero-superblock --force "${loops[0]}"
  capture csum12-examine-zeroed "" --examine "${loops[0]}"
  reset_members

  # 0.90 同一套判定（尾部 64KiB 保留区的 +152），外加 --assemble --scan 与 --dump。
  printf 'DEVICE %s\nDEVICE %s\n' "${loops[0]}" "${loops[1]}" >"$SUITE_TMP/csum90.conf"
  capture csum90-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 0.90 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  stop_array csum90-stop
  csum_break0 "${loops[0]}"
  csum_break0 "${loops[1]}"
  save_super csum90-broken "${loops[@]:0:2}"
  capture csum90-examine "" --examine "${loops[0]}"
  capture csum90-query "" --query "${loops[0]}"
  capture csum90-assemble "$ARRAY" --assemble --verbose "$ARRAY" "${loops[@]:0:2}"
  stop_array csum90-assemble-stop
  csum_break0 "${loops[0]}"
  csum_break0 "${loops[1]}"
  capture csum90-scan "$ARRAY" --assemble --scan -v -c "$SUITE_TMP/csum90.conf"
  stop_array csum90-scan-stop
  csum_break0 "${loops[0]}"
  csum_break0 "${loops[1]}"
  capture csum90-dump "" --dump "$SUITE_TMP/csum-dump" "${loops[0]}"
  ls -1 "$SUITE_TMP/csum-dump" >"$CURRENT_DIR/csum90-dump.dir" 2>/dev/null || : >"$CURRENT_DIR/csum90-dump.dir"
  reset_members

  # 活阵列上的 --grow --bitmap：上游先拿几何再发 ioctl，EINVAL 是内核给的（G1）；
  # 内部位图则完全在用户态算（add_internal_bitmap0 会重算 csum），所以 rc=0（G3）。
  capture csumrun12-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  csum_break1 "${loops[0]}" 2
  csum_break1 "${loops[1]}" 2
  capture csumrun12-grow-external "$ARRAY" --grow --bitmap="$SUITE_TMP/bm12.bin" "$ARRAY"
  capture csumrun12-grow-internal "$ARRAY" --grow --bitmap=internal "$ARRAY"
  capture csumrun12-detail "$ARRAY" --detail "$ARRAY"
  # g132 X1：manage 的“样本超级块”采样在上游也不比 csum（Manage.c:733-766 只要求
  # md_get_disk_info + SYNC + load_super），所以两台在盘成员的 csum 都被抹掉时
  # `--manage --add` 仍应成功写盘，新盘的超级块由 write_init_super1 现算校验和。
  capture csumrun12-manage-add "$ARRAY" --manage "$ARRAY" --add "${loops[2]}"
  wait_idle "$ARRAY"
  snapshot_state csumrun12-manage-add-idle "$ARRAY"
  save_super csumrun12-manage-add "${loops[@]:0:3}"
  stop_array csumrun12-stop
  reset_members

  capture csumrun90-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 0.90 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  csum_break0 "${loops[0]}"
  csum_break0 "${loops[1]}"
  capture csumrun90-grow-internal "$ARRAY" --grow --bitmap=internal "$ARRAY"
  capture csumrun90-grow-external "$ARRAY" --grow --bitmap="$SUITE_TMP/bm90.bin" "$ARRAY"
  capture csumrun90-detail "$ARRAY" --detail "$ARRAY"
  save_super csumrun90-after "${loops[@]:0:2}"
  stop_array csumrun90-stop
  reset_members

  # ---------- cluster-md 位图用例族（--update=nodes / home-cluster / no-bitmap） ----------
  # 读侧：crafted nodes=3, ver=5(clustered), area=0(clean)
  clu_setup 1.2 internal 3 parityclu 5 0
  capture clu-x-read "$ARRAY" --examine-bitmap "${loops[0]}"
  clu_snap clu-x-read 1.2 4 "${loops[@]:0:2}"
  capture clu-x-brief "$ARRAY" --examine-bitmap --brief "${loops[0]}"
  capture clu-examine "$ARRAY" --examine "${loops[0]}"
  capture clu-detail "$ARRAY" --detail "${loops[0]}"
  save_super clu-read "${loops[@]:0:2}"
  reset_members

  # --update=home-cluster：ver=4 的非集群位图只改 cluster_name，不重建槽
  clu_setup 1.2 internal 2 parityv4 4 0
  capture clu-hc-assemble "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=home-cluster --home-cluster=newname
  clu_snap clu-hc-assemble 1.2 3 "${loops[@]:0:2}"
  save_super clu-hc-assemble "${loops[@]:0:2}"
  stop_array clu-hc-stop
  reset_members

  # --update=nodes 扩容：从 3 槽扩到 4 槽
  clu_setup 1.2 internal 3 parityclu 5 0
  capture clu-nodes4-assemble "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=nodes --nodes=4 --home-cluster=growclu
  clu_snap clu-nodes4-assemble 1.2 5 "${loops[@]:0:2}"
  stop_array clu-nodes4-stop
  reset_members

  # --update=nodes 超出空间门（nodes=255，per_node*255 > 512*(data-super)-4096）
  clu_setup 1.2 internal 3 parityclu 5 0
  capture clu-nodes-max "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=nodes --nodes=255 --home-cluster=overflow
  reset_members

  # --update=nodes 在 1.1 上：cluster-md 只支持 1.2，应报错退出
  clu_setup 1.1 internal 2 parity11 5 0
  capture clu-nodes-11 "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=nodes --nodes=3 --home-cluster=testclu
  reset_members

  # --update=no-bitmap on clean clustered bms：resync→MaxSector（可观测，不触发内核同步）
  clu_setup 1.2 internal 2 par-clean 5 0
  for dev in "${loops[@]:0:2}"; do clu_resync "$dev" 1.2 0; done
  capture clu-nobitmap-clean "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=no-bitmap
  save_super clu-nobitmap-clean "${loops[@]:0:2}"
  clu_snap clu-nobitmap-clean 1.2 3 "${loops[@]:0:2}"
  stop_array clu-nobitmap-clean-stop
  reset_members

  # --update=no-bitmap on dirty clustered bms：IsBitmapDirty→true，不推 resync。
  # 阵列启动后内核异步 resync 从 0 开始推进 → resync_offset 非确定性 →
  # 只比 output + bms snap，不比 save_super/state。
  clu_setup 1.2 internal 2 par-dirty 5 255
  for dev in "${loops[@]:0:2}"; do clu_resync "$dev" 1.2 0; done
  capture clu-nobitmap-dirty "" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=no-bitmap
  clu_snap clu-nobitmap-dirty 1.2 3 "${loops[@]:0:2}"
  stop_array clu-nobitmap-dirty-stop
  reset_members

  # --assemble --nodes=N --home-cluster=X：不靠 --update，直接建 clustered 阵列
  clu_setup 1.2 internal - - - 0
  capture clu-asm-nodes "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --nodes=3 --home-cluster=directasm
  clu_snap clu-asm-nodes 1.2 4 "${loops[@]:0:2}"
  save_super clu-asm-nodes "${loops[@]:0:2}"
  stop_array clu-asm-nodes-stop
  reset_members

  # 0.90 元数据的 clustered 读侧（write_bitmap0 路径）
  clu_setup 0.90 internal 2 parity090 5 0
  capture clu090-x-read "$ARRAY" --examine-bitmap "${loops[0]}"
  capture clu090-examine "$ARRAY" --examine "${loops[0]}"
  save_super clu090-read "${loops[@]:0:2}"
  reset_members

  # 0.90 --update=home-cluster
  clu_setup 0.90 internal 2 parityv4 4 0
  capture clu090-hc "$ARRAY" --assemble "$ARRAY" "${loops[@]:0:2}" \
    --update=home-cluster --home-cluster=newname090
  save_super clu090-hc "${loops[@]:0:2}"
  stop_array clu090-hc-stop
  reset_members

  # --prefer=<子串>：map_dev_preferred(lib.c:276) 按 preferred 桶（/dev/md/ 或 strstr）
  # 取最短成员名。loops[] 在两轮套件里同一批设备复用，/dev/block/MAJ:MIN 与
  # /dev/disk/by-diskseq/N 都随 loop 创建固定，两侧逐字相同。
  reset_members
  capture prefer-create "$ARRAY" --create "$ARRAY" --level raid1 --raid-devices 2 \
    --metadata 1.2 --size 64M --assume-clean --run "${loops[@]:0:2}"
  wait_idle "$ARRAY"
  capture prefer-block "$ARRAY" --detail --prefer=block "$ARRAY"
  capture prefer-disk "$ARRAY" --detail --prefer=disk "$ARRAY"
  capture prefer-nomatch "$ARRAY" --detail --prefer=mapper "$ARRAY"
  capture prefer-brief "$ARRAY" --detail --brief -v --prefer=disk "$ARRAY"
  stop_array prefer-stop
  reset_members

  # ---------- external metadata（-e imsm/ddf/gpt/mbr）的拒绝面 ----------
  # 取证：`.state/vm-g190-external.sh` 的 98 条探针，up 侧真值
  # `.state/g190-fetch/round4/x-up.txt`（md5 8151648dc0f383003941b556a2b71b3b），两侧对拼
  # 95 IDENTICAL / 3 上游崩溃（见下面那一注）。
  # create 那一发只在 `Create.c:662-667`（`validate_geometry(…, dev = NULL, …)`）出局：
  #   imsm → super-intel-43.c:396 的 pr_vrb（autolayout 支在 7779-7788，文案在 7786），门是
  #     `c->verbose >= 0`（Create.c:666 传的），所以 -q 静默但仍退 1；gpt/mbr → super-gpt.c:207 / super-mbr.c:193 的裸 pr_err。
  # -e bogus/external 在解析期退 2（mdadm.c:398-404 整张 superlist 落空 → unrecognised
  # metadata identifier）；`--level=container` 不给 -n 先撞 mdadm.c:1476 的
  # no raid-devices specified.；--build 的 -e 在 mdadm.c:1185-1192 退 2。
  # ddf 的 container 形态仍不进用例：上游 `-e ddf --level=container` 真能建容器
  # （g185 实测 `.state/g185/t2-up.txt:128-130` 的 “container /dev/md127 prepared.”），
  # 那是功能缺口而不是拒绝文案（见 feature-audit §36.4）；但它的**裸盘与形状**两支都已
  # 逐字复刻（super-ddf.c:3321-3390 + Create.c:804/897），所以 -e ddf 本身照其余三型钉住。
  # 上游自己在这族里有三处崩溃，也不拿它当基线：--examine-badblocks -e imsm 与
  # --incremental -e imsm 是 SIGSEGV（rc=139），IMSM_NO_PLATFORM=1 --create -e imsm 不给
  # --level 是 SIGABRT（rc=134，“failed to retrieve scsi serial, aborting”）。
  capture ext-create-imsm "" --create "$ARRAY2" --metadata=imsm --run --force --level=0 \
    --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-imsm-quiet "" --create "$ARRAY2" --metadata=imsm --run --force --quiet \
    --level=1 --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-gpt "" --create "$ARRAY2" --metadata=gpt --run --force --level=0 \
    --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-mbr "" --create "$ARRAY2" --metadata=mbr --run --force --level=0 \
    --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-bogus "" --create "$ARRAY2" --metadata=bogus --run --force --level=0 \
    --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-external "" --create "$ARRAY2" --metadata=external --run --force --level=0 \
    --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-container "" --create "$ARRAY2" --metadata=imsm --run --force \
    --level=container --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-build-imsm "" --build "$ARRAY2" --metadata=imsm --level=0 --raid-devices=2 \
    "${loops[6]}" "${loops[7]}"
  # ddf 的 create 链与 imsm/gpt/mbr 不同：它不在 `Create.c:662` 那一发出局，而是真走到
  # 逐盘循环。两道门都在 autolayout 里：形状门 `super-ddf.c:583` 的 err_bad_md_layout 是无
  # 条件 pr_err（%x 打 layout）+ `:3329` 那句受 verbose 管，命中后 `Create.c:662` 直接
  # return 1，只有两行；形状过了才轮到逐盘 `:3367-3375` 的 O_EXCL——裸盘开得上就是
  # “a container is required.”，每盘两句（:3371 + Create.c:804），末尾 Create.c:897 的
  # “create aborted” 无句点。全 missing 则两句都不打，只剩 Create.c:885-887 那一句。
  capture ext-create-ddf "" --create "$ARRAY2" --metadata=ddf --run --force --level=0 \
    --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-ddf-quiet "" --create "$ARRAY2" --metadata=ddf --run --force --quiet \
    --level=0 --raid-devices=2 --size=16M "${loops[6]}" "${loops[7]}"
  capture ext-create-ddf-shape "" --create "$ARRAY2" --metadata=ddf --run --force --level=1 \
    --raid-devices=4 --size=16M "${loops[@]:4:4}"
  capture ext-create-ddf-missing "" --create "$ARRAY2" --metadata=ddf --run --force --level=0 \
    --raid-devices=2 --size=16M missing missing
  # Create.c:592-595 排在 662 之前，只看 superswitch 的 `.external`（super-intel-43.c:13022、
  # super-ddf.c:5164）：imsm/ddf 带备盘报这一句，gpt/mbr 那张表（super-mbr.c:197、
  # super-gpt.c:211）没这一项，照旧走 “… cannot be used this way”。--level 必须是允许
  # 备盘的级别，raid0/linear 早在 mdadm.c:635-639 就被拦（见 cli-compat 那一族）。
  capture ext-create-imsm-spare "" --create "$ARRAY2" --metadata=imsm --run --force --level=1 \
    --raid-devices=2 --spare-devices=1 --size=16M "${loops[@]:4:3}"
  capture ext-create-ddf-spare "" --create "$ARRAY2" --metadata=ddf --run --force --level=1 \
    --raid-devices=2 --spare-devices=1 --size=16M "${loops[@]:4:3}"
  capture ext-create-gpt-spare "" --create "$ARRAY2" --metadata=gpt --run --force --level=1 \
    --raid-devices=2 --spare-devices=1 --size=16M "${loops[@]:4:3}"
  # 空盘上的三份 load_super 退化链（super-intel-43.c:5389 / super-gpt.c:69 / super-mbr.c:71）：
  # examine 三支都退 0（Examine.c:113-117 只 continue，不动 rv）；--brief 时 Examine.c:93-95
  # 把 devname 换成 NULL，连那几行都没有。assemble 退 1 并补 “has no superblock - assembly
  # aborted”（Assemble.c:338）；zero 按 Kill.c 分叉：gpt/mbr 的 superswitch 没有
  # init_super，在 Kill.c:60-65 就退 4（mdadm.c:1886-1887 的 `if (ss)` 不抹 4 位）；
  # imsm 的 load_super 返 2，走到 Kill.c:66-82 只有 --force 才抹并补 “superblock zeroed
  # anyway”（g190 zero-force：三行 + 这一句 + rc=0），否则原样退 2。静默那道门
  # （super-intel-43.c:5395/5405）返 1，不满足 `force && rv >= 2`，--force 也仍旧退 1。
  capture ext-examine-imsm "" --examine "${loops[7]}" --metadata=imsm
  capture ext-examine-gpt "" --examine "${loops[7]}" --metadata=gpt
  capture ext-examine-mbr "" --examine "${loops[7]}" --metadata=mbr
  # ddf 的 load_super（super-ddf.c:3321 之前那一段 anchor 读）在空盘上只打一句
  # “no DDF anchor found on %s”；它同样有 init_super，所以 zero 退 2、--force 退 0 并补
  # “superblock zeroed anyway”（Kill.c:60-65/66-82）；assemble 退 1 补两句（Assemble.c:303-305/338）。
  capture ext-examine-ddf "" --examine "${loops[7]}" --metadata=ddf
  capture ext-brief-ddf "" --examine --brief "${loops[7]}" --metadata=ddf
  capture ext-assemble-ddf "$ARRAY" --assemble "$ARRAY" --metadata=ddf "${loops[7]}"
  capture ext-zero-ddf "" --zero-superblock "${loops[7]}" --metadata=ddf
  capture ext-zero-ddf-force "" --zero-superblock --force "${loops[7]}" --metadata=ddf
  capture ext-brief-imsm "" --examine --brief "${loops[7]}" --metadata=imsm
  capture ext-assemble-imsm "$ARRAY" --assemble "$ARRAY" --metadata=imsm "${loops[7]}"
  capture ext-zero-imsm "" --zero-superblock "${loops[7]}" --metadata=imsm
  capture ext-zero-imsm-force "" --zero-superblock --force "${loops[7]}" --metadata=imsm
  capture ext-zero-gpt "" --zero-superblock "${loops[7]}" --metadata=gpt
  # IMSM_NO_PLATFORM=1 那一支（g190 的 nop-* 组）：check_no_platform()（super-intel-43.c:643）
  # 在 find_intel_hba_capability() 的 :4770-4774 短路返回 0，“is not attached”与
  # “No OROM/EFI properties”两句都不打，接着读到 load_and_parse_mpb() 的 :4536 与
  # load_super_imsm 的 :5445，assemble 的尾部两句不变（Assemble.c:303-305/:338）。
  CAPTURE_ENV=(IMSM_NO_PLATFORM=1)
  capture ext-assemble-imsm-nop "$ARRAY" --assemble "$ARRAY" --metadata=imsm "${loops[7]}"
  capture ext-examine-imsm-nop "" --examine "${loops[7]}" --metadata=imsm
  unset CAPTURE_ENV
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

python3 - "$REPORT_DIR" "$README" "$tmp" <<'PY'
import difflib
import json
import pathlib
import re
import sys

report = pathlib.Path(sys.argv[1])
readme = pathlib.Path(sys.argv[2]).read_text(encoding='utf-8')
# 位图文件等用例产物按 impl 分目录，输出里的绝对路径不是语义差异。
suite_tmp = sys.argv[3]
known = {
    'version': 'PARITY-FORMAT',
    'help': 'PARITY-FORMAT',
    'detail-missing': 'PARITY-FORMAT',
    'misc': 'PARITY-MISC',
    'create-test': 'PARITY-TEST-EXTENSION',
    'build-test': 'PARITY-TEST-EXTENSION',
    'assemble-test': 'PARITY-TEST-EXTENSION',
    'assemble-stale': 'PARITY-TEST-EXTENSION',
    'assemble-force-test': 'PARITY-TEST-EXTENSION',
    'partition-assemble-test': 'PARITY-TEST-EXTENSION',
    'grow-test': 'PARITY-TEST-EXTENSION',
    # MANAGE 的 --test 不是 dry-run（Manage.c 只在返回码上用 test）、--readwrite 在
    # mdadm.c:417-420 只清成员的 writemostly 不碰阵列，两处都已按上游落码，
    # 真值由 VM g69 逐条钉住，不再列入已知边界。
    'query-inactive': 'PARITY-UPSTREAM-BUG',
    # 减少 raid-devices 的收缩 reshape 已按 Grow.c:3315-3323 的 reduce 门、2478-2691 的
    # set_new_data_offset 与 raid0 takeover 形状落码，grow-shrink 四支在 VM g191/g194
    # 两侧逐字全等（见 feature-audit §35），旧 PARITY-GROW-SHRINK 不再列入已知边界。
    # 上游 mdadm 4.3 --incremental --run --scan 在 Incremental.c 的 rebuild-assume-clean
    # 分支上因 NULL 解引用 SIGSEGV（rc=139），候选保持 rc=0 静默不跟随崩溃。
    'inc-run-scan-known': 'PARITY-UPSTREAM-CRASH',
    # 0.90 阵列的加盘（inodom-90 / manage-add090）已按 add_to_super0/write_init_super0 落码，
    # 盘表形状由 save_super0 逐字段比对，不再列入已知边界（旧 PARITY-MANAGE-090）。
    # --assemble --scan / --incremental 的设备名与 chosen 已按 create_mddev 对齐
    # （mdopen.c:188-381），外部位图文件（CreateBitmap + SET_BITMAP_FILE）已在
    # create/build/grow/assemble 四个入口实现，不再列入已知边界。
}
format_only = 'PARITY-FORMAT'
uuid_re = re.compile(r'\b[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\b')
hex_uuid_re = re.compile(r'\b[0-9a-fA-F]{32}\b')
# 上游 mdadm 的 8-8-8-8 冒号形式 UUID（--examine/--detail/--export 都用）。
colon_uuid_re = re.compile(r'\b[0-9a-fA-F]{8}(?::[0-9a-fA-F]{8}){3}\b')
# libc ctime() 形状：Wed Dec  2 01:58:46 2026（--detail 的 Creation Time、check_raid 的 ctime=
# 和 check_ext2 的 mtime=，三者都是各自跑那一轮的时刻）
ctime_re = re.compile(r'((?:Creation Time\s*:\s*|ctime=|mtime=))[A-Z][a-z]{2} [A-Z][a-z]{2} [ 0-9]\d \d{2}:\d{2}:\d{2} \d{4}')


def normalize(text, case):
    # 位图文件等用例产物按 impl 分目录，两侧绝对路径的 impl 段不是语义差异。
    for side in ('ref', 'candidate'):
        text = text.replace(f'{suite_tmp}/{side}/', '<SUITE>/')
    text = text.replace(suite_tmp + '/', '<SUITE>/')
    # glibc getopt 的诊断行拿 argv[0] 原拼当页首（两侧 install 路径不同不是语义差异），
    # 所以只折“行首带路径的程序名”。上游 pr_err 的行首是编译期常量 Name="mdadm"
    # （mdadm.c:41）与 argv[0] 无关，候选也必须这么拼；旧的写法把裸的 raidman-mdadm:
    # 一并折成 <BIN>，遮住了 4 处真实分叉（stopped / added / set faulty / hot removed）。
    text = re.sub(r'(?m)^[^\s:]*/[^\s:]*mdadm[a-zA-Z0-9._-]*: ', 'mdadm: ', text)
    # 正文里的 “Use mdadm --examine …” 两侧同拼，不需要再折 <BIN>；折了就会把
    # 候选自己的程序名一并遮掉。
    text = uuid_re.sub('<UUID>', text)
    text = hex_uuid_re.sub('<UUID>', text)
    text = colon_uuid_re.sub('<UUID>', text)
    text = re.sub(r'(Update Time|Events(?: Cleared)?)\s*:\s*[^\n]+', r'\1 : <VOLATILE>', text)
    # 两侧各自建阵，Creation Time / 依赖 UUID 的 Checksum / MD_UPDATE_TIME 必然不同；
    # 只在值符合上游格式时归一，格式本身错误仍会作为差异暴露。- correct 与 - expected
    # 两支都只折“值”：expected 是 calc_sb_1_csum(整片盘内容)，两轮的 UUID/时间不同它
    # 就不同，不是语义差异；而“- expected”这个尾语本身仍参与对比（g90 靠它确认两侧都
    # 认出了 csum 破损，却没有谁把它当成读不存在的超级块）。
    text = ctime_re.sub(r'\1<VOLATILE>', text)
    text = re.sub(r'(Checksum\s*:\s*)[0-9a-fA-F]+( - correct)', r'\1<VOLATILE>\2', text)
    text = re.sub(r'(Checksum\s*:\s*)[0-9a-fA-F]+( - expected )[0-9a-fA-F]+',
                  r'\1<VOLATILE>\2<VOLATILE>', text)
    text = re.sub(r'(MD_UPDATE_TIME=)[0-9]+', r'\1<VOLATILE>', text)
    if case == 'version':
        text = '<VERSION>\n'
    return text

def normalize_map(text):
    # /run/mdadm/map 的行格式是 "<devnm> <metadata> <array-uuid> <devpath>"：两侧各自建阵，
    # 第三列的阵列 UUID 必然不同（与 .super 的 array_uuid 同性质）；devnm、metadata 版本和
    # 取到的 /dev/md/<name> 路径都是 5a/5b 分流与命名的判定点，不得归一。
    return colon_uuid_re.sub('<UUID>', text)


def normalize_super(text):
    try:
        rows = json.loads(text)
    except (ValueError, TypeError):
        return normalize(text, 'super')
    for row in rows:
        row['array_uuid'] = '<UUID>'
        row['device_uuid'] = '<UUID>'
        # 盘上 md 超级块的 events@200 与 Update Time 同性质：内核 md_update_sb() 经 safemode
        # 定时器（默认 20s）与后台 recovery 异步回写，两次独立跑（ref / candidate）落在不同的
        # 提交次数上（parity-v60 的 readd-bbl：ref=3、candidate=4，bblog_*/feature_map 全等）。
        # 第 14 节 “不能拿 Events 绝对值当断言” 与此同源，Events 的读侧回归由 --detail/--examine
        # 的输出文本用例守住，这里与 bitmap 的 events 一样按 volatile 归一。
        row['events'] = '<VOLATILE>'
        # save_super0 的 ctime/utime 与 Update Time 同性质：两侧各自建阵，这两个字段就是
        # “跑到那一例时的挂钟时刻”，不是语义差异（parity-v65 的 inodom-90 / manage-add090 首轮就是
        # 差在这里，盘表、计数、this_disk、校验和复核全部逐字相同）。只对带这两个字的行生效，
        # 1.x 的行不受影响。
        for volatile in ('ctime', 'utime'):
            if volatile in row:
                row[volatile] = '<VOLATILE>'
        bitmap = row.get('bitmap')
        if isinstance(bitmap, dict):
            # 位图超级块的 UUID 就是阵列 UUID；events / events_cleared 由内核在
            # 后台异步回写（与 md 超级块的 Update Time 同性质），不参与判定。
            bitmap['array_uuid'] = '<UUID>'
            bitmap['events'] = '<VOLATILE>'
            bitmap['events_cleared'] = '<VOLATILE>'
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
    for suffix in ('state', 'super', 'cross.status', 'recovery', 'creating', 'map', 'rules', 'bms'):
        ref_file = ref_dir / f'{case}.{suffix}'
        cand_file = report / 'candidate' / f'{case}.{suffix}'
        if not ref_file.exists() and not cand_file.exists():
            continue
        left = read(ref_file)
        right = read(cand_file)
        # re-add 之后 raid1 的 rebuild 同样是内核异步推进：capture 抓到的立即 .state
        # 可能一侧已 in_sync、另一侧还在 spare/write-pending（parity-v60 的 readd-* 4 例），
        # 与 grow- 同源，一律改用 wait_idle 之后的 -idle.state 做严格比较。
        if suffix == 'state' and case.startswith(('grow-', 'readd-')) and not case.endswith('-idle') and \
                (ref_dir / f'{case}-idle.state').exists() and \
                (report / 'candidate' / f'{case}-idle.state').exists():
            # grow 由内核异步推进；立即状态仅作诊断，严格语义比较使用 idle 快照。
            if left != right:
                issues.append('asynchronous immediate state; idle state used')
            continue
        if suffix == 'state' and case in {'inspect-fail', 'manage-fail', 'quiet-manage-fail'} and \
                (ref_dir / f'{case}-idle.state').exists() and \
                (report / 'candidate' / f'{case}-idle.state').exists():
            # SET_DISK_FAULTY 返回后内核可能仍处于 write-pending/blocked 瞬态。
            if left != right:
                issues.append('asynchronous faulty transition; idle state used')
            continue
        if suffix == 'state' and case.startswith('create-sync-') and not case.endswith('-idle') and \
                (ref_dir / f'{case}-idle.state').exists() and \
                (report / 'candidate' / f'{case}-idle.state').exists():
            # 不给 --assume-clean 的建阵在命令返回时 recovery 仍在跑，立即状态是竞态；
            # 是否真起过同步由 .recovery 记录，严格语义比较使用 idle 快照。
            if left != right:
                issues.append('asynchronous recovery start; idle state used')
            continue
        if suffix == 'state' and case in {'stopbusy-stop', 'stopbusy-stop-quiet', 'stopbusy-manage'}:
            # 挂载中的 raid1 在 array_state 上只有两种合法取值：还有 in-flight 写时是 active，
            # 写回落下去之后是 clean。两侧各跑一遍 mkfs.ext4 + mount，快照拍到哪一档取决于那一轮
            # 的写回有没有结束（parity-v65：ref 三张都是 active，candidate 到第三张已转 clean，
            # 而两侧的 rc 与文案逐字全等）。这一族要钉的是“停不下来”（rc=1 + 节点仍在 + 成员仍
            # in_sync + map 行保留），不是写回时刻，所以只把 active/clean 折成一个 <running>，
            # 其余字段照旧参与比对（真被停掉了会落到 clear/inactive，仍然报分差）。
            left = re.sub(r'^array_state=(?:active|clean)$', 'array_state=<running>', left, flags=re.M)
            right = re.sub(r'^array_state=(?:active|clean)$', 'array_state=<running>', right, flags=re.M)
        if suffix == 'super':
            left = normalize_super(left)
            right = normalize_super(right)
        if suffix == 'map':
            left = normalize_map(left)
            right = normalize_map(right)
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
            # 只有 known 表里显式登记的用例才允许“输出格式”这一层分叉（下面会转成 KNOWN）；
            # 其余一律算 FAIL。旧写法把未登记的分叉静默标成 FORMAT 且不进 failures，
            # 而 parity-v38 实测那批 FORMAT 全是候选自己把页首拼成 raidman-mdadm: 。
            if case in known:
                used_known.add(format_only)
            else:
                category = 'FAIL'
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
