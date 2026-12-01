# 推送里的技术指标口径

适用：盘前热点、09:25 竞价参考、持仓摘要、R-07 明日观察池、盘中触发确认、盘中异动告警。
**2026-12-01 起这些主推送只展示量价描述**（如 `量价 放量上涨`、`量价 放量滞涨`）；
MACD/KDJ/SKDJ/RSI/5日量比等分析数值不再进入主推送正文，保留在技术卡/分析层。
主推送描述同样**不参与触发，不是买入/卖出信号**。

F2-A 口径（2026-12-01）：R-07 明日观察池、盘中触发确认、盘中异动告警也一并只展示量价描述；全量 MACD/KDJ/SKDJ/RSI/5日量比只保留在技术卡/分析层。

## 1. 数据口径

- 取该股票**最后一根日线**，不是当日盘中量比。
- 该日线当前来自 `HistoricalBars`；按 2026-11-04 上游回函（`grpc_handoffs/2026-11-04-deep-report-data-gaps-windows-response.md:26/:171`），`HistoricalBars` 实测为 **Unadjusted（未复权）**，不是前复权；跨除权日的 MA/ATR/MACD/RSI 等会失真。涨停判定用交易所口径 `pct_chg`，不受影响。
- `5日量比 = 最后一根成交量 / 前 5 个交易日平均成交量`（不含最后一根）。
- 阈值常量在 `src/monitor/ticket_card.rs:588-593`：
  - 放量：`ratio >= 1.8`
  - 缩量：`ratio <= 0.8`
  - 放量滞涨的“价格没动”：`|涨跌幅| <= 1%`
  - 放量滞涨的“有振幅”：`振幅 >= 3%`

## 2. 分析层字段（主推送不展示）

主推送正文只保留 `量价 <描述>`；下面这些字段只留在技术卡/分析层，便于追溯，
不进入盘前热点、09:25、R-07、触发确认和异动告警的主推送正文。

| 字段 | 参数/口径 | 含义 | 参与触发？ |
|---|---|---|---|
| 竞价量比 | 竞价首段量比；09:25 前可能只有首段，缺失为 N/A | 只作参考列 | 否 |
| MACD | EMA6 − EMA13；DEA=EMA5；柱=`2×(DIF−DEA)`；金叉/死叉检测最近 3 根 | `金叉/死叉/无交叉 + 柱值` | 否 |
| KDJ | RSV 9；K/D 平滑 3；J=`3K−2D` | `K/D/J` 三个数 | 否 |
| SKDJ | RSV 40；K/D EMA 5；J=`3K−2D`；少于 40 根日线不输出 | `K/D/J` 三个数 | 否 |
| RSI | 6/12/24 周期 | `RSI6/RSI12/RSI24` 三个数 | 否 |
| 形态 / 量价 | 最后一根日线的量价标签，见下表 | 如 `放量上涨`、`缩量涨停` | 否 |
| 5日量比 | 最后一根日线量 / 前 5 个交易日均量 | 量能倍数 | 否 |
| MA20 | 20 日均线；仅持仓技术退出参考 | 现价在上方/下方 | 否 |
| ATR14 | 14 日真实波幅；仅持仓技术退出参考 | `ATR14` 与 `1.5×ATR` | 否 |
| 振幅 | `(high−low)/前收×100`；仅 ticket card 渲染 | 日振幅 | 否 |

补充：

- `MACD 金叉/死叉` 是最近 3 根日线内的交叉，不是“今天刚交叉”的保证。
- `KDJ/RSI/SKDJ` 只给原始数值，推送没有定义超买/超卖阈值，也没有用它们做触发。
- `MA20/ATR14` 只在持仓技术退出参考里出现，不在盘前热点/09:25 的日线摘要里。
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

ST 票的 5% 涨停当前没有被可靠识别：`ticket_regime.rs` 只有 29.5/19.5/9.85 三档，注释也写明“ST 板没有可靠名称源”。因此 ST 票的“昨日涨停（不追高）”和缩量/放量涨停标签可能失效；这不是标签定义错误，是数据缺口。

## 4. 容易误读的点

- `放量上涨` 只表示“昨天涨 + 昨天成交量至少是前 5 日均量的 1.8 倍”，
  不表示突破、不表示主力流入、不表示今天还能涨。
- `5日量比` 不是竞价量比；09:25 文案里的
  `竞价量比 0.00（未参与触发）` 是另一项，且当前不参与触发。
- 还有一对容易混的“量比”：
  - `stock_daily.volume_ratio` 是“当日量 / 含当日的近 5 日均量”
  - `ticket_card` 的 `5日量比` 是“当日量 / 不含当日的近 5 日均量”
  - 展示层已把前者标成 `量比(含当日)`；两者不能直接相等比较。
- ST 票 5% 涨停未可靠识别，`昨日涨停（不追高）` 和涨停标签对 ST 可能失效。
- 量价背离（新高缩量）是按最近 3 日均量对比此前 10 日均量判断；它可能与 `放量上涨` 同时存在，因为当日量高、但 3 日均量仍低。看到两者并存时，以“近 3 日缩量”解释背离，不要误读成互相矛盾。
- `ATR14` 是 `SMA(TR,14)`，不是 Wilder/RMA；ticket card 给 1×/2× 参考位，持仓摘要给 1.5× 参考位。
- 标签来自日线，盘前看到的是**前一交易日**的量价，不是今天早盘实时量。
- 代码注释明确写“阈值是定性观察口径，不是买卖信号；后续要用触发后收益校准”
  （`ticket_card.rs:596`）。
- 因此不能用“放量上涨”单独解释买入推送；真正的 paper 买入还需要
  `PaperRiskContext`、触发、成交和 `PaperBuy` 投递。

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
- 持仓 MA20/ATR14：`src/monitor/ticket_card.rs` 的 `holding_tech_note`
- 振幅：`src/monitor/ticket_card.rs` 的 `Card::render`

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
- 量价标签、MACD/KDJ/RSI 等只解释“昨天发生了什么”，不能单独解释买入推送。
- 不能用当天收盘成交量回填当天入场，否则是未来函数；日线量比只能作为入场前已知的背景。
- 指标窗口是最近 120 根日线；EMA 以窗口首值播种，数值与全历史客户端可能有微差。
- RSI24 需要至少 25 根；20–24 根时 `compute_tech` 不输出 RSI，并记录 `rsi24_bars<25`。
- ATR14 是 `SMA(TR,14)`；ticket card 用 1×/2×，持仓摘要用 1.5×。
- `stock_daily.volume_ratio` 含当日；`ticket_card` 的 5日量比不含当日，两者不是同一个数。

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
