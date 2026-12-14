# 推送里的技术指标口径

适用：盘前热点、09:25 竞价参考、持仓摘要、R-07 明日观察池、盘中触发确认、盘中异动告警。
**仓库目标（2026-12-01 起）**：这些主推送只展示量价描述（如 `量价 放量上涨`、`量价 放量滞涨`）；
MACD/KDJ/SKDJ/RSI/5日量比等分析数值不再进入主推送正文，保留在技术卡/分析层。
主推送描述同样**不参与触发，不是买入/卖出信号**。

F2-A 口径（2026-12-01）：R-07 明日观察池、盘中触发确认、盘中异动告警也一并只展示量价描述；全量 MACD/KDJ/SKDJ/RSI/5日量比只保留在技术卡/分析层。

> **历史部署记录（2026-12-11 09:55 CST）** 当时运行根 binary 为
> `6504f278e20a4c2cbd6edb1be32347bab8d1291d333cb4c4d1c6c3e47394eaec`，PID `962`，
> 包含 NewsFlash 同批高分强度排序、N02 Top3 同强度确定性/时间排序，以及此前的
> `config_hash`/`output_kind`、ticket_paper_intent、明日计划日期和观察池名修复；
> 来源 master `302025685`。`09:55:34` core DB 绑定完成，`09:55:40` health OK。
> 上一版 `b021aa67...`/PID `96607` 已停止，备份为
> `monitor.pre-deploy-20261211-095005`。
> （tag `release-20261209-integrated` 基于 `f10b44ae9`，`d638a71ab` 追加技术指标文档和社保盘后脚本）；随后
> `39771ae79` 多周期推送股票名称改动已纳入同一 `f4dba7...` binary（重建 hash 不变）。
> 包含 `16a8a9261` 的推送/ticket 冻结改动、`5034698af` 推送可靠性修复合并、
> `f10b44ae9` 审计性能合并。
> 11:45 午休窗口 `data_mode=Unsafe`，缺 `Quote/Kline/MoneyFlow/News/OrderBook`，
> 属非连续竞价时段缺行情；`paper_ledger_integrity_failure=0`。
> 绑定 root 为 `/Users/zhangzhen/.local/share/stock-analysis-runtime`；
> monitor LaunchAgent plist 已禁用并移至
> `/Users/zhangzhen/Library/LaunchAgents/com.stockanalysis.monitor.plist.disabled-20261209-manual`；
> 当前是手工进程，使用 `scripts/deploy_monitor_manual.sh` 构建/停旧/启动/记录 pidfile。
> 其他 launchd（grpc bridge、watchdog、acceptance、prediction-verify、weekly、
> daily-bars）未移除。
> 上一版 `2fa9b104...`/PID `83612` 已停止，保存在
> `target/release/monitor.pre-d638-2fa9`；更早 `6ecfb8b6...` 保存在
> `target/release/monitor.pre-integrated-20261209-6ecfb`；DB 备份为
> `data/backup/stock_analysis-20261209-0931-pre-integrated.db`。
> 严格版仍保留：持仓摘要移除 MA20/ATR 技术参考、竞价正文移除 `ma 回踩` 文案、
> 主推送只展示量价描述；「量比(含当日)」「RSI≥25 守门」、P1 `pct_chg` 未知状态、
> `external_bars_import` 保留 `pct_chg`、`ticket_regime`/`ticket_card`/`buy_zone`
> 优先精确涨停价、`adjustment_gap` 标记均已进入此 binary。
> G1 摊薄成本治理：`stock_position.buy_price` 只作为券商摊薄成本展示；
> ticket card、09:25 竞价参考、明日计划、HoldingPlan 不再由它推导止损线、
> 减仓区、移动止盈或浮盈亏。完整 FIFO 的 4 只票（001216/600396/600667/600703）
> 已从 `position_cost_basis` 恢复成本型 HoldingPlan；002131/002421 只有 12/7
> snapshot anchor，标 `ANCHOR/estimated`，仍跳过成本型建议。
> activation/selection-v2 仍未重发。

## 1. 数据口径

