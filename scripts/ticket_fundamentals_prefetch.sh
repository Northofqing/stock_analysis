#!/bin/bash
# 6.6 财务预取：交易日 08:50 为活跃票 + 当前持仓生成 data/fundamentals/<date>/<code>.json
# 注意：Hermes cron 用 /bin/bash 执行 .sh（bash 3.2），不能写 zsh 的 ${(f)}/${(j:,:)}。
set -u
R="/Users/zhangzhen/.local/share/stock-analysis-runtime"
cd "$R" || exit 1
if [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  source .env
  set +a
fi
export GRPC_MARKET_CLIENT_BUNDLE="${GRPC_MARKET_CLIENT_BUNDLE:-$R/client-bundle}"
DB="$R/data/stock_analysis.db"
DATE=$(date +%F)
CODES=$(sqlite3 "file:$DB?mode=ro" "SELECT DISTINCT code FROM (SELECT code FROM ticket_lifecycle WHERE close_date IS NULL UNION SELECT i.code FROM user_position_snapshot s JOIN user_position_snapshot_item i ON i.snapshot_id=s.snapshot_id WHERE s.effective_at=(SELECT MAX(effective_at) FROM user_position_snapshot)) ORDER BY code;" 2>/dev/null)
if [ -z "$CODES" ]; then
  echo "[$(date '+%F %T')] no active tickets, skip"
  exit 0
fi
BIN="$R/target/release/ticket_fundamentals"
[ -x "$BIN" ] || BIN="/Users/zhangzhen/Desktop/Quant/stock_analysis/target/debug/ticket_fundamentals"
echo "[$(date '+%F %T')] prefetch date=$DATE codes=$(echo "$CODES" | wc -l | tr -d ' ')"
fail=0
chunk=()
for code in $CODES; do
  chunk+=("$code")
  if (( ${#chunk[@]} == 10 )); then
    csv=$(IFS=,; echo "${chunk[*]}")
    "$BIN" --codes "$csv" --date "$DATE" 2>&1 || { echo "[warn] chunk failed: $csv"; fail=$((fail+1)); }
    chunk=()
  fi
done
if (( ${#chunk[@]} > 0 )); then
  csv=$(IFS=,; echo "${chunk[*]}")
  "$BIN" --codes "$csv" --date "$DATE" 2>&1 || { echo "[warn] chunk failed: $csv"; fail=$((fail+1)); }
fi
written=$(find "$R/data/fundamentals/$DATE" -type f -name '*.json' 2>/dev/null | wc -l | tr -d ' ')
expected=$(echo "$CODES" | wc -l | tr -d ' ')
echo "[$(date '+%F %T')] prefetch done written=$written expected=$expected failed_chunks=$fail"
if (( fail > 0 || written == 0 )); then
  echo "ERROR 6.6 prefetch incomplete: written=$written expected=$expected failed_chunks=$fail" >&2
  exit 1
fi
