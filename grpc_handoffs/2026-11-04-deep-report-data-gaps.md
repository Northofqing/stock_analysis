# 深度研判报告的数据缺口（Mac → Windows gRPC）

日期：2026-11-04
来源项目：`stock_analysis`（Mac）
目标：`magic-market-grpc-server` / ExternalV1（Windows）
用途：深度研判报告 v2 要求“所有事实来自现有 gRPC，不造数”；以下为当前缺口。
原则：每项先确认服务端是否已返回；已返回的属客户端映射问题，不要求服务端新增；
未返回的按最小合同新增，不补造、不用代理值。

## 摘要

| 编号 | 优先级 | operation | 缺口 | 请求 |
| --- | --- | --- | --- | --- |
| GD-DR-01 | P0 | `InstrumentNews` / `GlobalNews` / `Announcements` | 客户端新闻工具目前走 Tavily/Serp/Bocha，不是 gRPC | 确认 per-stock 新闻合同与稳定性；客户端切 gRPC |
| GD-DR-02 | P0 | `FinancialStatements` | ROE、毛利率、营收/净利同比可能为 null | 确认记录是否已有；没有则加可选字段 |
| GD-DR-03 | P0 | `ResearchReports` | `summary`、`rating_change` 固定为 null | 确认合同；没有则加可选字段 |
| GD-DR-04 | P0 | 无 | 筹码分布由客户端从 K 线派生，不是 gRPC | 确认是否接受派生；否则新增 `ChipDistribution` |
| GD-DR-05 | P1 | 无 | Beta/年化波动/最大回撤无数据来源 | 新增 `RiskMetrics` 或报告删除该节 |
| GD-DR-06 | P1 | `MarketRankings` / `ProviderTopNRankings` | 缺横截面 rank/percentile | 增加 rank/percentile 字段，或新增窄 op |
| GD-DR-07 | P1 | `HistoricalBars` | 复权字段未证 | 确认 `adjustment`/`adjust_factor`；无则新增 |
| GD-DR-08 | P1 | `DragonTiger` / `MarketDragonTiger` | 本地桥 20s/45s 超时、0 字节 | 确认 Windows 侧延迟与可靠性 |
| GD-DR-09 | P2 | `T0Evidence` | Windows TDX 断供，T0 不可用 | 确认恢复 ETA；否则保持 typed unavailable |
| GD-DR-10 | P2 | `LimitPools` | `board_name` 常为 null | 确认 provider 有值时是否原样返回 |
| GD-DR-11 | P2 | `Consensus` / `TargetPrices` | 报告若需目标价/一致预期，需两次独立请求 | 确认字段与批次 lineage |
| GD-DR-12 | P2 | `CurrentAuctionObservations` | 本地桥无此 op，仅 ExternalV1 有 | 确认是否需要本地桥补齐 |

## GD-DR-01 P0：per-stock 新闻必须走 gRPC

现状：

- 2026-11-04 客户端已把 `FetchNewsTool` 从 Tavily/SerpAPI/Bocha 切到
  `InstrumentNews`（`src/agent/tools_news.rs`），仅接受 gRPC 批次；空结果返回
  `[数据缺失: InstrumentNews/records]`，不回退网页搜索。
- 仍需 Windows 侧确认 `InstrumentNews` 的稳定性与字段，以及 `GlobalNews` /
  `Announcements` 的补充合同。

请求：

1. 确认 `InstrumentNews`（schema v2，Sina 沪深 A 股公司新闻）在 Windows 侧可用；
   给一份真实响应示例与字段清单。
2. 确认 `GlobalNews`、`Announcements`（单票/全市场）可用于补充公司公告与市场新闻。
3. 确认 per-stock 查询的最小合同：
   `instrument` + `start` + `end` + `captured_through`（或省略日期 + limit）；
   记录至少含：标题、来源、发布时间、URL、provider、batch_id。
4. 如果 `InstrumentNews` 当前不稳定或字段不足，按上述最小合同补齐；不要要求客户端回退到网页搜索。

验收：

- 10 只票 × 5 个交易日，每只至少 1 条；无记录时返回 `VerifiedEmpty` 而不是错误。
- 每条记录有 `source_at`；批次有 `provider/batch_id/observed_at`。
- 客户端切换后，`FetchNewsTool` 不再引用 `search_service`。

## GD-DR-02 P0：财务比率字段

现状：

- 客户端工具描述明确：“仅返回上游可精确映射的指标，未提供的 ROE、利润率和同比字段保持 null”
  （`src/agent/tools.rs`）。