- 盘前、竞价及盘中只读业务日之前已入库的日线。R-07 盘后允许读取当日已入库的日线。
- 量价摘要显示实际取到的日线日期，如 `量价 正常（2026-12-11 未复权）`。个股缺数时可能早于上一交易日。少于 7 根、前收无效或前五日均量为零时不生成摘要。
- 量价仅用于解释历史行情。它不参与 Ticket 触发、风控、报价资格或成交验收。
- 该日线当前来自 `HistoricalBars`；按 2026-11-04 上游回函（`grpc_handoffs/2026-11-04-deep-report-data-gaps-windows-response.md:26/:171`），`HistoricalBars` 实测为 **Unadjusted（未复权）**，不是前复权；跨除权日的 MA/ATR/MACD/RSI 等会失真。涨停判定优先使用该日精确涨停价，缺失才按 `pct_chg` 和板块阈值判断。
- `ticket_card` 和 `buy_zone` 自 2026-12-02 起对回看窗口内的公司行动打 `adjustment_gap`，分别显示“除权窗口（指标未复权）”和“除权窗口：指标未复权，MA/买点仅作参考”；这是可见性标记，不是复权修复。其它直接消费日线的路径尚未统一加这个标记。
- `5日量比 = 最后一根成交量 / 前 5 个交易日平均成交量`（不含最后一根）。
- 阈值常量见 `src/monitor/ticket_card.rs` 的 `VOLUME_HEAVY_RATIO` 等。
  - 放量：`ratio >= 1.8`
  - 缩量：`ratio <= 0.8`
  - 放量滞涨的“价格没动”：`|涨跌幅| <= 1%`
  - 放量滞涨的“有振幅”：`振幅 >= 3%`

## 2. 分析层字段（主推送不展示）

主推送的日线摘要只保留定性量价、日期和复权口径。完整数值留在技术卡和分析层。

| 字段 | 参数/口径 | 含义 | 参与触发？ |
|---|---|---|---|
| 竞价量比 | 竞价首段量比；09:25 前可能只有首段，缺失为 N/A | 只作参考列 | 否 |
| MACD | EMA6 − EMA13；DEA=EMA5；柱=`2×(DIF−DEA)`；金叉/死叉检测最近 3 根 | `金叉/死叉/无交叉 + 柱值` | 否 |
| KDJ | RSV 9；K/D 递归 SMA(3,1)（α=1/3，非简单 MA(3)）；J=`3K−2D` | `K/D/J` 三个数 | 否 |
| SKDJ | RSV 40；K/D EMA 5；J=`3K−2D`；少于 40 根日线不输出 | `K/D/J` 三个数 | 否 |
| RSI | 6/12/24 周期 | `RSI6/RSI12/RSI24` 三个数 | 否 |
| 形态 / 量价 | 最后一根日线的量价标签，见下表 | 如 `放量上涨`、`缩量涨停` | 否 |
| 5日量比 | 最后一根日线量 / 前 5 个交易日均量 | 量能倍数 | 否 |
| MA20 | 20 日均线；仅技术卡/分析层 | 该日收盘价相对均线的位置（技术卡） | 否 |
| ATR14 | 14 日真实波幅；仅技术卡/分析层 | `ATR14` 与 `1×/2×ATR`（技术卡） | 否 |
| 振幅 | `(high−low)/前收×100`；仅 ticket card 渲染 | 日振幅 | 否 |

补充：

- `MACD 金叉/死叉` 是最近 3 根日线内的交叉，不是“今天刚交叉”的保证。
- `KDJ/RSI/SKDJ` 只给原始数值，推送没有定义超买/超卖阈值，也没有用它们做触发。
- `MA20/ATR14` 不进入任何主推送；只在技术卡/分析层出现，盘前热点/09:25/持仓摘要都不展示。
- `竞价量比` 不是 `5日量比`；两者不要混用。

## 3. 量价标签定义

| 标签 | 判定 |
|---|---|
| 缩量涨停 | 涨停，且 `ratio <= 0.8` |
| 放量涨停 | 涨停，且 `ratio >= 1.8` |
| 涨停（量能中性） | 涨停，且 `0.8 < ratio < 1.8` |
| 放量滞涨 | `ratio >= 1.8`，`|涨跌幅| <= 1%`，`振幅 >= 3%` |
| 放量上涨 | `ratio >= 1.8`，`涨跌幅 > 0` |
| 放量下跌 | `ratio >= 1.8`，`涨跌幅 < 0` |
| 缩量回调 | `ratio <= 0.8`，`涨跌幅 < 0` |
| 缩量上涨 | `ratio <= 0.8`，`涨跌幅 > 0` |
| 量价正常 | 以上都不满足 |
| 量价背离（新高缩量） | 收盘创 20 日新高，且最近 3 日均量 < 此前 10 日均量的 80%；替换“量价正常/缩量上涨” |

涨停阈值按板块分档，来自 `ticket_regime::limit_up_pct(code)`，不是统一 10%。

