#!/bin/bash
# 卡死现场采集：只采集，不重启。
# 触发：monitor stderr 10 分钟无更新，或 monitor CPU >80% 且 10 分钟无新审计行。
# 用法：scripts/capture_hang.sh [运行根]
set -u

ROOT="${1:-/Users/zhangzhen/.local/share/stock-analysis-runtime}"
MON_LOG="$ROOT/logs/monitor-launchd.stderr.log"
BRIDGE_LOG="$ROOT/logs/grpc-market-server.stderr.log"
DB="$ROOT/data/stock_analysis.db"
OUT="$ROOT/data/hang_captures/$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"

MON_PID=$(pgrep -f "$ROOT/target/release/monitor" | head -1 || true)
BRIDGE_PID=$(pgrep -f "$ROOT/target/release/grpc_market_server" | head -1 || true)

if [ -z "$MON_PID" ]; then
  echo "monitor 未运行，不采集" >&2
  exit 2
fi

# 触发判断：日志 mtime 超过 10 分钟，或 CPU 高且审计 10 分钟无增长。
now=$(date +%s)
log_mtime=$(stat -f %m "$MON_LOG" 2>/dev/null || echo 0)
silent=$(( now - log_mtime ))
cpu=$(ps -p "$MON_PID" -o %cpu= | tr -d ' ' | cut -d. -f1)
audit_last=$(sqlite3 "file:$DB?mode=ro" "SELECT MAX(id) FROM data_acquisition_audit;" 2>/dev/null || echo 0)
audit_prev_file="$ROOT/data/.capture_hang_last_audit"
audit_prev=$(cat "$audit_prev_file" 2>/dev/null || echo "$audit_last")
echo "$audit_last" > "$audit_prev_file"
audit_growth=$(( audit_last - audit_prev ))

if [ "$silent" -lt 600 ] && ! { [ "${cpu:-0}" -ge 80 ] && [ "$audit_growth" -le 0 ]; }; then
  echo "未触发：silent=${silent}s cpu=${cpu}% audit_growth=${audit_growth}" >&2
  exit 0
fi

{
  echo "captured_at=$(date '+%Y-%m-%dT%H:%M:%S%z')"
  echo "monitor_pid=$MON_PID bridge_pid=${BRIDGE_PID:-none}"
  echo "silent_seconds=$silent cpu_percent=$cpu audit_growth=$audit_growth"
  ps -p "$MON_PID" -o pid,etime,%cpu,%mem,stat,command
  [ -n "$BRIDGE_PID" ] && ps -p "$BRIDGE_PID" -o pid,etime,%cpu,%mem,stat,command
} > "$OUT/summary.txt" 2>&1

sample "$MON_PID" 5 -file "$OUT/monitor.sample.txt" >/dev/null 2>&1 || true
if [ -n "$BRIDGE_PID" ]; then
  sample "$BRIDGE_PID" 5 -file "$OUT/bridge.sample.txt" >/dev/null 2>&1 || true
fi

lsof -p "$MON_PID" 2>/dev/null | grep -E "stock_analysis\.db|\.db-wal|\.db-shm" > "$OUT/monitor.lsof.txt" || true
if [ -n "$BRIDGE_PID" ]; then
  lsof -p "$BRIDGE_PID" 2>/dev/null | grep -E "stock_analysis\.db|\.db-wal|\.db-shm" > "$OUT/bridge.lsof.txt" || true
fi

ls -lh "$DB"* > "$OUT/db_files.txt" 2>&1 || true
sqlite3 "file:$DB?mode=ro" "PRAGMA journal_mode; PRAGMA busy_timeout; PRAGMA wal_checkpoint(PASSIVE);" > "$OUT/db_pragmas.txt" 2>&1 || true

echo "captured -> $OUT"