- 基本面分析师的评分规则需要：ROE、毛利率、营收同比、净利同比、PE/PB。
  没有这些字段时只能给 50 或 low confidence，等于角色失效。

请求：

1. 先确认 `FinancialStatements` v2 的记录是否已经包含
   `roe`、`gross_margin`、`revenue_yoy`、`net_profit_yoy`、`pe_ttm`、`pb_mrq`；
   若已包含，请给字段名/单位/示例，客户端补映射即可。
2. 若未包含，增加可选字段（不改变 v1/v2 既有字段）：
   `roe`（%）、`gross_margin`（%）、`revenue_yoy`（%）、`net_profit_yoy`（%）、
   `pe_ttm`、`pb_mrq`；缺失保持 `null`，不要填 0。
3. 保留 `fiscal_period`、`report_date_ms`、币种/单位；同比必须同期间、同 issuer。

验收：

- 1..=8 只 A 股、最近 20 季度；每条带期间与源日期。
- 缺失字段显式为 null；不得用行业均值/上年值补。
- 客户端基本面分析师能按规则打分，不再因字段缺失统一 50。

## GD-DR-03 P0：研报摘要与评级变化

现状：

- `ResearchReports` 返回 title/institution/rating/date/author/industry/report_id/urls；
  `summary` 与 `rating_change` 固定为 null（`src/agent/tools_research.rs`）。
- 消息面/板块分析师需要“评级上调/下调”作为催化证据；没有就只能看标题。

请求：

1. 确认合同是否已有 `summary`、`rating_change`；有则给字段名/示例。
2. 没有则增加可选字段：`summary`（字符串，可 null）、`rating_change`
   （`upgrade|downgrade|initiate|maintain|unknown`，可 null）。
3. 不要用标题/正文关键词推断评级变化；源未给就 null。

验收：

- 20 条研报，`summary` 非空或显式 null；`rating_change` 只能取上述枚举。
- 每条保留 `report_id`、`published_at`、`provider`、`batch_id`。

## GD-DR-04 P0：筹码分布（派生或新增 op）

现状：

- 客户端 `FetchChipDistributionTool` 用 `compute_chip_distribution` 从 K 线本地计算 CYQ
  （获利盘、平均成本、集中度、上方套牢区），不是 gRPC op。
- 这属于“确定性公式 + 已准入 K 线”，不是编造；但需要明确政策。

请求（二选一）：

A. 接受派生：客户端在 sidecar 记录 `formula=cyq-v1` + 输入 `HistoricalBars.batch_id`；
   服务端不需要改动。
B. 新增 `ChipDistribution` 窄 op：入参 `instrument`、`as_of`、`window`；
   记录 `profit_ratio`、`avg_cost`、`concentration_90`、`overhead_supply`、
   `source_at`、`provider`、`batch_id`。

建议：先按 A 执行；只有在派生结果与券商/TDX 客户端差异超过容忍度时，再做 B。

验收（若做 B）：

- 3 只票与客户端 CYQ 对比，profit_ratio 误差 ≤2pp、avg_cost 误差 ≤1%。
- 缺失时返回 typed unavailable，不用 0 补齐。

## GD-DR-05 P1：Beta / 年化波动 / 最大回撤

现状：

- v1 报告模板有“估计 Beta / 年化波动率 / 潜在最大回撤”，但没有数据来源；
  LLM 手填属于编造。
- v2 设计已改为“能从 `stock_daily` 算出才保留”，但按本次规则应来自 gRPC。

请求（二选一）：

A. 报告删除该节（推荐，成本最低）。
B. 新增 `RiskMetrics` 窄 op：入参 `instrument`、`benchmark`（默认沪深 300）、`window`（20/60/250）；
   记录 `beta`、`annualized_vol`、`max_drawdown`、`source_at`、`batch_id`。

验收（若做 B）：

- 3 只票与独立计算（同一批 bars）对比，beta 误差 ≤0.05、vol 误差 ≤1pp。
- 基准与窗口显式；缺失不补。

## GD-DR-06 P1：横截面 rank/percentile

现状：

- 报告“横截面定位”需要“板块前 X% / 全市场前 Y%”，现有
  `MarketRankings` / `ProviderTopNRankings` / `BoardFlows` 只给榜单，不给目标票的分位。
- 客户端本地算分位需要全市场样本，当前不可靠（`stock_daily` 只覆盖活跃票）。

请求：