ST 票的 5% 涨停：`ticket_regime`、`ticket_card` 和 `buy_zone` 现在都优先用 `trading_fact_snapshot.limit_up`（交易所/元数据精确涨停价），有该日 facts 时可识别 ST 5%，即使 `pct_chg` 缺失也能判。但 facts 缺失的日期仍回退到 29.5/19.5/9.85 三档；`limit_up_pct(code)` 本身仍无法从代码判断 ST，因此 facts 缺失时 ST 的“昨日涨停（不追高）”、连板超买门和缩量/放量涨停标签仍可能失效。

## 4. 容易误读的点

- `放量上涨` 表示所标日期收涨、成交量至少是此前 5 日均量的 1.8 倍，且未优先归为涨停或滞涨，
  不表示突破、不表示主力流入、不表示今天还能涨。
- `5日量比` 不是竞价量比；09:25 文案里的
  `竞价量比 0.00（未参与触发）` 是另一项，且当前不参与触发。
- 还有一对容易混的“量比”：
  - `stock_daily.volume_ratio` 是“当日量 / 含当日的近 5 日均量”
  - `ticket_card` 的 `5日量比` 是“当日量 / 不含当日的近 5 日均量”
  - 技术卡分别标为 `量比(含当日)` 和 `5日量比(不含当日)`。
- ST 票 5% 涨停只在 `trading_fact_snapshot.limit_up` 有当日记录时可识别；facts 缺失时 `昨日涨停（不追高）` 和涨停标签对 ST 仍可能失效。
- 量价背离（新高缩量）是按最近 3 日均量对比此前 10 日均量判断；它可能与 `放量上涨` 同时存在，因为当日量高、但 3 日均量仍低。看到两者并存时，以“近 3 日缩量”解释背离，不要误读成互相矛盾。
- `ATR14` 是 `SMA(TR,14)`，不是 Wilder/RMA；技术卡给 1×/2× 参考位，持仓摘要不再展示技术指标。
- 以摘要中的实际日线日期为准。停牌或缺少行情都可能导致日线滞后，单凭日期无法区分原因。
- 代码注释明确写“阈值是定性观察口径，不是买卖信号；后续要用触发后收益校准”
  （`ticket_card.rs:596`）。
- 因此不能用“放量上涨”单独解释买入推送；真正的 paper 买入还需要
  `PaperRiskContext`、触发、成交和 `PaperBuy` 投递。

### 提案价格和盘中突破

- 提案区间两端相同时，竞价、定向监控和突破确认将该单价标为参考价。回踩判定仍使用区间。
- 竞价文案比较提案快照中的突破位，同时展示用于比较的值。缺少该值就标缺失。
- 盘中突破判定使用触发日之前最近一根有最高价的日线。该值可能不同于提案快照。
  例如 `000030` 的提案参考价为 3.44，提案突破位为 3.71，12 月 14 日盘中实际比较的前高为 4.08。
  价格触及、生成模拟意图和模拟成交是三个独立事实。

## 5. 代码位置

- 量价标签计算：`src/monitor/ticket_card.rs` 的 `compute_volume_price`
- 日线指标计算：`src/monitor/ticket_card.rs` 的 `compute_tech`
  - MACD：`src/indicators/macd.rs`，参数 `6/13/5`，交叉检测 `detect_cross(...,3)`
  - KDJ：`src/indicators/kdj.rs`，参数 `9/3/3`
  - SKDJ：`src/indicators/skdj.rs`，参数 `40/5`，少于 40 根不输出
  - RSI：`src/indicators/rsi.rs`，周期 `6/12/24`；`compute_tech` 少于 25 根不输出 RSI24
- 渲染到日线摘要：`src/monitor/ticket_card.rs` 的 `daily_note_before` / `format_daily_note`
- 主推送量价描述：`daily_description_before` / `volume_description`
- 盘前热点展示：`src/bin/monitor/push_templates.rs` 的 `render_bound_preopen_news_hot`
- 竞价参考展示：`src/monitor/ticket_auction_price.rs` 的 `render_auction_*`
- 技术卡 MA20/ATR14：`src/monitor/ticket_card.rs` 的 `holding_tech_note`（分析层；主推送不调用）
- 振幅：`src/monitor/ticket_card.rs` 的 `Card::render`
- 10:30/14:00 多周期只读：`src/bin/monitor/main.rs` 的 `intraday_multi_timeframe_loop`；每条必须以 `名称(代码)` 展示，名称解析先走 security identity Gateway，缺失时从 `stock_position` / `user_position_snapshot_item` / `catalyst_watchlist_daily` / `pushed_stocks` 只读补名，不得只显示代码。

