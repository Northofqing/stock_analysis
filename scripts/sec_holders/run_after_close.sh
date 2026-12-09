#!/bin/bash
# 盘后社保/养老金推送 wrapper：加载运行根 .env 后调用 after_close_job。
set -euo pipefail
cd /Users/zhangzhen/Desktop/Quant/stock_analysis
set -a
. /Users/zhangzhen/.local/share/stock-analysis-runtime/.env
set +a
if [ "${SOCIAL_HOLDINGS_PLAINTEXT:-0}" = "1" ]; then
  echo "SOCIAL_HOLDINGS_PLAINTEXT is no longer supported: endpoint requires mTLS" >&2
  exit 2
fi
exec "${SOCIAL_HOLDINGS_PYTHON:-/Users/zhangzhen/.pyenv/versions/3.11.0/bin/python3}" scripts/sec_holders/after_close_job.py --date auto --send "$@"
