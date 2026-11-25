#!/bin/bash
# 6.9 连续验收 cron 入口：PASS 静默，FAIL/EXTERNAL 才输出。
set -u
ROOT=/Users/zhangzhen/.local/share/stock-analysis-runtime
REPO=/Users/zhangzhen/Desktop/Quant/stock_analysis
out=$(python3 "$REPO/scripts/ticket_acceptance_streak.py" --root "$ROOT" --days 3 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then
  echo "$out"
  exit "$rc"
fi
# PASS 只留记录，不推送；需要日常可见时从 JSON 读取。
exit 0