## 6. VOL / 指标实现状态（2026-12-01）

这一节只记录现状，不代表这些指标参与买卖决策。

| 项目 | 代码/数据位置 | 现状 | 是否参与 ticket 决策 |
|---|---|---|---|
| 原始 VOL | `stock_daily.volume`；`src/monitor/ticket_card.rs:397` 读取 | 有日线成交量 | 否 |
| VOL MA5/10/20 | 日线无实现、无字段；`strategy/multi_timeframe.rs` 有 H1/M15 量 MA5，但不用于日线 ticket | **日线均量线未实现** | 否 |
| 5日量比 | `src/monitor/ticket_card.rs:597` `compute_volume_price`；`:607-620` 计算 | 最后一根日线量 / 前 5 日均量 | 否，只展示 |
| 日线量比 | `stock_daily.volume_ratio` | 数据库字段，`buy_zone.rs:216` 读取 | 否 |
| 竞价量比 | `src/monitor/auction_watch.rs` 的 `auction_volume_ratio` | 首段参考，缺失 N/A | 否 |
| 换手率 | 行情模型 `turnover_rate` | 旧分析/筹码/多因子使用 | 否，ticket 不读 |
| OBV | 无模块、无数据 | **未实现** | 否 |
| BOLL | `src/strategy/boll_macd.rs` | 旧分析、paper 卖出使用 | 否 |
| MACD | `src/indicators/macd.rs`；`ticket_card` 展示 | 技术卡/分析层；旧策略和 paper 卖出用 | 否 |
| KDJ/SKDJ/RSI | `src/indicators/` | 技术卡/旧策略/分析 | 否 |
| MA5/10/20 | `src/monitor/buy_zone.rs` | 趋势分类、回踩区间、放弃价 | **是** |
| MA60 | `src/trading/paper_sell.rs`、旧分析 | 卖出/旧分析 | 否 |

关键边界：

- ticket 入场当前是 `confirmation = price_only`；`ticket_entry_proposal.rs` 把 `volume_ratio` 放进 `missing_fields`，没有量能确认。
- `buy_zone.rs` 文案明确写“量比未校验（自行确认）”。
- 量价标签、MACD/KDJ/RSI 说明所标日期的历史行情，不能单独解释买入推送。
- 不能用当天收盘成交量回填当天入场，否则是未来函数；日线量比只能作为入场前已知的背景。
- 纯量价摘要最多读取 21 根日线，足够对比此前 20 日最高收盘价。完整技术卡仍读取最近 120 根，EMA 以窗口首值播种，数值与全历史客户端可能有微差。
- RSI24 需要至少 25 根；20–24 根时 `compute_tech` 不输出 RSI，并记录 `rsi24_bars<25`。
- ATR14 是 `SMA(TR,14)`；技术卡用 1×/2×，持仓摘要不再展示技术指标。
- `stock_daily.volume_ratio` 含当日；`ticket_card` 的 5日量比不含当日，两者不是同一个数。
- 精确涨停价和 `pct_chg` 均缺时，`limit_up_known=false`，显示“涨停判定缺失”。已知未涨停但缺 `pct_chg` 时显示“涨跌幅缺失”。有精确涨停价且收盘已达涨停时，可以按量能区分缩量、放量和中性。

## 7. 后续优化方案（未实施）

方向：四层拆分，不做“多指标全 AND”。

1. **选票层**：维持新闻/板块/P01 入口；先评估 `board_rotation` 是否降级，不新增财务硬门。
2. **盘前结构层**：用 `buy_zone` 已有的 MA5/10/20、close vs MA20、前一日 `volume_ratio`、超买门，形成 0~3 分 `SetupQuality`，只降级不硬丢。
3. **盘中触发层**：价格触发不变；新增 `confirmation=price_only|price+auction_volume`，第一版只记录不拦截；没有分时累计量就不伪装成完整量能确认。
4. **退出层**：优先对照现有 `paper_sell` 的 ATR/三级止损/布林+MACD 顶部减仓与 `rr_trail3_exploratory`，先修止损，再谈入场指标。

验证要求：

- 178 笔成熟样本上先做只读分层，每臂 n≥30；不显著不上生产。
- 财务数据暂不进入 ticket 选股；单季同比噪声大、当前覆盖率不足。
- 优化方案的具体执行状态写在本文件；未实施前不得在推送里写成“已确认”。

## 8. 市场级指标（创业板/北向/南向）

