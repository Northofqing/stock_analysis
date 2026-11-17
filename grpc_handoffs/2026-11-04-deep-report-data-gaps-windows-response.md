# 深度研判报告数据缺口 — Windows 侧回执

日期：2026-11-04 16:47（Asia/Shanghai）
对象：`2026-11-04-deep-report-data-gaps.md`
服务：Windows `magic-market-grpc-server`，部署身份 `0.2.0 / 5b457681… / baca4ddb… / e1d3f0ee…`
范围：只读实测 + 当前源码合同；未改代码、未新增 op、未改 proto。

## 结论先行

- 新闻、公告、研报元数据、财务原始行、目标价、龙虎榜、涨停池、竞价在 Windows 侧已有可调用合同；客户端应优先切 gRPC。
- 财务比率、研报摘要/评级变化、Beta/波动/回撤、横截面 percentile、复权因子、`board_name` 当前不是服务端字段；不要用标题、榜单长度、行业均值或未复权价格猜。
- 筹码分布继续由客户端派生可以接受；服务端不必新增 op。
- 建议报告 v2 删除 Beta/年化波动/最大回撤一节，除非另做 Gate A。
- T0 仍不可用，保持 typed unavailable；本地桥也不要拿 Tencent quote/五档拼 T0。

## 逐项状态

| 编号 | Windows 判定 | 依据 |
| --- | --- | --- |
| GD-DR-01 | ✅ 已返回，客户端切 gRPC | `InstrumentNews`、`Announcements` 实测成功；字段含 title/publisher/published_at/url/evidence |
| GD-DR-02 | ⚠️ 只有原始财务行，没有 ROE/毛利率/同比比率 | Hithink 20 期原始 lines；PE/PB 在 `MarketStatistics`，字段名不是 `pe_ttm/pb_mrq` |
| GD-DR-03 | ❌ 无 `summary`/`rating_change` | `ResearchReport` 只有 title/rating/estimates/urls/evidence |
| GD-DR-04 | ✅ 接受客户端派生 | 服务端无 ChipDistribution；建议按 A 方案记录 formula + 输入 batch_id |
| GD-DR-05 | ❌ 无 RiskMetrics | 报告删除该节，或另做 Gate A |
| GD-DR-06 | ⚠️ 有 rank/universe_size/covered_count，无 percentile | `MarketRankingEntry` 有 `rank`；`ProviderTopNRankingEntry` 只有 ordinal，不是 rank |
| GD-DR-07 | ⚠️ 有 `adjustment`，实测为 `Unadjusted` | 无 `adjust_factor`，无 qfq/hfq；不能用未复权 bars 算跨除权 MA/Beta |
| GD-DR-08 | ✅ Windows 可用；本地桥超时是另一条链路 | `MarketDragonTiger` 2026-11-03 实测 5 条、complete=1；P95 未测 |
| GD-DR-09 | ❌ TDX 公网仍不可用 | T0 保持 typed unavailable，无 ETA |
| GD-DR-10 | ⚠️ `board_name` 恒为 null；`industry` 仅 Eastmoney 有 | THS 两个都 null；Eastmoney `board_name` 也固定 null |
| GD-DR-11 | ✅ 字段可用，需两次独立请求 | `TargetPrices` 实测有 low/mean/high + observations；`Consensus` 是另一 op |
| GD-DR-12 | ✅ 仅 ExternalV1 有 op 61 | 本地桥同号是 ChainBatch，不要在本桥补竞价 |

## 实测记录

### GD-DR-01 新闻与公告

`InstrumentNews` 600519，`2026-10-28..2026-11-04`，schema v2：
`selected_provider=Sina`，`records=10`，`complete=1`。记录字段：

```json
{
  "item_id": "https://finance.sina.com.cn/...",
  "title": "机构：白酒三季度营收降幅环比收窄...",
  "summary": null,
  "content": null,
  "publisher": "新浪财经",
  "url": "https://finance.sina.com.cn/...",
  "published_at": "2026-11-04T15:07:00+08:00",
  "instruments": [{"exchange":"Shanghai","code":"600519","asset_class":"Equity"}],
  "topics": [],
  "language": "zh-CN",
  "evidence": {
    "provider": "Sina",
    "source_at": "2026-11-04T15:07:00+08:00",
    "observed_at": "1793781954.000000000",
    "batch_id": "sina-company-news:sh600519:1793781954.000000000:pages-1"
  }
}
```

`Announcements` 600519，2026-10-28..2026-11-04，limit 5：
`selected_provider=Cninfo`，返回 2026 三季报公告，含
`announcement_id/title/published_at/canonical_url/pdf_url/evidence`。
单票的 `summary`、`content` 在当前来源为 null，但标题、来源、发布时间、URL、
provider、batch_id 均存在。客户端不需要 Tavily/Serp/Bocha 才能满足最小合同。

