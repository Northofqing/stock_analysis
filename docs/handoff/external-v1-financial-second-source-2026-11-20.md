# ExternalV1 财务第二来源交接（2026-11-20）

## 状态

2026-11-20 主仓确认：第二来源采用 **Eastmoney**。本文件即对端实现要求。

主仓 6.6 目前只有 Sina 一条财务事实来源（`CompanyFinancialStatements`，
`provider=Sina`）。需要 ExternalV1 在同一 RPC `FinancialStatements` 下增加
**至少一个独立于 Sina 的第二供应商**，用于逐字段对账与主源故障时的显式降级。
本文件是给 Windows 端实现方的接口与验收清单，不含任何主仓内部实现细节。

## 现状与边界

- 主仓 `FinancialStatements` 每次最多 10 只票，按 `Balance/Income/CashFlow`
  三种报表分别请求；返回记录按 `lines[{key,source_label,unit,value}]` 保留原始
  科目，缺失值为 `null`，不补 0。
- 当前批次证据里 `provider=Sina`、`source_at` 为公告日或上游时间。
- 主仓不会猜测 `fiscal_period`；该字段现在为 `null`。

## 需要 ExternalV1 做的事

1. `FinancialStatements` 的 capability 中增加第二个 provider（建议 Eastmoney；
   不要用 Sina 的转发/镜像，必须独立上游）。
2. 保持现有响应 envelope 不变（`admission/complete/source_at/observed_at/
   batch_id/records[]`），仅新增/填充以下字段：
   - `provider`：第二供应商稳定标识（如 `Eastmoney`）。
   - `report_date`：报告期截止日 `YYYY-MM-DD`（不是公告日）。
   - `fiscal_period`：`Q1|H1|Q3|FY`；若上游只给报告期，请按
     `03-31→Q1, 06-30→H1, 09-30→Q3, 12-31→FY` 派生，并在证据里标
     `fiscal_period_derived=true`。
   - `currency`：`CNY`。
   - `lines[]` 至少包含以下 canonical key（单位：元）：
     - `biztotinco` 营业总收入（或 `bizinco` 营业收入）
     - `parenetp` 归母净利润（或 `netprofit` 净利润，需标明用哪个）
     - `totasset` 资产总计
     - `righaggr` 归母/所有者权益合计（需标明口径）
3. `source_at` 用报告期公告日；`observed_at` 用抓取时间；两者都不能空。
4. 同一批次内不允许混 provider；分 provider 各返回一个批次。
5. 失败语义保持现状：`admission=ADMITTED` 才可生产使用；`complete=false`
   必须显式返回，不能伪装成完整批次。

## 验收（在主仓侧执行）

```bash
python3 scripts/financial_second_source_reconcile.py \
  --date 2026-11-20 \
  --second-dir /path/to/second-source-json
```

- 第二源每票一个 JSON：`code, report_date, fiscal_period, currency,
  revenue, net_profit, total_assets, equity, source`。
- 期望：10 只样本 `MATCH`（相对差 ≤1%），`fiscal_period` 非空；
  任一 `DIVERGENT/PERIOD_MISMATCH/MISSING_*` 退出码 1。
- 主仓只读对账，不写库；差异只报告，不覆盖主源。

## 交付物

- ExternalV1 `FinancialStatements` 支持第二 provider 的构建版本号/commit；
- 10 只样本的第二源响应 JSON（按 `scripts/financial_second_source_reconcile.py`
  的输入格式）；
- 对账报告（脚本输出即可）。

## 联系点

主仓侧入口：`src/data_gateway/company.rs`（`CompanyDataGateway::financial_statements`）、
`src/bin/ticket_fundamentals.rs`（缓存写入）；对账脚本：
`scripts/financial_second_source_reconcile.py`。