市场级指标只作为**环境/风险预算**，不替代个股价格触发，也不直接决定选股。

| 指标 | 代码/数据位置 | 现状 | 是否参与 ticket |
|---|---|---|---|
| 创业板指涨幅 | `MarketAnalyzer::MAIN_INDICES_LIST` 的 `sz399006`；`src/market_analyzer/indices.rs` 走 `IndexDataGateway::realtime_quotes` | 有实时指数行情；R-02 盘面展示；`market_stage_confidence` 有 `chinext_chg` 打分但未接到 monitor | 否 |
| 上证/科创涨幅 | 同上：`sh000001`、`sh000688` | 有实时指数行情，R-02 展示 | 否 |
| 北向净流入 | `CapitalDataGateway::northbound_daily`（HKEX 日频） | 只有 `total_turnover`/`quota_balance`/Top10，**没有净买入**；`MarketAnalyzer` 明确 `north_flow=None`（BR-164） | 否 |
| 南向资金 | 无 | **未实现，无代码/数据** | 否 |
| 两市成交额/涨跌家数/涨跌停 | `MarketAnalyzer::get_market_statistics`；`MarketOverview` | 有盘面统计，R-02 展示 | 否 |

关键边界：

- 北向“成交额”不是“净流入”，不能把 `total_turnover` 当资金方向；这是当前代码主动拒绝的伪数据。
- 如果接入盘中北向/南向净流入，必须先有明确的上游合同字段和时间戳；不能用估算或跨源拼接。
- 创业板指可以作为市场风险层的输入，但阈值必须先在成熟样本上验证；不能因为指数涨跌就直接改个股买点。
- 盘中指数行情必须带 `observed_at`/批次证据；过期行情不能当作当前市场状态。

建议位置：

```text
MarketRegimeContext
  chinext_chg_pct
  sh_chg_pct
  star_chg_pct
  up_count / down_count / limit_up_count / limit_down_count
  total_amount
  north_net_flow: Option<f64>   // 只有拿到净流入合同才填
  south_net_flow: Option<f64>   // 当前无源，保持 None
  observed_at / source_health
```

用途顺序：

1. 先只记录到 `ticket_decision.context_json` 和 shadow 分析，不参与触发。
2. 验证“创业板弱 + 跌停扩散”是否真的降低突破胜率；有分层再加入场权限/仓位折扣。
3. 北向/南向没有可靠净流入前，一律 `None`，不补 0、不猜方向。

## 9. 资金流三层漏斗（未实施）

目标结构：

```text
市场资金环境 → 风险预算/是否允许开新仓
        ↓
板块资金流   → 候选板块和优先级
        ↓
个股资金流   → 入场确认/降级
        ↓
价格与均线触发 → 最终买点
```

### 9.1 当前数据能力

| 层级 | 数据 | 现状 | 能否直接用于决策 |
|---|---|---|---|
| 市场 | 创业板指、上证、科创实时指数 | `IndexDataGateway::realtime_quotes`；`sz399006` 已在 `MAIN_INDICES_LIST` | 可做市场环境，但尚未接 ticket |
| 市场 | 北向净流入 | `northbound_daily` 只有成交额/配额，无净买入；`north_flow=None` | **不能** |
| 市场 | 南向资金 | 无实现 | **不能** |
| 板块 | `board_ranking_daily` | 累计 7294 行（2026-10-16 至 2026-12-01）；今日 372 行；`main_inflow` 有 200 条，`vol_ratio/turnover/day1_ratio/day5_ratio` 今日为空 | 可做板块 main_inflow/涨幅/排名；其余字段待补 |
| 个股 | `InstrumentFundFlowFact` | 有 `main_net/main_ratio_percent/super_large_net/large_net/medium_net/small_net`；仅 `data_provider/service.rs` 调用，未落表 | **不能回测**，需先落快照 |

### 9.2 分层职责

1. **市场层**
   - 只决定风险预算、是否允许开新仓、paper 仓位折扣
   - 不直接选股
   - 当前可用输入：创业板/上证/科创涨跌、涨跌家数、涨跌停、成交额
   - 北向/南向没有净流入前保持 `None`

2. **板块层**
   - 用 `board_ranking_daily` 的 `main_inflow / change_pct / rank_position`
   - `day1_ratio / day5_ratio` 有值时才计算资金加速度
   - 输出：板块优先级/降级，不直接给个股买点

3. **个股层**
   - 用 `InstrumentFundFlowFact` 的 `main_net / super_large_net / main_ratio_percent`
   - 只做入场确认，不单独触发买入
   - 缺失数据 → 不确认，不补 0