### GD-DR-02 财务

- 默认路由实测 `selected_provider=Sina`，`records=8`，`fiscal_period=null`，`lines` 用
  Sina 原始 key（如 `biztotinco/bizinco/biztotcost`），且多数 `unit=null`。
- 显式 `preferred_provider=HithinkFinance`、schema v2：`records=20`，`fiscal_period` 为
  `Q1/Q4` 等，`lines` 含 `basic_eps/operating_income/operating_costs/net_profit/
  parent_holder_net_profit`，单位 CNY 或 CNY/share，`announced_on`、`source_at` 保留。
- 记录没有 `roe`、`gross_margin`、`revenue_yoy`、`net_profit_yoy` 字段。
- PE/PB 不在 `FinancialStatements`；`MarketStatistics` 实测字段是
  `trailing_pe`、`static_pe`、`pb`，不是 `pe_ttm`/`pb_mrq`。需要 20 季度时客户端应显式选
  Hithink；默认 Sina 只有 8 期。

建议：先在客户端用原始 lines 按明确公式派生毛利率/ROE/同比，并记录输入 batch_id；
只有在需要“Provider 原生比率”时才新增可选字段，这属于合同变更，需 Gate A。

### GD-DR-03 研报

`ResearchReports` 实测 `selected_provider=Eastmoney`，返回 title/organization/rating/
author/industry/published_at/pdf_url/estimates/evidence。没有 `summary`，也没有
`rating_change`；`rating` 本身是有的（例如“买入”），但不能据相邻报告自行推断
“上调/下调”。

实际请求形状是 `scope/page/page_size`，不是报告里写的 `instrument/start/end/limit`。
若需要摘要，先走 `ResearchDocuments` 取原文；评级变化必须由来源明确给出，或由客户端
保留“未验证”而不推断。

### GD-DR-04 筹码

服务端没有 `ChipDistribution`。按报告 A 方案：客户端 `formula=cyq-v1`，sidecar 保存输入
`HistoricalBars.batch_id`、窗口和参数；服务端不改。只有与券商/TDX 客户端误差超阈值时，
再按 B 方案做 Gate A。

### GD-DR-05 Beta/波动/回撤

没有 `RiskMetrics`，也没有基准/窗口合同。建议报告 v2 删除该节；不要用未复权 bars 或
LLM 手填。若必须保留，另开 Gate A 定义 benchmark、window、复权口径和样本完整性。

### GD-DR-06 rank/percentile

- 当前 `MarketRankings` handler 注册的是 **bounded snapshot**，实测记录字段是
  `source_rank/reported_universe_size/fetched_count`，不是完整 `MarketRankingEntry`
  的 `rank/universe_size/covered_count`。`MarketRankingEntry` 全量结构存在于 core，
  但没有由这个 handler 返回。
- `ProviderTopNRankingEntry` 只有 `source_order_ordinal`、`provider_declared_total`，
  没有 rank/percentile。
- 没有 `percentile` 字段。2026-11-04 16:46 做了 3 次有界探测：1 次成功（约 1.23s，
  `reported_universe_size=5580`、`fetched_count=100`），2 次失败（约 6.5s/6.0s，
  `gRPC 14 / peer closed connection`）。所以端点是间歇性可用，不是稳定 SLA。

建议：只在成功批次中把 `source_rank/reported_universe_size` 当“该来源首屏排序”的
有限证据，不能据此声称目标票的全市场 percentile；不能用榜单长度或 `ProviderTopN`
的 ordinal 代替。若要求服务端直接给任意目标票的 percentile，另做窄 op + Gate A。

### GD-DR-07 复权

`Bar.adjustment` 字段存在；本次 Hithink 600519 日线实测每条都是 `"Unadjusted"`。
没有 `adjust_factor`，也没有 qfq/hfq 价格。`CorporateActions` 可提供行动，但客户端
必须自行按明确定义的复权公式处理；在完成前，跨除权日的 MA/区间收益/Beta 不得声称
已复权。

### GD-DR-08 龙虎榜

`MarketDragonTiger` 2026-11-03、limit 5 实测：
`selected_provider=Eastmoney`、`records=5`、`complete=1`、`source_at=2026-11-03`。
记录包含 entry/seat、买卖额、净额、营业部、evidence。Windows 侧这条请求成功；
本地桥的 20s/45s 0 字节是 Mac 本地桥链路，不是 Windows ExternalV1 的同一路径。
本次没有做 P95，不能把单次成功写成 ≤5s SLA。

### GD-DR-09 T0

TDX 公网仍为空（E2103，no alternative server）；`T0Evidence` 继续 typed unavailable。
没有恢复 ETA，不用 Tencent quote/五档拼 T0。

### GD-DR-10 LimitPools 的 board_name

