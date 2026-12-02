#!/bin/bash
# 复现探针 C 段差异：fail 成员后候选 monitor 报 DeviceDisappeared 而非 Fail。
# 每帧抓 mdstat + sysfs + argv 证据，定位 observe_monitored_array 的失败点。
WORK=/tmp/m43r
mkdir -p "$WORK"
cat > "$WORK/log.sh" <<'EOS'
#!/bin/bash
{ echo "argc=$#"; for a in "$@"; do echo "arg=[$a]"; done; } >> "$ARGV_LOG"
EOS
chmod +x "$WORK/log.sh"
export ARGV_LOG="$WORK/argv.cand"
: > "$ARGV_LOG"
/tmp/raidman-mdadm --monitor --no-sharing -c /dev/null --delay 1 --program "$WORK/log.sh" /dev/md124 \
  < /dev/null > "$WORK/mon.cand.out" 2> "$WORK/mon.cand.err" &
PID=$!
sleep 3
{
  echo "=== mdstat before fail ==="
  grep -A2 md124 /proc/mdstat
  echo "=== sysfs before ==="
  for f in level array_state sync_action; do echo "$f=$(cat /sys/block/md124/md/$f 2>&1)"; done
  echo "=== rd slots ==="
  for rd in /sys/block/md124/md/rd*; do [ -e "$rd/state" ] && echo "$(basename $rd): $(cat $rd/state) $(cat $rd/dev 2>/dev/null)"; done
  echo "=== fail ==="
  /sbin/mdadm --manage /dev/md124 --fail /dev/loop38 2>&1
  echo "rc=$?"
} > "$WORK/trace.txt" 2>&1
sleep 6
{
  echo "=== mdstat after fail ==="
  grep -A2 md124 /proc/mdstat
  echo "=== sysfs after ==="
  for f in level array_state sync_action; do echo "$f=$(cat /sys/block/md124/md/$f 2>&1)"; done
  echo "=== rd slots after ==="
  for rd in /sys/block/md124/md/rd*; do [ -e "$rd/state" ] && echo "$(basename $rd): $(cat $rd/state) $(cat $rd/dev 2>/dev/null)"; done
} >> "$WORK/trace.txt" 2>&1
kill "$PID" 2>/dev/null
sleep 1
echo "########## argv ##########"
cat "$WORK/argv.cand"
echo "########## stderr ##########"
cat "$WORK/mon.cand.err"
echo "########## trace ##########"
cat "$WORK/trace.txt"
echo "REPRO DONE"