4. **价格层**
   - 继续用现有 `EntryPolicy`：回踩区间、突破前高、放弃价、超买门
   - 资金流不能替代价格触发

### 9.3 约束

- 不做“市场 + 板块 + 个股三层全部正流入才买”的全 AND；会把样本压碎。
- 北向成交额不是净流入；南向无源，不能估算。
- 个股资金流没有历史表，先落快照，n≥30 再验证。
- 资金流转弱可以提示减仓，但不能替代 `paper_sell` 的 ATR/止损/止盈规则。
- 所有数据必须带 `observed_at` / `period_at`，过期数据不能冒充当前状态。

### 9.4 落地顺序

```text
Phase 0  只读审计：字段覆盖率、快照表、时间戳
Phase 1  shadow：写入 ticket_decision.context_json，只记录不拦截
Phase 2  验证：板块历史回测 + 个股快照 n≥30，baseline vs 各层
Phase 3  paper：只影响 paper 入场权限/仓位
Phase 4  生产：有显著证据后再启用
```

## 10. 数值真值验证方案（2026-12-01，未执行）

目标不是证明所有指标都正确，而是证明或证伪：

> 实际到达推送的指标值，在它所支撑的决策上是否足够正确；如果不对，错在输入、算法、展示还是决策映射。

### 10.1 先画“指标 → 决策”依赖图

不能按指标数量平均用力。当前代码分层：

- **决策级**：MA5/MA10/MA20/MA60（买点/卖出）、ATR14（paper 动态止损）、
  BOLL/MACD（paper 卖出）、`pct_chg`/涨停价（涨停判定）。
- **展示级**：MACD/KDJ/SKDJ/RSI 技术卡、5日量比和量价标签。
- ticket 入场当前是 `confirmation = "price_only"`；`volume_ratio` 在
  `missing_fields`，量价标签不参与触发。

深度分配：

- 决策级指标：逐值重算 + 边界矩阵 + PIT 回放 + 决策影响。
- 展示级指标：共享一批边界输入 + 一组 golden 值，证明没有系统性错值，
  不铺“每个指标 × 六类事件”的矩阵。

### 10.2 专家会先做、但原方案没要求的事

1. **先验输入和时点，再验公式**
   - 复权、混源、停牌缺 bar、重复 bar、排序、当日未收盘量、`source_at/observed_at`。
   - 参数 `6/13/5` 正确，不代表 DIF 正确。

2. **先定决策容差，不只定浮点 epsilon**
   - 数值：价格型 `1e-6` 绝对 / `1e-9` 相对；比率 `1e-9`；标签 exact。
   - 决策：止损价 `≤1bp`；交叉日 `≤1 个交易日`；新高/涨停 exact。
   - 只有超过决策容差的差异才升级为 finding。

3. **用证伪设计**
   - 先构造会让决策翻转的输入：除权断点、停牌缺口、20–24 根次新、
     零成交量、涨跌停、ST、20cm、北交所。
   - 不翻转的差异降级为数值噪声。

4. **误差分解**
   - 输入错 / 算法错 / 展示错 / 决策映射错。
   - 四类修复归属不同，不能混成一张“指标不准”清单。

5. **量化暴露面**
   - 受影响票数、已推送卡数、决策数。
   - 没有暴露面的 finding 只能算风险提示。

6. **留回归裁判**
   - 固定输入数组 + 期望值；改播种/窗口/复权/排序必须失败。

### 10.3 原始素材

- **部署工件**：运行根 binary、`launchctl` program、BuildIdentity/activation。
  - 2026-12-01 只读核对：repo HEAD `d328f53d9`，运行根 binary
    `5f21d38c1684cd5d94e481772caf5d9652289dca7eb6379ae413512e985705db`，
    两者不同一；验证前必须先选目标。
- **上游原始 wire**：`HistoricalBars` live payload 的 `adjustment`、`settled`、
  `source_at/observed_at`；op 61 竞价原始 payload。不能只看转换后的 `stock_daily`。
- **库内原始行**：`stock_daily` 的 `data_source`、`created_at`、`updated_at`、
  `pct_chg`、`is_limit_up`；必要时回看 `tdx_day` 原始文件。
- **公司行动/日历**：分红、送转、除权日、停牌、交易日历、交易所官方收盘价/涨停价。
- **推送审计**：`push_log`、`durable_delivery.sqlite3` 的实际发出值。
- **推送时刻日志**：当时加载了哪些 bar、哪个 provider、时效如何。
- 不把本文档、上一轮审查报告、参数表当成事实。