- THS 路径：`industry=null`、`board_name=null`。
- Eastmoney 路径（2026-11-04 实测）：`industry` 有值（如“游戏Ⅱ”“冶钢原料”），
  `board_name` 仍为 null；请求 2026-11-03 时来源 qdate 已是 2026-11-04，按合同
  fail-closed 为 `does not match requested date`，不是空成功。
- 当前没有任何 Provider 映射 `board_name`；不要用概念标签补。

客户端若只需要行业，可显式选 Eastmoney；不要要求 `board_name` 非空。

### GD-DR-11 Consensus / TargetPrices

`TargetPrices` 实测返回 `low/mean/high`、`sample_count`、`contributor_count`、
`observations`，每条含 report_id/institution/published_on/源上下界/evidence。
`Consensus` 是年度 EPS 汇总，独立批次；两者不能互相替代，也不能把评级分布反造成目标价。

### GD-DR-12 CurrentAuctionObservations

op 61 只在 Windows ExternalV1；本地桥同号是 `ChainBatch`，没有竞价。深度报告若需要
live/final，客户端走 ExternalV1；本地桥不补。`auction_unmatched` 允许 null 的既有行为不变。

## 建议的客户端动作

1. `FetchNewsTool` 切 `InstrumentNews`（schema v2；必须带 `captured_through`）；
   公司公告另调 `Announcements`（带 `limit`）；无记录显示 `[数据缺失]`，不回退网页搜索。
2. 财务显式选 `HithinkFinance` 取 20 期原始 lines；PE/PB 另调 `MarketStatistics` 并映射
   `trailing_pe/static_pe/pb`；比率用明确公式派生并保留 batch_id。
3. 研报只使用 title/rating/organization/estimates；`summary`/`rating_change` 保持缺失，
   不推断。
4. 筹码按 A 方案派生；报告删除 Beta/波动/回撤。
5. rank/percentile 只在完整 `MarketRankings` 样本上派生；不要用 `ProviderTopN` ordinal。
6. `HistoricalBars` 按 `Unadjusted` 处理；跨除权分析先等复权方案，不要静默当 qfq。
7. 龙虎榜直接走 Windows ExternalV1；本地桥超时另查 Mac 本地桥。
8. T0 保持 typed unavailable；`board_name` 不强制；TargetPrices/Consensus 分开请求；
   op61 只走 ExternalV1。

## 未证明/边界

- 新闻只做了 600519 单票单区间，不是 10 票 × 5 日验收；`GlobalNews` 未单独做 live probe，
  合同结论来自当前源码与公开合同。
- 龙虎榜只做了一次 5 条，未测 P95；`Consensus` 未单独 live probe，`TargetPrices` 已实测。
- `MarketRankings` 3 次探测为 1 次成功、2 次 TLS 失败；成功批次是 bounded snapshot，
  不是完整全市场 rank/percentile。
- 财务比率没有服务端字段；若要求服务端出数，需要新的 Gate A，不是客户端映射问题。
- 本回执没有改 Windows 代码、op、proto 或部署身份。


## 明确结论

这份报告里，Windows 侧当前**不需要新增 P0 数据 op，也不需要改 proto**。12 项中：

- 4 项已可用，客户端直接切 gRPC 或改映射：GD-DR-01 新闻/公告、GD-DR-08 龙虎榜、GD-DR-11 TargetPrices、GD-DR-12 op61。
- 4 项已有原始数据，客户端派生或按原语义处理：GD-DR-02 财务原始行、GD-DR-04 筹码、GD-DR-06 rank、GD-DR-07 未复权日线。
- 4 项明确不做或不可用：GD-DR-03 无 summary/rating_change、GD-DR-05 删除风险指标、GD-DR-09 T0、GD-DR-10 board_name。
- 只有未来的“服务端原生财务比率”“服务端复权因子/AdjustedBars”“服务端 percentile 字段”需要 Gate A；本次不排期。

因此报告 v2 不应继续要求 `summary`、`rating_change`、`board_name`、Beta/波动/回撤这些当前不存在的字段；缺失项写 `[数据缺失: op/field]`，不要用网页搜索或估算补齐。

## 开发计划

### P0 — Mac 客户端（先做，Windows 不改代码）

1. 新闻工具切 gRPC
   - 使用 `InstrumentNews`（schema v2，必须传 `captured_through`）和 `Announcements`（必须传 `limit`）。
   - 记录 title/publisher/published_at/url/evidence；`summary/content` 为 null 时保留 null。
   - 删除 `FetchNewsTool` 对 `search_service`（Tavily/Serp/Bocha）的依赖。
   - 验收：10 只票 × 5 个交易日；无记录返回 verified empty，不报错、不回退网页搜索。

