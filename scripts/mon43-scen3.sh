#!/bin/bash
# D 段场景复现：新建 raid1 → add spare 触发 rebuild → 观察 RebuildFinished/SpareActive
# （旧二进制在 Rebuild90 后误报 DeviceDisappeared，验证 write-pending 修复是否覆盖该场景）
WORK=/tmp/m43r
export ARGV_LOG="$WORK/argv.sc3"
# VM 上原系统 mdadm 已改名为 mdadm.probe（上游对照实验布置），准备动作统一用它
UP=/sbin/mdadm.probe
# 1) 清理重建 md124
$UP --manage /dev/md124 --remove /dev/loop43 >/dev/null 2>&1
$UP --manage /dev/md124 --remove /dev/loop44 >/dev/null 2>&1
$UP --stop /dev/md124 >/dev/null 2>&1
B1=$(losetup -j /tmp/m43f/b1 2>/dev/null | head -1 | cut -d: -f1)
B2=$(losetup -j /tmp/m43f/b2 2>/dev/null | head -1 | cut -d: -f1)
B3=$(losetup -j /tmp/m43f/b3 2>/dev/null | head -1 | cut -d: -f1)
for d in "$B1" "$B2" "$B3"; do [ -n "$d" ] && $UP --zero-superblock -f "$d" >/dev/null 2>&1; done
$UP --create /dev/md124 --run --force --assume-clean --level=1 --raid-disks=2 -e 1.2 \
  --config=/dev/null "$B1" "$B2" >/dev/null 2>&1
echo "create rc=$?"
# 2) 启动候选 monitor（increment 10，观察 rebuild 桶事件）
: > "$ARGV_LOG"
/tmp/raidman-mdadm --monitor --no-sharing -c /dev/null --delay 1 --increment 10 \
  --program "$WORK/log.sh" /dev/md124 < /dev/null > "$WORK/mon.sc3.out" 2> "$WORK/mon.sc3.err" &
PID=$!
sleep 3
# 3) fail 一个成员制造降级，再 add spare 触发 rebuild（限速让 rebuild 持续可见）
echo 8000 >/sys/block/md124/md/sync_speed_max 2>/dev/null
$UP --manage /dev/md124 --fail "$B2" >/dev/null 2>&1; echo "fail rc=$?"
$UP --manage /dev/md124 --add "$B3" >/dev/null 2>&1; echo "add rc=$?"
# 4) 等 rebuild 完成后再观察 6 秒
for _i in $(seq 120); do [ "$(cat /sys/block/md124/md/sync_action)" = idle ] && break; sleep 1; done
echo "rebuild done at ${_i}s"
sleep 6
kill "$PID" 2>/dev/null
sleep 1
echo "########## argv ##########"
cat "$ARGV_LOG"
echo "########## stderr ##########"
cat "$WORK/mon.sc3.err"
echo "SCEN3 DONE"