### 10.4 方法与工具

- scratch venv 安装 `numpy`、`pandas`、`pandas-ta`，必要时 TA-Lib。
  - 当前系统 Python 这三个都缺失，需要先建 venv。
- 至少两套参考实现：
  1. TA-Lib / pandas-ta；
  2. 自己独立写的 Python 参考实现（不同代码谱系）。
- 对齐 warmup：
  - TA-Lib EMA 常用 SMA 播种，本项目用首值播种；
  - 只比收敛段，或显式对齐首值；
  - RSI 首窗、ATR 的 SMA/Wilder、MACD 柱定义必须逐项说明。
- 性质/蜕变测试：
  - RSI/KDJ 值域；
  - 柱 ≡ 2×(DIF−DEA)；
  - 价格整体乘 k 的尺度行为；
  - 量比与成交量单位无关；
  - 前缀延长稳定性；
  - 零成交量、停牌、重复 bar 的显式行为。
- PIT 回放：至少 2 个真实推送时点，用当时可得 bar 重算。
- 暴露面 SQL：按 `decision_id` / `plan_id` 关联，不靠 code+date 猜。
- Golden 回归：验证完成后单列审批，不在本轮改生产代码。

### 10.5 独立裁判

可以用：

- 独立代码谱系的参考实现；
- 交易所官方收盘价、`pct_chg`、涨停价；
- 第三方客户端同股同日同参数值；
- 数学不变量和手算小案例；
- 生产推送审计里的实际发出值；
- 固定 golden 回归测试；
- 另一个人/另一套实现按同一输入复算。

不能用：

- 文档声称、参数表、`BatchEvidence`/sha256（只证明来源和完整性，
  不证明数值正确）、自己写的同一个测试。

### 10.6 执行门

**Gate 0：部署同一性**

- 记录 repo HEAD、binary hash、BuildIdentity/activation、`launchctl` program。
- 当前不一致；先选：
  - A. 验证线上 binary（解释真实推送）；
  - B. 构建当前源码到 staging（覆盖最新代码）；
  - C. 等部署后再验。
- 未钉死前不进入数值验证。

**Gate 1：依赖图**

- 表列：`指标 / 消费方 / 展示或决策 / 数据时点 / 验证深度`。
- 决策级全量深验；展示级共享边界样本 + golden 抽查。

**Gate 2：参考差分**

- 输入对齐：复权、混源、排序、停牌、warmup。
- 决策级：全部窗口逐值比对。
- 展示级：共享边界样本比对。
- 产出：差异表，分类为输入/算法/展示/决策。

**Gate 3：PIT 回放**

- 取至少 2 个真实推送时点。
- 从 `push_log` / durable 取实际发出值。
- 用当时可得 bar 重算。
- 检查未来函数、部署偏斜、窗口取错、数据源切换。

**Gate 4：决策影响与暴露面**

- 将差异传入止损价、交叉日、20 日新高、涨停标记。
- 超过决策容差 → finding。
- SQL 统计受影响票数/卡数/推送时点。
- 每条 finding 标明：错值/错标签/错框架 + 修复归属 + 决策影响。

**Gate 5：Golden 守卫**

- 只对已验证的决策级指标和代表性展示指标钉 golden。
- 固定输入、期望值、播种/窗口说明。
- 故意改播种/窗口必须失败。

### 10.7 当前边界

- `HistoricalBars` 的 Unadjusted 是 2026-11-04 上游回函口径，尚未 live 复核。
- `stock_daily` 当前到 `2026-11-30`；12-01 的当日 bar 尚未入库。
- 运行根 binary 与源码不同一；验证结论不能同时代表两者。
- 系统 Python 缺 `numpy/pandas/talib/pandas_ta`，需要 scratch venv。
- 本方案不改生产代码和数据；golden test 是否落地单列审批。

### 10.8 停止条件

- Gate 0 同一性钉死；
- Gate 1 依赖图完整；
- 决策级指标全部通过参考差分与 PIT 回放；
- 无超过决策容差的未解释差异；
- 展示级指标无系统性错值/错标签。

达到以上即停止，不再扩大指标范围。

### 10.9 落地需要改的代码（验证阶段）

结论：**指标真值验证本身不需要改生产代码。**

现有只读入口：

- `src/bin/ticket_card.rs` 支持 `--json`；
- 输出的 `Card` 已包含 `TechView`（`macd_dif/dea/hist`、`kdj`、`skdj`、`rsi`、`ma20`、`atr14`、`limit_up`）
  和 `VolumePriceView`（`as_of`、`ratio_5d`、`amplitude_pct`、`tags`）；
