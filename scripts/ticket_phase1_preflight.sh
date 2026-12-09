#!/bin/bash
# Ticket Phase 1 开盘前自检。只读，不改生产库。
# 用法: scripts/ticket_phase1_preflight.sh [运行根]
set -euo pipefail

RUN="${1:-/Users/zhangzhen/.local/share/stock-analysis-runtime}"
DB="$RUN/data/stock_analysis.db"
BACKUP="$RUN/data/backup/stock_analysis-20261204-2305-pre-phase1.db"
LOG="${2:-$RUN/logs/monitor-phase1-20261206-r4.log}"
fail=0

say() { printf '%s\n' "$*"; }
check() {
  if "$@"; then say "OK   $*"; else say "FAIL $*"; fail=1; fi
}

say "== process =="
if pgrep -f 'target/release/monitor' >/dev/null; then
  ps -Ao pid,etime,%cpu,command | grep 'target/release/monitor' | grep -v grep | head -3
else
  say "FAIL monitor process not found"; fail=1
fi

say "== schema =="
check test -f "$DB"
check test -f "$BACKUP"
check test "$(sqlite3 "$DB" "SELECT COUNT(*) FROM sqlite_master WHERE name='paper_trade_decision';")" = "1"
check test "$(sqlite3 "$DB" "SELECT COUNT(*) FROM pragma_table_info('paper_trades') WHERE name='decision_id';")" = "0"
check test "$(sqlite3 "$DB" "SELECT COUNT(*) FROM pragma_table_info('ticket_decision');")" = "30"
check test "$(sqlite3 "$DB" "SELECT COUNT(*) FROM sqlite_master WHERE name='decision_outcome';")" = "1"
check test "$(sqlite3 "$DB" "SELECT COUNT(*) FROM sqlite_master WHERE name='decision_context_immutable';")" = "1"
orphan_links="$(sqlite3 "$DB" "SELECT COUNT(*) FROM paper_trade_decision l LEFT JOIN paper_trades p ON p.plan_id=l.plan_id WHERE p.id IS NULL;")"
check test "$orphan_links" = "0"
orphan_outcomes="$(sqlite3 "$DB" "SELECT COUNT(*) FROM decision_outcome o LEFT JOIN paper_trade_decision l ON l.plan_id=o.lot_ref AND l.decision_id=o.decision_id WHERE o.lot_ref IS NOT NULL AND o.source='paper' AND o.exit_leg=1 AND l.plan_id IS NULL;")"
check test "$orphan_outcomes" = "0"

say "== paper_trades frozen source SQL =="
tmp_a="$(mktemp)"; tmp_b="$(mktemp)"
trap 'rm -f "$tmp_a" "$tmp_b"' EXIT
sqlite3 "$DB" "SELECT type||'|'||name||'|'||COALESCE(tbl_name,'')||'|'||COALESCE(sql,'') FROM sqlite_master WHERE lower(name) IN ('paper_trades','order_audit','order_audit_chain','user_account_summary','user_position_snapshot','user_position_snapshot_item') OR lower(tbl_name) IN ('paper_trades','order_audit','order_audit_chain','user_account_summary','user_position_snapshot','user_position_snapshot_item') ORDER BY type,name,tbl_name,sql" > "$tmp_a"
sqlite3 "$BACKUP" "SELECT type||'|'||name||'|'||COALESCE(tbl_name,'')||'|'||COALESCE(sql,'') FROM sqlite_master WHERE lower(name) IN ('paper_trades','order_audit','order_audit_chain','user_account_summary','user_position_snapshot','user_position_snapshot_item') OR lower(tbl_name) IN ('paper_trades','order_audit','order_audit_chain','user_account_summary','user_position_snapshot','user_position_snapshot_item') ORDER BY type,name,tbl_name,sql" > "$tmp_b"
if diff -u "$tmp_b" "$tmp_a"; then say "OK   source objects match backup"; else say "FAIL source objects differ"; fail=1; fi

say "== logs =="
if [ -f "$LOG" ]; then
  integrity="$(grep -a -c 'paper ledger integrity failure' "$LOG" || true)"
  say "paper_ledger_integrity_failure=$integrity"
  [ "$integrity" = "0" ] || fail=1
  say "paper_risk_context_unavailable=$(grep -a -c 'paper risk context unavailable' "$LOG" || true)"
else
  say "FAIL log missing: $LOG"; fail=1
fi

say "== health =="
HEALTH="$("$RUN/target/release/monitor" --health --json 2>/dev/null || true)"
printf '%s' "$HEALTH" | python3 -c '
import json,sys
try:
    d=json.load(sys.stdin)
except Exception as e:
    print("FAIL health json:",e); sys.exit(1)
print("status=%s monitor_running=%s data_mode=%s account_mode=%s metrics_complete=%s missing=%s" % (
 d.get("status"), d.get("monitor_running"), d.get("data_mode"),
 d.get("account_mode"), d.get("account_metrics_complete"),
 ",".join(d.get("missing_capabilities") or [])))
sys.exit(0 if d.get("monitor_running") and d.get("data_mode") != "Unsafe" else 1)
' || fail=1

say "== result =="
if [ "$fail" -eq 0 ]; then say "PASS"; else say "FAILED"; fi
exit "$fail"
