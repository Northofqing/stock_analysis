# 2026-11-23 收盘验收与 activation 清单

## 15:40 观察池（B2 / mf）

```bash
cd ~/.local/share/stock-analysis-runtime
python3 - <<'EOF'
data=open('logs/monitor-launchd.stderr.log').read().splitlines()
for line in data[-2000:]:
    if '[观察池]' in line and ('东财板块成分' in line or 'mf_health' in line):
        print(line)
EOF
ls data/watch_pool/2026-11-23
```

期望：
- `东财板块成分 N` 且 `N > 0`（B2 主仓端到端）；
- `mf_health=available`（当日 f62 口径生效），`mf_candidates > 0`；
- 若 `东财板块成分 0` 或 `mf_health=unavailable`，保留日志，先不激活。

## 15:45 验收

```bash
cd ~/Desktop/Quant/stock_analysis
python3 scripts/ticket_acceptance_check.py \
  --root ~/.local/share/stock-analysis-runtime --date 2026-11-23
```

期望：
- `B2 东财板块成分` PASS；
- `09:25 OrderBook 五档验证` PASS（连续竞价成功行）；
- 其余 PASS/PENDING；`6.9 证据审计` PASS。

## activation（B2 PASS 后）

1. 记录当前状态：`selection-v2 capability=disabled reason_code=activation_not_effective`
   （日志 `selection-v2 capability=`）。
2. 由用户按既定流程重发 activation（Windows/签名产物，不在本仓生成）。
3. 重发后验证：
   - 启动日志不再出现 `activation_not_effective`；
   - `selection-v2 capability=enabled` 或等价状态；
   - 观察一轮 09:25/P-02 与观察池，确认没有因激活切换而空批。

## 16:30 财务预取（6.6）

```bash
cd ~/.local/share/stock-analysis-runtime
ls data/fundamentals/2026-11-23 | wc -l
python3 - <<'EOF'
import json, glob
path = sorted(glob.glob('data/fundamentals/2026-11-23/*.json'))[0]
payload = json.load(open(path))
print(path, {k: v.get('fiscal_period') for k, v in payload['kinds'].items()})
EOF
```

期望：非空缓存；`fiscal_period` 为 `Q1/H1/Q3/FY` 而非 null。

## 21:35 盘后

```bash
cd ~/.local/share/stock-analysis-runtime
grep -a "paper close confirmed date=2026-11-23" logs/monitor-launchd.stderr.log | tail -1
grep -a "evening_review" logs/monitor-launchd.stderr.log | tail -2
```

期望：`inserted=true`（首次）、`evening_review` 使用当日估值、R-07/R-13 均有终态。