- `stock_daily` 可只读提取原始 bar。

新增工具：

| 文件 | 用途 |
|---|---|
| `scripts/indicator_truth_validate.py`（新增） | 取指定代码/日期窗口，生成参考值，和 `ticket_card --json` 对比，输出输入/算法/展示/决策分类差异 |
| `scripts/indicator_pit_replay.py`（新增） | 按推送时点取当时可得 bar，重算后与 `push_log` / durable 实际值 diff |
| `scripts/fixtures/indicator_golden_vectors.json`（新增） | 固定输入和期望值，覆盖除权、停牌、20–24 根次新、零量、ST、20cm、北交所 |

测试代码（仅测试，不改变生产行为）：

| 文件 | 改动 |
|---|---|
| `src/indicators/macd.rs`、`kdj.rs`、`skdj.rs`、`rsi.rs` | 增加 golden 单测和首窗/播种断言 |
| `src/monitor/ticket_card.rs` | 增加 `compute_tech` / `compute_volume_price` 的固定 bar 断言 |
| `src/pipeline/position_tracker.rs`、`src/trading/paper_sell.rs` | 增加 ATR / 卖出规则回归 |
| `src/monitor/ticket_regime.rs` | 增加涨停分档和 ST 缺口测试 |

可选诊断入口：

- `src/bin/ticket_card.rs` 增加 `--code` 任意代码模式；
- 现在 `--codes` 只过滤活跃 ticket，历史边界样本不一定是活跃 ticket；
- 这是只读诊断，不改变 monitor 行为。

验证阶段明确不改：

- 不改 `src/indicators/*` 的生产计算逻辑；
- 不改 `stock_daily` 写入；
- 不改推送模板；
- 不改生产配置；
- 不把验证脚本接进 monitor 主循环。

## 11. 实际推送口径审计（2026-12-04 起）

只审计实际投递正文，不用源码推断替代线上结果。

脚本：

```bash
python3 scripts/audit_push_tech_caliber.py --date YYYY-MM-DD
python3 scripts/audit_push_tech_caliber.py --date YYYY-MM-DD --json
python3 scripts/audit_push_tech_caliber.py --date YYYY-MM-DD --fail-on-violation
python3 scripts/audit_push_tech_caliber.py --date YYYY-MM-DD --check-daily --json
```

- 读取运行根 `data/push_log/<date>/*_audit_pending.json` 的 `rendered_content`，以及同目录原始 `*.md` 正文。
- 六类范围：`PreopenNewsHot`、竞价（`AuctionVolume` 和 `AuctionReference`）、`HoldingPlan`、`TomorrowWatch`、`EntryTrigger`、`AnomalyAlert`；raw markdown 通过标题识别 `竞价参考价`、`明日观察池`、`突破确认`、`定向监控`。
- 同一行出现不同数值的两个“触发位”计为冲突。禁用技术字段包括 `MACD`、`KDJ`、`SKDJ`、`RSI`、`MA5/MA10/MA20`、`ATR14`、`5日量比`、`技术参考`。
- `--fail-on-violation` 发现越界返回 exit 1，可接 CI 或盘后巡检；脚本不修改任何数据，也不接入 monitor 主循环。
- `--check-daily` 按日志目录日期和项目交易日历检查每条量价说明。盘前和盘中以上一交易日为上限，明日观察池允许当日收盘。日期越界、缺日期或未复权标记、出现禁用字段、整日没有量价样本都返回 1。日历不覆盖审计业务日时返回 2。
- 早于上述日期的日线逐行告警，重复的“量价”按消息告警。加 `--fail-on-warning` 可让告警也返回 1。该检查只核对文案和日历，无法判断缺行情的原因，也无法证明外部通道送达。

基线：

- 2026-12-03（严格版上线前）：脚本检出 6 条 `HoldingPlan` 含 `MA20/ATR14`，证明检测器能抓到真实越界。
- 2026-12-04（严格版上线后）：195 条记录、101 条主推送、0 条数值越界；持仓建议已无 `技术退出参考` 行，R-07 `TomorrowWatch` 也为纯量价。另有 1 条边界警告：09:25 竞价参考价里的 `趋势型走 ma 回踩`，不是数值型指标，但严格按“只展示量价描述”仍有文案边界。
- 该脚本只证明“正文没有数值型技术指标”，不证明量价/指标本身数值正确；数值真值仍按 §10 单独验证。
