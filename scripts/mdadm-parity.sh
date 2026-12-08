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
        'bitmap_offset': bitmap_offset,
        'bitmap': bitmap,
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
  # Create.c:969 的 ask() 会读 stdin，不给重定向就会把脚本自己的 stdin 吃掉；缺省
  # /dev/null 与上游从 nohup/ssh 拿到 EOF 的情形一致，CAPTURE_STDIN 让单条用例能喂输入。
  "$BIN" "$@" <"${CAPTURE_STDIN:-/dev/null}" >"$CURRENT_DIR/$case_name.stdout" 2>"$CURRENT_DIR/$case_name.stderr"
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

  # ARRAY 行的 bitmap=：文件打不开 → “Could not open bitmap file”；能打开但不是位图 →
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
    'grow-shrink': 'PARITY-GROW-SHRINK',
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
    for suffix in ('state', 'super', 'cross.status', 'recovery', 'creating', 'map', 'rules'):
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
