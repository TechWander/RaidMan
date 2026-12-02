#!/bin/bash
# 完整场景复现：恢复 md124 → add spare → rebuild → fail 真实成员，
# 覆盖探针 C 段（fail）与 D 段（rebuild 完成帧）两个误报 DeviceDisappeared 场景。
WORK=/tmp/m43r
mkdir -p "$WORK"
export ARGV_LOG="$WORK/argv.sc2"
# 1) 清理上次残留的 faulty 成员
/sbin/mdadm --manage /dev/md124 --remove /dev/loop38 >/dev/null 2>&1
echo "remove faulty: $?"
# 2) 新 spare 加入触发 rebuild
dd if=/dev/zero of="$WORK/extra" bs=1M count=512 status=none
L=$(losetup -f --show "$WORK/extra")
/sbin/mdadm --zero-superblock -f "$L" >/dev/null 2>&1
/sbin/mdadm --manage /dev/md124 --add "$L"; echo "add: $?"
echo 8000 >/sys/block/md124/md/sync_speed_max 2>/dev/null
# 3) 等 rebuild 完成
for _i in $(seq 90); do [ "$(cat /sys/block/md124/md/sync_action)" = idle ] && break; sleep 1; done
echo "sync_action=$(cat /sys/block/md124/md/sync_action)"
grep -A2 md124 /proc/mdstat
# 4) 启动候选 monitor 观察整个 fail 过程
: > "$ARGV_LOG"
/tmp/raidman-mdadm --monitor --no-sharing -c /dev/null --delay 1 --program "$WORK/log.sh" /dev/md124 \
  < /dev/null > "$WORK/mon.sc2.out" 2> "$WORK/mon.sc2.err" &
PID=$!
sleep 3
grep -A2 md124 /proc/mdstat > "$WORK/trace2.txt"
echo "=== fail $(tail -1 md124_member) ===" >> "$WORK/trace2.txt"
# fail slot2 的新成员（最后加入的 loop）
MEMBER=$(grep md124 /proc/mdstat | sed 's/.*raid1 //' | tr ' ' '\n' | head -1 | sed 's/\[.*//')
echo "failing member: $MEMBER"
/sbin/mdadm --manage /dev/md124 --fail "$MEMBER" 2>&1 | tee -a "$WORK/trace2.txt"
sleep 8
kill "$PID" 2>/dev/null
sleep 1
echo "########## argv ##########"
cat "$ARGV_LOG"
echo "########## stderr ##########"
cat "$WORK/mon.sc2.err"
echo "########## trace ##########"
cat "$WORK/trace2.txt"
echo "SCEN2 DONE"