2. 财务工具补映射和派生
   - 显式选 `preferred_provider=HithinkFinance` 取 20 期原始 lines；不要依赖默认 Sina（只有 8 期）。
   - PE/PB 另调 `MarketStatistics`，映射 `trailing_pe`、`static_pe`、`pb`。
   - 毛利率/净利率/ROE/营收同比/净利同比由客户端按固定公式从原始 lines 派生；sidecar 记录公式版本和输入 batch_id。
   - 验收：1..8 只 A 股、最近 20 季度；缺失显式 null；不填 0、不用行业均值。

3. 研报与消息面
   - 只使用 title/rating/organization/estimates/published_at/evidence。
   - `summary` 需要时调用 `ResearchDocuments` 取原文；`rating_change` 不推断，保持缺失。
   - 验收：20 条研报；每条有 report_id/published_at/provider/batch_id；不出现“评级上调/下调”的伪造结论。

4. 筹码分布
   - 按 A 方案保留客户端 `compute_chip_distribution`，sidecar 记录 `formula=cyq-v1`、窗口、参数、输入 `HistoricalBars.batch_id`。
   - 服务端不新增 `ChipDistribution`。
   - 验收：3 只票与现有 CYQ 对比；profit_ratio 误差 ≤2pp、avg_cost ≤1%；缺失不填 0。

### P1 — Mac 客户端（与 P0 同批或紧随）

5. 报告裁剪
   - 删除 Beta/年化波动/最大回撤一节；不调用不存在的 RiskMetrics。
   - 横截面定位只在 `MarketRankings` 返回完整 `covered_count == universe_size` 时用 `rank/universe_size` 计算 percentile；不要用榜单长度或 `ProviderTopNRankingEntry.source_order_ordinal`。
   - 复权：`HistoricalBars.adjustment` 当前为 `Unadjusted`；跨除权分析先按 `CorporateActions` 自算，未完成前不声称已复权。
   - 龙虎榜改用 Windows ExternalV1 的 `MarketDragonTiger`/`DragonTiger`；不要再走本地桥 20s/45s 链路。
   - `LimitPools` 只用 `industry`（Eastmoney 有值），不要求 `board_name`；请求日期必须等于来源 qdate。
   - TargetPrices 与 Consensus 分两次请求，各自保留 batch lineage。
   - 竞价只走 ExternalV1 op 61；本地桥不补。

### P1 — Windows 侧（并行，只有一项可靠性任务）

6. `MarketRankings` 可用性
   - 对 Eastmoney TLS 端点做有界重复探测，确认 16:46 的 `Network Error / peer closed connection` 是瞬时还是持续。
   - 如果持续，评估现有已准入备用路由是否能提供同一 `rank/universe_size` 语义；不能提供就返回 typed unavailable，不新增 percentile 字段、不用局部样本补。
   - 产出：探测时间、成功/失败次数、延迟、reason_code；不修改对外合同。

7. Windows 侧不改的项
   - 新闻/公告、财务原始行、研报元数据、TargetPrices、龙虎榜、LimitPools、op61 均已可用；本次不改代码。
   - T0 保持 typed unavailable；`board_name` 保持 null；summary/rating_change、RiskMetrics、ChipDistribution 不新增。

### Gate A 后备（不排期）

只有出现“客户端无法稳定派生、且产品必须要求服务端原生值”的证据时，才分别评估：

- `FinancialStatement` 可选比率字段（需定义公式、期间口径、来源/派生标识）。
- `Bar.adjust_factor` 或 `AdjustedBars`（需定义复权基准日、公式、与 CorporateActions 的一致性）。
- `MarketRankingEntry.percentile`（需定义 universe、覆盖完整性、并列规则）。
- `RiskMetrics`（需定义 benchmark、window、样本完整性）。

在没有这些定义前，不写 proto、不加字段、不扩大 op 清单。

## 验收总表

| 项 | 负责侧 | 验收 |
| --- | --- | --- |
| 新闻切 gRPC | Mac | 10 票 × 5 日；无记录 verified empty |
| 财务 20 期 + 比率派生 | Mac | 1..8 票；原始行/单位/期间完整；派生公式可追溯 |
| 研报元数据 | Mac | 20 条；summary/rating_change 不伪造 |
| 筹码派生 | Mac | 3 票与 CYQ 对比；sidecar 有 batch_id |
| 删除风险指标 | Mac | 报告 v2 无 Beta/波动/回撤 |
| 横截面 percentile | Mac | 仅在完整 MarketRankings 上算；误差 ≤1pp |
| 复权 | Mac | 未复权明确标注；跨除权不产生假跳空 |
| 龙虎榜 | Mac + Windows | 3 日、每日 ≥20 条；P95 另测 |
| LimitPools | Mac | industry 可用；board_name 不强制 |
| T0 | 无 | 保持 unavailable，不拼数 |
| op61 | Mac | live/final 各 1 条，unmatched 可为 null |
