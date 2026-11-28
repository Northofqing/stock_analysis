#!/bin/bash
# 交易时段看护：仅在异常时输出（cron no_agent 空输出=不打扰）。
# 检查 monitor 存活、CPU、日志停滞；高 CPU/停滞时调用 capture_hang.sh 留现场。
set -u
ROOT="${1:-/Users/zhangzhen/.local/share/stock-analysis-runtime}"
LOG="$ROOT/logs/monitor-launchd.stderr.log"
PID=$(pgrep -f "$ROOT/target/release/monitor" | head -1 || true)

if [ -z "$PID" ]; then
  echo "ALERT monitor 未运行 root=$ROOT"
  exit 0
fi

now=$(date +%s)
mtime=$(stat -f %m "$LOG" 2>/dev/null || echo 0)
silent=$(( now - mtime ))
cpu=$(ps -p "$PID" -o %cpu= | tr -d ' ' | cut -d. -f1)

# 15:40 观察池 marker 缺失：采集现场并重启（2026-11-25 加）。
# 必须先于 CPU/停滞分支：monitor 卡死时 CPU 可能 >=80% 或日志已停滞 600s，
# 旧顺序会先 exit，永远走不到唯一的重启机会。
now_hhmm=$((10#$(date +%H%M)))
if [ "$(date +%u)" -le 5 ] && [ "$now_hhmm" -ge 1550 ] && [ "$now_hhmm" -le 1605 ]; then
  marker="$ROOT/data/watch_pool/$(date +%F)"
  if [ ! -f "$marker" ]; then
    echo "ALERT 15:40 观察池 marker 缺失 marker=$marker pid=$PID cpu=${cpu}% silent=${silent}s"
    /Users/zhangzhen/Desktop/Quant/stock_analysis/scripts/capture_hang.sh "$ROOT" >/dev/null 2>&1 || true
    launchctl kickstart -k "gui/$(id -u)/com.stockanalysis.monitor" || true
    exit 0
  fi
fi

if [ "${cpu:-0}" -ge 80 ]; then
  echo "ALERT monitor CPU=${cpu}% pid=$PID silent=${silent}s"
  /Users/zhangzhen/Desktop/Quant/stock_analysis/scripts/capture_hang.sh "$ROOT" >/dev/null 2>&1 || true
  exit 0
fi

if [ "$silent" -ge 600 ]; then
  echo "ALERT monitor 日志停滞 ${silent}s pid=$PID cpu=${cpu}%"
  /Users/zhangzhen/Desktop/Quant/stock_analysis/scripts/capture_hang.sh "$ROOT" >/dev/null 2>&1 || true
  exit 0
fi

# 功能暂停状态每天只报一次，避免每 tick 重复刷屏。
CAP_STATE="$ROOT/data/.monitor_health_watch_cap_date"
today=$(date +%F)
if tail -200 "$LOG" | grep -aq "global base scan cap exceeded"; then
  if [ "$(cat "$CAP_STATE" 2>/dev/null)" != "$today" ]; then
    echo "INFO global critical 仍处于止血暂停（cap 生效）pid=$PID cpu=${cpu}%"
    echo "$today" > "$CAP_STATE"
  fi
fi