1. 确认 `MarketRankings` / `ProviderTopNRankings` 是否已有 `rank`/`percentile`/
   `total_count` 字段；有则给字段名。
2. 没有则增加可选字段：`rank`、`percentile`（0-1）、`total_count`；
   至少覆盖：涨跌幅、量比、主力净流入；板块内与全市场两套。
3. 不要用榜单长度代替 `total_count`；不要用局部样本算分位。

验收：

- 5 只票、3 个交易日；客户端本地分位与 gRPC 分位误差 ≤1pp。
- 每份记录带 `trading_date`、`provider`、`batch_id`。

## GD-DR-07 P1：复权字段

现状：

- 报告用 MA/区间收益/Beta；若 bars 未复权，除权日会产生假跳空。
- `HistoricalBars` 记录有 `adjustment` 字段名，但取值语义未证；
  `CorporateActions` 有行动，但客户端没有复权因子。

请求：

1. 确认 `HistoricalBars` 的 `adjustment` 取值（`none|qfq|hfq`?）与是否按该口径返回价格。
2. 若只返回未复权，增加 `adjust_factor`（相对最新交易日的复权因子）或
   提供 `AdjustedBars` 窄 op；或者确认客户端可用 `CorporateActions` 自行计算。

验收：

- 600519 除权日前后 5 根 bar，复权后无假跳空；与券商/TDX 复权价误差 ≤0.5%。
- 明确 `adjustment` 语义，不允许客户端猜。

## GD-DR-08 P1：龙虎榜可靠性

现状：

- 本地桥 `DragonTiger`/`MarketDragonTiger` 实测 20s/45s 0 字节超时；
  Windows 侧有 SSE/SZSE 客户端，但未验证当前延迟。
- 资金面分析师把 LHB 作为加分项；不可用时只能 confidence=low。

请求：

1. 确认 Windows 侧 `DragonTiger` / `MarketDragonTiger` 当前可用性与 P95 延迟。
2. 若可用，给一份真实响应：日期、代码、席位、买入/卖出额、净买额、provider、batch_id。
3. 若不可用，明确 typed unavailable 与原因；不要让客户端用网页抓取补。

验收：

- 3 个交易日、每日 ≥20 条；P95 ≤5s；记录与交易所公开数据一致。
- 失败时返回明确 reason_code，不返回空成功。

## GD-DR-09 P2：T0Evidence

现状：Windows TDX 公网断，本地 TQ 不完整，T0 不可用（2026-11-03 已确认）。
请求：确认恢复 ETA；恢复前保持 typed unavailable，不用 Tencent quote/五档拼 T0。
验收：恢复后 1 只票 T0 四件套（quote/盘口/日 K/5 分钟）完整、`complete=true`。

## GD-DR-10 P2：LimitPools 的 board_name

现状：涨停池记录 `board_name` 常为 null（历史实测），但 `industry` 有值。
请求：确认 provider 有板块名时是否原样返回；没有就保持 null，不用概念标签猜。
验收：1 个交易日 top 20 涨停，`industry` 非空率 ≥90%；`board_name` 不猜。

## GD-DR-11 P2：Consensus / TargetPrices

现状：`Consensus` 只给年度 EPS 汇总；目标价在 `TargetPrices`；报告若需要一致预期，
必须两次独立请求并保留各自 batch lineage。
请求：确认两个 op 的字段与可用性；不要要求 `Consensus` 承载逐报告目标价。
验收：1 只票，两个批次各自 `batch_id/provider/source_at` 完整。

## GD-DR-12 P2：CurrentAuctionObservations

现状：仅 ExternalV1 有 op 61；本地桥同号是 `ChainBatch`，没有竞价。
请求：确认深度报告是否需要竞价；需要则客户端走 ExternalV1；本地桥不补。
验收：1 只票 live/final 两阶段各 1 条，`auction_unmatched` 允许 null（已修）。

## 客户端侧同步动作（不需要对端）

1. `FetchNewsTool` 已从 `search_service` 切到 `InstrumentNews`（2026-11-04）；
   无记录时标 `[数据缺失]`，不回退网页搜索。`GlobalNews`/`Announcements` 的补充待合同确认。
2. `FetchChipDistributionTool` 若继续派生，sidecar 记录 `formula=cyq-v1` + 输入 batch_id。
3. 报告 v2 删除 Beta/波动/回撤，除非 GD-DR-05 落地。
4. 所有缺失项写 `[数据缺失: op/field]`，并同步更新本文件状态。
