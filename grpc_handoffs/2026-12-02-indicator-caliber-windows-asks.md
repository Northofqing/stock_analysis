# 技术指标口径 — Windows gRPC 侧需要做什么

日期：2026-12-02
来源项目：`stock_analysis`（Mac）
对象：`magic-market-grpc-server` / ExternalV1（Windows）
范围：只讨论推送/技术卡使用的日线、涨跌幅、涨停判定、复权；不扩到新闻、财务、资金流。

## 结论先行

**当前指标口径不需要 Windows 侧新增 P0 op，也不需要改现有 proto。**

本轮发现的 `pct_chg=NULL` 根因在 Mac 客户端：

- Windows `magic.market.bar` 已经返回 `pct_chg`（`src/data_gateway/grpc_source/convert.rs:1417`）；
- Mac 的 `src/data_gateway/external_daily_bars.rs` 解码 `ExternalDailyBar` 时只取了
  `open/high/low/close/volume/amount`，**丢掉了 `pct_chg`**；
- `src/bin/external_bars_import.rs` 的 `INSERT INTO stock_daily` 也没有写 `pct_chg`。

所以不要要求 Windows 增加 `pct_chg` 字段；这是 Mac 侧导入器的 bug，已按
`pct_chg` 原值解析并写入 `stock_daily.pct_chg`，上游缺失时保持 `NULL`，不补算。

同样，ST/5%/20cm/30cm 涨停阈值不需要 Windows 新字段：

- `SecurityMetadata` 已经返回 `is_st`、`price_limit_percent`、`board`；
- 当前 `src/monitor/ticket_regime.rs` 仍按代码前缀写死 29.5/19.5/9.85，
  没有消费这些字段；这是 Mac 侧未接线，不是 Windows 缺数据。

## 唯一可能需要 Windows 开发的事项（P1，可选）

### 复权日线或复权因子

现状：

- `HistoricalBars` 的 `Bar.adjustment` 当前实测为 `Unadjusted`（2026-11-04 回函）；
- Windows 没有返回 `adjust_factor`，也没有 qfq/hfq 价格；
- Mac 的 MA/ATR/MACD/RSI/5日量比在跨除权日会失真。

如果要求“指标数值在除权日也不产生假跳空”，有两条路：

A. **Windows 新增** `adjust_factor`（推荐，最小合同）
   - 每条日线增加可选字段：`adjust_factor: number|null`
   - 定义：相对最新交易日的复权因子；或明确 `qfq`/`hfq` 基准
   - 同时明确 `adjustment` 枚举语义（`Unadjusted|Qfq|Hfq`）
   - 验收：600519 除权日前后 5 根 bar，复权后无假跳空；与券商/TDX 复权价误差 ≤0.5%
   - 不要求改现有字段；缺失时客户端保持 `NULL`，不得用 close/prev_close 猜

B. **Windows 新增** `AdjustedBars` 窄 op
   - 入参：`instrument`、`start`、`end`、`adjustment=qfq|hfq`
   - 记录：与 `HistoricalBars` 相同的 OHLCV + `pct_chg` + `adjustment` + `batch_id`
   - 验收同上

如果选择 **Mac 侧用 `CorporateActions` 自算复权**，则 Windows 不需要新增代码；但需要
`CorporateActions` 的字段/完整性已经可用，且客户端必须声明公式版本与输入 batch_id。

### 需要 Windows 确认、不需要改代码

1. `HistoricalBars` 的 `pct_chg` 是否在所有 provider/批次都稳定返回；
   缺失时是否显式为 `null`（客户端会保持 `NULL`，不补 0）。
2. `HistoricalBars` 的 `settled` 语义：收盘后是否恒为 true；未收盘批次是否明确 false。
3. `HistoricalBars` 的 `adjustment` 当前是否仍为 `Unadjusted`；如果未来切 qfq/hfq，
   需要提前通知客户端，不能静默改语义。
4. `SecurityMetadata` 的 `price_limit_percent` 是否按 ST/板块动态给值；
   `price_limit_version` 当前为空是否仍按 M1 冻结语义处理。

## 明确不需要 Windows 做的事

- 不需要新增 `pct_chg` 字段（已有，Mac 解码器漏读）
- 不需要新增 ST 标记（`SecurityMetadata.is_st` 已有）
- 不需要新增 5%/10%/20%/30% 涨停阈值（`price_limit_percent` 已有）
- 不需要为了推送主文案新增 MACD/KDJ/RSI 字段（口径已收窄为只展示量价）
- 不需要新增 `board_name`（指标口径不依赖）
- 不需要新增 `MarketRankings.percentile`（不是指标口径）
- 不需要新增 `RiskMetrics`（不是指标口径）

## 建议回复格式

如果 Windows 侧只做确认：

> `pct_chg`/`settled` 在 HistoricalBars 当前合同中的返回规则如下：……
> `adjustment` 仍为 Unadjusted；暂不提供 adjust_factor。

如果 Windows 侧排期复权：

> 选择 A：新增 `adjust_factor`，预计……；或选择 B：新增 `AdjustedBars`，预计……。
