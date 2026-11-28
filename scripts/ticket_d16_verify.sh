#!/bin/bash
# 2026-11-30 16:00 一次性核验 D16 四列是否真的写入。
# 规则（2026-11-28 方案）：
#   - 当日无 ticket_decision -> PENDING（exit 0，但绝不打印 PASS）
#   - trail_pct 必须为 3.0，exit_rule 必须为 trail3
#   - target_price 允许为空（high<=abandon 时），但 target 为空则 expected_r 必须为空；
#     target 非空则 expected_r=1.5，且 target = high + 1.5*(high-abandon)，必须高于 high；
#     high>abandon 时 target 和 expected_r 必填（生产公式可计算）
#   - 任一规则不满足 -> FAIL（exit 1）；查询失败 -> FAIL（exit 2）
set -uo pipefail
DB="${DB:-/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db}"
TODAY=$(TZ=Asia/Shanghai date +%F)

if ! row=$(sqlite3 -separator ' ' "file:$DB?mode=ro" "
SELECT COUNT(*),
       COALESCE(SUM(CASE WHEN trail_pct IS NULL OR exit_rule IS NULL THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN target_price IS NOT NULL AND expected_r IS NULL THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN target_price IS NULL AND expected_r IS NOT NULL THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN target_price IS NOT NULL AND price_high IS NOT NULL AND target_price <= price_high THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN exit_rule IS NOT NULL AND exit_rule <> 'trail3' THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN trail_pct IS NOT NULL AND ABS(trail_pct - 3.0) > 0.000001 THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN target_price IS NOT NULL AND expected_r IS NOT NULL AND ABS(expected_r - 1.5) > 0.000001 THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN target_price IS NOT NULL AND price_high IS NOT NULL AND abandon IS NOT NULL
                          AND ABS(target_price - (price_high + 1.5 * (price_high - abandon))) > 0.000001 THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN target_price IS NOT NULL AND abandon IS NULL THEN 1 ELSE 0 END),0),
       COALESCE(SUM(CASE WHEN price_high IS NOT NULL AND abandon IS NOT NULL
                          AND price_high > abandon
                          AND (target_price IS NULL OR expected_r IS NULL) THEN 1 ELSE 0 END),0)
  FROM ticket_decision WHERE as_of='$TODAY';
") 2>/dev/null; then
  echo "D16 FAIL：查询 ticket_decision 失败（db=${DB}），不能判定四列写入"
  exit 2
fi

read -r total missing_exit target_no_r r_no_target target_le_high bad_rule bad_trail bad_r bad_formula target_no_abandon target_missing <<<"$row"
echo "D16 $TODAY decisions=$total"
echo "missing_exit=$missing_exit target_no_r=$target_no_r r_no_target=$r_no_target target_le_high=$target_le_high bad_rule=$bad_rule bad_trail=$bad_trail bad_r=$bad_r bad_formula=$bad_formula target_no_abandon=$target_no_abandon target_missing=$target_missing"

if [ "$total" = "0" ]; then
  echo "D16 PENDING：当日没有 ticket_decision，无法验证四列写入"
  exit 0
fi
if [ "$missing_exit$target_no_r$r_no_target$target_le_high$bad_rule$bad_trail$bad_r$bad_formula$target_no_abandon$target_missing" != "0000000000" ]; then
  echo "D16 FAIL：四列写入不符合 D16 规则（见上），不能算验收通过"
  exit 1
fi
echo "D16 PASS：$total 条决策四列均符合 D16 规则"
