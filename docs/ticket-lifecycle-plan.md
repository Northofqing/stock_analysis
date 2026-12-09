# 单票完整生命周期（ticket）实施方案

状态：进行中（2026-10-17 起草）
依据：operator 2026-10-17 给出的五条诉求 + 当日代码/数据实测
定位：这是**方案**，不是承诺。每阶段都写明"能验证什么"和"做不到什么"。

## 演化史

- 2026-10-17：起草，定 P1~P6 阶段与顺序原则。
- 2026-10-18：定位 P4 停供真因（schema v10 表缺失 + `{e}` 空渲染），探针法确立；观察池定向监控、竞价观测、淘汰规则上线。
- 2026-10-19：P1.1 调度上线；P3.1/P3.3、T+1 禁卖、P5 轮动信号与选票入口、P6 二层归因（CLI）完成；HoldingPlan 恢复投递。
- 2026-10-20：观察池选股表现存档（perf_log 16:05）上线——**本文件此前漏记，2026-10-22 补**。
- 2026-10-21：选票入口扩到 4 个（+P01 +持仓）；板块选票优先级（涨停>龙头>涨幅）；P1.4 P01 自动开票（推荐价=昨收）；P2 可买价完成；下游 stage 查询同步修（buy_zone_dispatch.rs:304 / ticket_eviction.rs:98）。
- 2026-10-22：P-02 stage 按时间切换（c7102301c）；`no_last_traded_price` 隔离重试（e014bb75f，未经过真实流量）；第一轮全面评审（见「调整记录」）。
- 2026-10-23：批 0 入库（eddb6d49e）；批 1 分型体系全部落地 + 批 2 七项接线 + 批 4.1/4.2 口径修正（621ea15cf，见「1.7 实施记录」）。
- 2026-10-24：批 2 补 2.5 概念扩展、2.6 龙虎榜归档接线；批 5 两项探源出结论（5.1 商品源可用、5.2 提案零成交）；2.4 探针证明降级不成立。
- 2026-10-24（下午）：日线改走**通达信盘后文件**（`tdx_day_import`），6,187,698 行进库、覆盖 5,229 只、2021-08 起（0.11）；桥内补齐 Tencent 7 字段并重启（见 0.12）。
- 2026-10-26：华瓷股份(001216)案例触发“机制归因不等于判断正确”评审；新增第十一节专家级证据与验证方案（P0 高位门/streak 口径、原始证据包、独立复核、预先登记结果）。
- 2026-11-25：三视角审计复核后的决策落盘（D1–D12 + 虚拟全仓 D+C + 3 天止血/周六 schema），见文末「2026-11-25 审计后决策与虚拟全仓影子」。
- 2026-11-26：R:R 回测（478 决策 × 3 入场 × 5 退出）→ 固定目标/纯持有全负，trail 3% 有 4 个正桶；D5 分轨改判为“退出 + 选股收窄”方案，见文末「2026-11-26 R:R 回测与可行方案」。
- 2026-11-29：按第一性原理重审“证据→决策→订单→成交→持仓→盈亏→归因”闭环；同日完成 Q1–Q11：real 对账、paper-first、context_json、最小 order、不建 position_lot；Q7 20 笔校准作为 D1 例外；Q8 主终点改 lot 净 P&L；Q9 冻结以候选策略为前提；Q10 Kill criteria 写死数字；Q11 合并为单一最终版，旧三版降为附录。只改文档，不改生产行为。
- 2026-12-06：Phase 1 实施更正——`paper_trades` 属于 PaperLedgerV1 冻结源目录，不能加 `decision_id` 列（会让 `paper_snapshot_activation` 的源目录精确校验失败）。回链改为独立 `paper_trade_decision(plan_id, decision_id)` 侧表；生产已 repair，源目录与迁移前 27/27 对象一致。详见 `docs/research/ticket-go-live-20261204.md`。
- 2026-12-07：Phase 2 数据层推进——`decision_outcome` 增加 `observed_fill_price`/`modeled_slippage`/`cost_model_version`；新增 `record_paper_exit`（exit_leg=2、幂等、校验未成交原因）。生产 DDL 等收盘后执行；`paper_sell` 的 lot→decision 身份未补，卖出调用方仍不写真实 exit leg（不按 code+日期猜）。
  16:42 生产 r6 部署（sha256 `1047560e…`，PID 19122）；`decision_outcome` 23 列、2 行买入腿已回填 observed fill/version；`paper_trade_decision`/`paper_trades` JOIN 2/2。今日 45 条旧 binary 决策仍 qty=NULL/schema=1，新 writer 未验证。
  12-08 16:25 生产 r7 部署（sha256 `da486d67…`，PID 6920）：卖出腿调用方 `persist_sell_exit_outcome` 已接；`paper_sell` 22/22 测试通过。真实 effective lot→decision 的 exit 仍等第一笔 paper 卖出验收。

## 调整记录

### 2026-10-22 第一轮全面评审（代码 + 数据对账）

对账方法：`scripts/phase_acceptance.py` + 生产库直查 + 日志字节锚点 + 回测。

**A. 状态修正（文档与实际不符）**

| 项 | 原文 | 实际 | 处理 |
|---|---|---|---|
| P6 归因 benchmark | 已完成 | CLI-only，main.rs 零调度，表停 10-16 缺 3 个交易日 | 降级为未达标，待接调度 |
| 关联公司 | 未做 | 15:52 作业每日在跑（花 DeepSeek 费用），产出 object_code 153/153 全 NULL 不可用 | 改为「产出不可用」 |
| ticket_priority | 未提 | 15:44 每日计算但只落日志，无表无推送无消费者 | 记入缺陷清单 |
| perf_log | 未提 | 16:05 每日 D+1/D+3/D+5 存档，是唯一在跑的选股效果跟踪 | 补记（演化史） |

**B. 缺陷立案（待修，按优先级）**

1. 同 code 多活跃票无防护：002696/002724/603278 各 2 张活跃；find_active_ticket 只取最新 → 旧票逃逸淘汰规则成孤儿；明日计划查询不按 code 去重。
2. entry_proposed 价位一次性：propose 只扫 observing（ticket_entry_proposal.rs:96），32 张票价位冻结在 10-21；归因锚定价口径未定。
3. 提案与淘汰规则矛盾：603096 同日收到买入提案（18.71-19.08）与淘汰（-22.6%）。
4. position 事件幂等缺失：603915「新建仓 500 股」重复写 6 次。
5. 明日计划绕过投递库直推：无 L5 门禁、无审计归档、P1.2 永远记不到它。
6. P3.3 行情断时空转刷 WARN（88 次）无升级出口；P3.1 新闻事件 0 条，该路径从未被真实数据验证。
7. 板块资金流信号链断裂（分三段，实证）：
   ① 盘中推送链一直活——2026-10-20 11:27 Delivered「机器人概念 主力+65.95 亿」；
   ② 盘后 f62 落库 2026-10-21 才通（10-16/19/20 只有 f3 涨幅榜，f62 零行；
   10-21 起 f62 有真实数据，当日 top=电子 +58.35 亿）；
   ③ 消费端零接线——观察池选股只用 f3 涨幅排名，f62 资金流 top 板块不进任何选股/复盘/thesis。
   后果实证：10-20 资金流第 1 名的机器人概念因涨幅排名第 11 差一名未进选股，两信号无交叉。
   历史回填说明：10-21 之前的资金流只能从投递归档 rendered_content 解码补，f62 表补不了。
8. **全市场日线自 10-17 起断更（正在发生）。** stock_daily 每日行数：10-16 = 1248 只，
   10-19 = 54、10-20 = 53、10-21 = 47——只剩观察池/持仓/涨停池碰过的票。
   连锁后果：① 板块轮动选票的「上一完整交易日」判定退化为 `HAVING COUNT(*)>=50`
   （ticket_watch_pool.rs:228），54 行技术过线但候选面塌缩——10-21 实锤 boards=30
   候选只有 7 只（30 板块×3 只应约 90）；② attribution_benchmark 的市场基准
   （需样本≥50）从此不可信；③ perf_log 的胜率没有同日基准可对照，超额算不出；
   ④ 新进池票若日线未刷新，P2 提案 no_data 跳过。修复：补 daily_bars_build 全市场
   10-17 至今，并把全市场日线纳入调度或加覆盖度告警。
9. **P1.1 观察池判重用进程内 static（WATCH_POOL_LAST），重启即重放。** 10-21 同一晚跑了
   3 轮，catalyst 事件 24 条 = P01 3 条 + 轮动 7 只×3 轮——同一批票的「首次入池」事件
   重复写 3 遍。明日计划在 10-20 已因同款教训改用文件 marker，P1.1 没跟着改。
10. **涨停阈值 9.85 不分板。** 20cm 板（300/301/688）涨 9.85~19.5% 不是涨停，但被
    pct_chg>=9.85 计为涨停：实测 151 个样本 / 93 只票（占 20cm 板全部 >=9.85 样本的
    58%）。同一阈值同时用于：分型规则（近 5 日有涨停）、P1.1 涨停优先选票、两块回测。
    主板（002/600/603/000/605/001/601）无此问题（>=19.5% 为 0）。
11. **perf_log 基准口径不统一。** 16:05 存档统一用 open_date 收盘作基准
    （watch_pool_perf.rs:11）——对 15:40 开票的观察池票合理（次日才能买），
    但 P01 票 09:00 开票、当日可买，D+1 指标系统性地晚算一天。
12. **D3 预算层只有总量没有集中度。** 30%/周 限总额，不限同板块集中度——轮动入口的票
    天然同板块扎堆（10-19/20 批次 34 只全是板块来源），同时触发时预算会全部压进一个板块。

**C. 运营决策（operator 拍板）**

| 编号 | 决策 | 结果 |
|---|---|---|
| D1 | 情绪型票允许突破买，超买门对情绪型豁免 | 通过 |
| D2 | 持股周期不定全局值，按票的趋势分型（每日重算，型变参数变） | 通过 |
| D3 | 组合预算 = 单周新增仓位上限 + 优先级排序花钱，只标注不拦截 | 通过，30% |
| Q2 | 情绪票入场价 | 竞价价 + 盘中突破确认，两者都给 |

**D. 数据否决（回测推翻原提议）**

原拟「竞价低开 >2% 放弃」→ 全库 1977 个涨停次日样本回测否决：
低开 >2% 子集是唯一正期望分组（开盘买→收盘 +1.16%、胜率 47.7%、n=304）；
高开 >6% 才是死亡区（-1.97%、胜率 28.4%、n=338）。
**改为：不设低开放弃线；高开帽 >6% 不给买价。**

**E. 回测证实**

- 回踩模型对情绪票不适用：涨停次日盘中触及 ma10(±1%) 仅 15.4%（221/1436）。
- 10-21 实发 33 个提案中 18 个（55%）按新分型是情绪型——发的是统计上不会成交的价。
- 竞价/开盘买情绪票裸基线为负期望（均值 -0.36%，n=1977；连板 -0.40%/首板 -0.35%）：
  D1 解决「价能成交」，不保证「成交能赚」，正期望要靠高开帽 + 板块热度过滤的子集规则，
  该规则上线前无数据支持，先观察记录两周。
- 边界：样本来自 stock_daily（约 1200+ 只），生存者偏差未排除；竞价维度用开盘价近似，
  历史竞价数据从未落库。

**F. 拓展立项**

见 8.5：拓 1.1 / 1.3 / 2.1 / 2.3 / 3.1 / 4.1 / 5.1 / 5.2 / 6 可直接排期；
拓 2.2 / 3.2 需先探源或定口径。实施批次：批 0 修复 B.1/B.5 → 批 1 分型体系（Q2 已拍）
→ 批 2 纯接线拓展 → 批 3 预算层（Q3 已拍）→ 批 4 探源。可复用资产盘点见 8.6。

## 一、目标（operator 原话拆解）

1. 以周为周期（按板块轮动而非固定周），周末/周初用新闻催化 + 上周板块轮动迹象，
   在周一开盘与集合竞价找出热点板块最热的票，给出**可买入价格**；T+1 当天不考虑卖出。
2. 盘中密切关注该票：新闻、盘中数据、公司公告，以及**直接/间接关联公司**。
3. 次日集合竞价 + 盘中，判断**持有 / 加仓 / 做 T**，且每个动作要有**明确价格**。
4. 同时关注板块轮动，准备下一个板块的股票。
5. 无论盈利亏损都要有**复盘归因**：为什么赚、如何继续；为什么亏、如何避免。

## 二、现状（2026-10-17 实测，不含推测）

已完成（地基）：

- `ticket_lifecycle` / `ticket_event` 两张表 + `(code, open_date)` 唯一索引。
- `stage` 为 TEXT 无 CHECK 约束（枚举可演进）。
- 手工工具：`bin ticket_open` / `bin ticket_show`。
- 观察池生成器：`monitor/ticket_watch_pool.rs`（新闻催化路），`bin watch_pool_build --dry-run`。
- op 67 解析层：`data_gateway/provider_observed_trading_facts.rs`（8 单测）+ 请求构造
  `build_external_native_query_request::QualifiedTradingFacts`。

未接（缺口，按实测）：

- **monitor 零 ticket 调度**：`grep ticket src/bin/monitor/main.rs` = 0 处。
- **推送 → ticket_event 零接线**：`append_event` 只有观察池生成器与手工 CLI 调用。
- **生产库 0 行**：ticket_lifecycle 0 / ticket_event 0。
- **无"可买价"**：`PoolCandidate` 只有 code / note，没有价格字段。
- **板块轮动路未接**：`save_board_rotations` 零生产调用，`board_rotation_daily` 停在 2026-07-16。
- **关联公司未做**（直接/间接都没有）。
- **HoldingPlan 停供**（2026-09-23 起 owner 读取拒绝）。
- **逐票归因未做**：`advice_outcome_tracking` 只接 T0Advice 一种 push_kind。

## 三、阶段设计

### P1 让票真的被跟踪（一切的前置）

P1.1 monitor 每日调度观察池 — **已完成（2026-10-19 上线，10-21/10-22 两轮加固）**

- 位置：`src/bin/monitor/main.rs::market_loop`，按 `static X_LAST: Mutex<Option<NaiveDate>>` 模式。
- 时机：交易日 15:40 之后（盘后，新闻评估已产出），每日一次。
- 动作：`ticket_watch_pool::build_watch_pool(db, date, lookback=5, dry_run=false)`。
- **四个选票入口（2026-10-21 扩到 4 个）**：

  | 入口 | source | 数据来源 | 状态 |
  |---|---|---|---|
  | 新闻催化 | `news_catalyst` | `news_ai_assessment` | **断供**（停 10-14，见已知约束 6.2） |
  | 板块轮动 | `board_rotation` | 当日板块榜 top10 的成分股 | 已通 |
  | P01 盘前热点 | `p01_preopen` | `LimitPools`（前一交易日涨停池） | 已通 |
  | 实际持仓 | `holding` | `stock_position` | 已通 |

- **板块轮动的选票优先级（2026-10-21 改，`8b41528ae` + `7e1f13b3f`）**：

  ```
  今日涨停 > 板块龙头 > 日线涨停 > 涨幅降序 > 涨幅缺失（BR-222 不补 0）
  ```

  - `LIMIT_UP_PCT = 9.85`，用 `pct_chg` 判涨停，**不依赖 `stock_daily.is_limit_up`**
    （该列在 `kline.rs:650` / `repository.rs:92,254` 硬编码 false，不可信）。
  - 板块龙头取实时 `BoardFlows.leader_code`，不落库（避免触发 BR-159 验链）。
  - **板块成分股必须用东财 BK 码**：`board_ranking_daily`（东财 `BK1512 生猪养殖`）与
    `board_member`（TDX `tdx:industry:融资融券`）**名字和代码交集都是 0**，语义也不同
    （行业细分 vs 风格题材）。所以 `BoardConstituents` 按 BK 码走 ExternalV1 通道。
- 验证：日志 `[观察池] boards=N board_candidates=M board_added=K total=T opened=O appended=A`。
  **`opened=0` 不等于失败** —— 选中的票已在库里时会走 `appended` 补事件路径。
  判"有没有产出"看 `board_candidates > 0`。
- 做不到：输入源断供时（`news_ai_assessment` 无新增）只会开存量票，日志必须如实报 0。

P1.2 推送 → ticket_event 自动记账（best-effort）

- 位置：T0Advice / HoldingPlan / CloseCall 推送成功后（durable delivery 已确认 Delivered）。
- 动作：`append_event(ticket_id, event_at, event_kind, push_kind, occurrence_identity, summary)`。
- 约束：**best-effort**——写失败只 `log::warn`，绝不影响推送；票不存在则跳过（不自动开票）。
- 验证：推一条 T0Advice 后，对应 ticket 的事件时间轴多一行。
- 做不到：只覆盖"有 ticket 的票"；没有 ticket 的推送不回溯补建。

P1.3 op 67 价格带每日落库

- 原因：对端明确"价格带只在观测快照日有值"，错过当天就永久丢失（不能用时再查）。
- 动作：每交易日盘后查一次 `QualifiedTradingFacts`（include=lifecycle+price_band），
  落 `stock_daily` 或独立表（字段：code / date / limit_up / limit_down / price_band_source / evidence）。
- 验证：表中每个交易日的行数 = 当日查询成功的票数；`price_band_source` 非空。
- 做不到：非快照日返回 null（按 BR-222 保持 NULL，不补值）。
- **前置**：op 67 当前只有请求构造，没有业务调用点；本项即第一个调用点。

### P1.4 P01 推送 → 自动开票（第三个开票入口，2026-10-21 新增）

- 原因：P01「盘前热点」每天 09:00 推 3 只昨日涨停股，但 P1.2 的记账范围只有
  `T0Advice / HoldingPlan / CloseCall`，且明确「票不存在则跳过（不自动开票）」。
  结果是推完就断——不进观察池、不留推荐价、无法算 D+1/D+3，也无法验证选股是否有效。
  实测 10-21 推的 002696/002724 当日续板，但库里没有任何记录能追溯这次推荐。
- 动作：`run_p01_once_with_ports` 在 `P01RunOutcome::Delivered` 之后调用
  `record_p01_tickets`，对每只入选票 `open_ticket(stage='observing', source='p01_preopen')`
  + `append_event(kind='catalyst', push_kind='PreopenNewsHot')`。
- 记账字段：`P01BoundHead` 新增 `recommend_price / streak / sealed_amount / turnover / break_count`，
  在 `bind_p01_sources` 里按 code 从 `LimitPools` 的 `LimitPoolEntry` 取。
  **这些字段不进 `canonical_source_bytes`**，所以不影响 source binding hash 和 decision identity。
- 推荐价口径：**前一交易日收盘价**。P01 在 09:00 推送，集合竞价尚未结束，拿不到当日实时价，
  涨停池的 `price` 是唯一可锚定的价格。note 里写明「推荐价」来源，避免被当成当日成交价。
- 约束：
  - best-effort：取连接/写库失败只 `log::warn`，绝不回滚已完成的推送
  - `open_ticket` 是 `INSERT OR IGNORE` + `(code, open_date)` 唯一索引，同票同日重复推送不产生第二张票
  - 票已有活跃 ticket 时（如 003029 由板块轮动先开），只补事件，不新开
- 验证：日志出现 `[P-01][bookkeeping] opened ticket#N <code> <name> price=Some(..)`；
  `SELECT COUNT(*) FROM ticket_lifecycle WHERE source='p01_preopen'` 增长。
- 做不到：**历史回填拿不到推荐价**——`delivery_decisions.envelope` 里只有
  `ordered_limit_pool_record_hashes`，没有价格字段。回填脚本
  (`backfill_p01_tickets.py`) 只能写 NULL，按 BR-222 不补推导值。
  另：2026-08 ~ 2026-10-09 的 15 个业务日推送正文格式不同，解析不出股票代码，未回填。

### P2 可买价（观察池 → 入场参考）— **已完成（2026-10-21，`32628135f`）**

- 实现：`src/monitor/ticket_entry_proposal.rs::propose_for_observing`
  **复用 `buy_zone::compute`**，不另写价位算法。
- 输出：**参考区间 + 触发条件**，不是单一价格。实测产出例：
  `22.82-23.28｜回踩 ma10 23.05 附近可买；确认条件：量比>1.2｜放弃 19.34`
- 分型给区间（按 `buy_zone` 的均线判型）：
  - **多头**：`entry = ma10 ±1%`，放弃价 `max(ma20, 20日低) × 0.99`
  - **空头 / 纠缠**：上沿 `min(close×1.01, ma5)`，下沿不低于 20 日低
  - **已在 20 日低附近**：只报放弃价，不报买入区间
- 跳过规则（不推进，写日志说明原因，**不编区间**）：
  - 连板 / 近 5 日涨幅过大 / 偏离 ma5 超买 → `skipped_overheat`
  - 数据不足（无 `stock_daily`）→ `skipped_no_data`（BR-222）
  - 已在支撑位 → `skipped_at_support`
  - 同日同票已有 `entry_proposed` → `skipped_duplicate`
- 写入：`ticket_event(kind=entry_proposed)` + `ticket_lifecycle.stage='observing' → 'entry_proposed'`。
- **下游必须同步改 stage 查询**（2026-10-21 修）：
  `buy_zone_dispatch.rs:304` 与 `ticket_eviction.rs:98` 由 `stage = 'observing'`
  改为 `stage IN ('observing','entry_proposed')`，否则票推进后从明日计划消失、且永不淘汰。
- 验证：日志 `[入场参考] scanned=N proposed=P overheated=O at_support=S no_data=D duplicate=U errors=E`；
  `SELECT COUNT(*) FROM ticket_event WHERE event_kind='entry_proposed'` 增长。
- 实测（2026-10-22 10:24 验收）：`entry_proposed` 事件 33 个、状态 32 个，`observing` 从 40 降到 10。
- 做不到：不预测涨停；无 `stock_daily` 覆盖的票不给区间（只标注"数据不足"）。
  P01 回填那批（603096/603533/605058/002343/600825/000530/002696/002724）就是这一类，
  它们的 `observing` 会一直停着，直到补齐日线。

### P3 定向监控（观察池的票）

- **P3.1 新闻/公告按 ticket 的 code 过滤 — 已完成（2026-10-19）**
  - 盘后回溯（`main.rs::post_close_news_review`）：标的从「只持仓」扩到
    「持仓 ∪ `ticket_lifecycle` 活跃票」。以前观察池的票根本没有新闻数据，
    优先级打分里的「新闻催化」维永远 0 分。
  - 盘中扫描（`watch_pool_monitor::scan`）：新增第三条规则——查 `news_items`
    最近 10 分钟、未被 `news_dedup` 标记的新闻，命中就报「新闻：{标题}」。
  - 去重：通知后写 `news_dedup` key=`watch_news:{id}`，30 秒一轮不会重复。
  - 边界：新闻票必须在行情批次里才报（拿不到价格就没有意义）。
- **P3.3 盘中同板块关联票异动 — 已完成（2026-10-19）**
  - `watch_pool_monitor::scan` 第四条规则：观察池的票属于哪些板块（`board_member`），
    这些板块里今天涨幅 >= 5% 的其他票就报，文案「同板块「风电」000099 XX +6.2%」。
  - 每个板块只保留涨幅最高的一只，挂在主票的 `reason` 里，不单独成条。
  - 阈值 5% 而非 3%：板块内每天一堆 3% 的票，报出来是噪音。
  - 单轮最多查 200 只关联票行情（`PEER_QUERY_LIMIT`），保护行情接口。
- **关联公司（直接/间接）仍然做不到，原因是数据不是代码**：
  `chain_relation_candidate` 77 条记录 `object_code` **全部为 NULL**，
  `object_name` 是「钢材」「原料药」「航空煤油」这类产业环节——`chain_ai` 的
  系统提示词明确要求写「具体的大宗商品或原材料」而不是公司（理由：只有具体到
  商品才能盯价格）。所以这一路盯的是**商品价格**，不是关联公司股价。
  要做「直接关联公司」得改提示词让它输出上市公司代码，或接股权/供应链数据源。
- **T+1 当日买入禁卖 — 已完成（2026-10-19）**
  - `position_change_detect::t1_locked_quantities`：当前快照 vs 上一份的
    `quantity` 增量 = 当日买入股数（系统拿不到券商「可用数量」字段，
    `UserPositionItemInput` 只有 quantity / cost_price）。
  - `holding_plan`：整仓都是当日买入时，浮盈 > 5% 不给减仓，降级 `Hold`，
    文案「浮盈 X% 但当日买入 N 股 T+1 锁定，今日不可卖」。
  - 读锁定量失败时 `warn` 并出声，不静默退化成「可以卖」。
  - 边界：两次快照之间买入的都算锁定；隔多日才导入一次会多锁一天（偏保守）。
  - 只挡 `Reduce`，不挡 `StopLossReview`（止损是核查提示，不是卖出指令）。
- 验证：某票当天新闻命中时，事件时间轴出现 `news_catalyst` / `announcement` 行；
  持仓票在买入当日浮盈 >5% 时，HoldingPlan 应输出「T+1 锁定」而不是减仓价。

### P4 次日动作 + 价格

- 路径 A（推荐）：修 HoldingPlan（真因已有观测，待盘中 tick）→ 复用其动作与价格。
- 路径 B（备选）：`ticket` 专属次日决策模块，复用 T0Advice 的价位计算，但**不新造一套风控**。
- 验证：次日 9:25-9:35 对观察池票输出 `hold/add/t0` + 价位；写入 ticket_event。
- 做不到：HoldingPlan 未修好前，"减仓/止损"类结论只有 T0Advice 一条腿。

#### 排查记录（2026-10-18）

**现象**：2026-09-23 09:46 之后，每日 5 只持仓票全部
`[I-04][T-03] code=xxx 原 owner 读取拒绝: holding_plan_owner_read_failed`，
HoldingPlan 决策不再写入。

**证据**：

```
delivery_decisions  HoldingPlan 按日：
  2026-09-21  290
  2026-09-22    5
  2026-09-23    5     ← 全部 Delivered，时间 09:46-09:47（北京时间）
  之后          0

state 分布：RejectedDurable 2859 / Delivered 161 / ManualResolvedRejected 6
```

错误消息只有前缀，`{e}` 渲染为空 —— 底层错误没有 Display 文本。

**已排除**（逐条实测）：

| 假设 | 证据 | 结论 |
|---|---|---|
| 表缺失 | `immutable_audit_outbox` / `delivery_disposition_payloads` / `task_transition_payloads` 都在 `durable_delivery.sqlite3`（19 张表） | ✗ |
| 多进程争用 shm | `lsof` 显示只有 monitor 打开该库（2 main + 3 shm fd） | ✗ |
| schema 版本不符 | `PRAGMA user_version=9`，代码用 `open_existing_monitor_schema9`；启动时 catalog 校验通过 | ✗ |
| `OccurrenceContext` 校验 | 该函数各分支错误都有具体消息（`ticket_not_equity` / `ticket_code_invalid`） | ✗ |
| 当日无决策导致失败 | `load_strict_owner` 无记录时返回 `Ok(None)` → `Missing`，走 fresh 分支，不报错 | ✗ |
| database_binding 缺失 | 只在 teardown 时为 `None`；进程正常运行是 `Some` | ✗ |

**待定**：真实错误在 `with_connection` 或 `capture_sql_binding` 内部，
但 Display 为空，无法从日志判断。

**已做**：把 5 处 `format!("...: {e}")` 改成 `{e:#}`（anyhow alternate 输出完整因果链），
位于 `src/bin/monitor/durable_delivery_runtime/holding_plan.rs:40,65,102,204,235`。

**验证时点**：周一 10:30 I-04 首次触发时，日志会带完整错误链。
拿到真实错误后按错误类型修（结构问题改 SQL/校验；状态问题改流程）。

### P5 板块轮动接力

- **P5 轮动信号 — 代码完成（2026-10-19），等数据**
  - `src/monitor/board_rotation_signal.rs` + CLI `board_rotation_build`
  - 表 `board_rotation_signal`（不动旧 `board_rotation_daily`，
    后者要求 `news_title` 非空，硬塞空串等于造假）
  - 三态：`mainline`（连续在 top10）/ `new`（今天新进 top10）/ `fading`（昨天在、今天掉出）
  - 判定用**名次**不用涨跌幅：涨幅可能因复权/口径差异不可比
  - 单日保护：`has_comparable_days` 检查，只有一个交易日时直接报错退出
  - **2026-10-16 实测**：报「之前没有第二个交易日的板块榜，无法判断轮动」✓
  - **数据缺口**：`board_ranking_daily` 目前只有 10-16 一天真实数据。
    2026-10-18 那 175 行是周日手工跑 CLI 写入的 10-16 副本（逐行相同），已删除。
- **P5 选票入口 — 已接通（2026-10-19）**
  - 桥接 `BoardConstituents` 新增 `board_code` 口径。此前 `fetch_board_constituents`
    只能调 `gateway.memberships(code)`，方向是「个股→板块」；provider 的
    `BoardConstituentRequest { board_code, limit }` 本来就支持按板块查成分，但
    `BoardDataGateway` 没有公开入口（`board_constituents_raw` 是 `pub(super)`，
    `board.rs::board_constituents` 要 `VerifiedBoardBinding`，而 binding 是空列表）。
    改法：`board_runtime::constituents_by_board()` 复用 `board_constituents_raw`
    + 与 `fetch_memberships` 同一套 evidence 校验（改校验返回的 `board_code` 一致），
    `delegate::fetch_board_constituents` 优先读 `board_code`，保留 `codes` 兼容路径。
    提交在 `.worktrees/tdx-local-provider-20260923` 的 `479e761d2`。
  - 新表 `board_member(board_code, board_name, kind, instrument_code)`，
    CLI `board_member_build --from-ranking --date <日> --top 10`。板块名先试
    `tdx:concept:<名>`，失败再试 `tdx:industry:<名>`（新浪概念榜与 TDX 分类不同）。
  - 观察池 `ticket_watch_pool::collect_board_rotation` 接第二路：当日板块榜 top10 →
    `board_member` 成分股 → 按**上一完整交易日**涨幅取每板块前 3（`BOARD_PER_BOARD=3`）。
    用上一交易日而非当日：`stock_daily` 当日只有活跃票样本（10-19 仅 9 只），
    拿它排序会把 1241 只里的强票挡在外面。
  - monitor 15:40 调度：先 `build_from_ranking(10, 10_000)` 再 `build_watch_pool`。
  - **2026-10-19 实测**：top10 板块里 5 个成功、5 个报「服务端内部错误」
    （海上丝路/海工装备/氢燃料/军工航天/抗癌）；成功的是国产软件 261、风电 400、
    仿制药 73、民营医院 78、草甘膦 17 只，共 829 行。观察池 16 候选
    （2 新闻 + 14 板块），开票 14 只 `source=board_rotation`。
  - **已知限制**：约一半新浪概念名在 TDX 板块里对不上（返回内部错误而非空），
    目前只能记 `failures` 跳过。板块覆盖不全 = 选票面偏窄。
  - 桥接重启后**首次监听要等约 140–260 秒**（`DatabaseManager::init` 跑 migrations），
    这段时间内所有数据调用报 `unavailable`。重启桥接要留足观察窗口，
    不要在这个窗口里判定启动失败。
- 每日产出"下一个板块"的候选，进观察池（source=board_rotation）—— 已接。
- 验证：`board_rotation_build --date <日>` 输出「主线/接力/退潮」各几个板块；
  `watch_pool_build --date <日> --dry-run` 能看到 `[board_rotation]` 行。
- 做不到：板块轮动的"早期信号"本质滞后；只能做提示，不能当买入依据。

### P6 逐票复盘归因

- **P6 二层归因 — 已完成（2026-10-19）**：`src/monitor/attribution_benchmark.rs`
  + CLI `attribution_benchmark_build`，落表 `attribution_benchmark_daily`。
  - `stock_pct`    `stock_daily.pct_chg`
  - `market_pct`   当日全市场等权平均，**样本 >= 50 才采纳**，否则 NULL（BR-222）
  - `excess_pct`   `stock_pct - market_pct`，即选股超额
  - `board_pct`    **留 NULL**：板块日线只有 2026-10-16 一天（新浪概念快照），
    D3 板块成分映射未落地，填一个估出来的值比 NULL 更糟。
  - 实测 2026-10-09：817 只全部带基准，市场 +0.69%，
    300413 超额 +19.29 / 300340 +15.20 / 688561 +10.52。
  - 实测 2026-10-16：18 只，样本不足 → `market_pct` / `excess_pct` 全 NULL。
  - 补样本：`daily_bars_build --codes` 可显式指定标的，
    `stock_concepts` 里有 1265 个代码，补完全市场后基准即可采纳。
- 已有的 `paper_attribution_daily` 是**按 signal_family 统计 PnL/胜率**，
  停在 2026-08-28、`attribution_run_audit` 0 行，与本轮的二层拆分不冲突。
- 验证：`attribution_benchmark_build --date <日> --show` 能看到个股/市场/超额三列。
- 做不到：归因是统计相关，不是因果；报告必须写明"假设执行、非真实收益"。

## 四、顺序原则

1. **P1 必须最先**——没有自动化，后面每个阶段都只有 dry-run 能跑。
2. **P1.3 与 P1.1 并行**——价格带错过当天永久丢，时间敏感。
3. **P2 依赖 P1.1 的票**，P4 依赖 P1.2 的时间轴，P6 依赖 P4 的动作记录。
4. **P5 可独立**——不依赖 ticket，是另一个数据源接线。
5. **P3 的弱关联版可以晚做**——它有替代品（人看新闻），P2/P4 没有替代品。

## 五、明确不做

- 不自动改规则/不自动调参（AGENTS §2.10、`performance_feedback.rs:4`）。
- 不补 0、不推导涨跌停价（BR-222 / BR-205）。
- 不给"保证盈利"的单一买价；只给区间 + 触发条件。
- 不做股权穿透式的关联公司分析（无数据源）。

## 六、P4 停供真因（2026-10-18 定位并修复）

### 现象

`HoldingPlan` 自 2026-09-23 09:47 之后 0 决策，累计 103 次：

```
[I-04][T-03] code=xxx 原 owner 读取拒绝: holding_plan_owner_read_failed
```

`{e}` 渲染为空，看不到真实原因。

### 真因

`src/durable_delivery/coordinator_holding_plan.rs` 的 `authority_sha()` 遍历
`AUTHORITY_TABLES`（17 张表）时**无条件** `SELECT rowid,* FROM {table}`：

```rust
for table in AUTHORITY_TABLES {
    let sql = format!("SELECT rowid,* FROM {table} WHERE ...");
    let mut query = c.prepare(&sql)?;   // ← 表不存在就到这里炸
```

而第 8 张 `delivery_correlation_observations` 是 **schema v10 才加的**表
（`schema.rs:357`，注释写着「Correlation is an audit edge, not a delivery authority」）。

monitor 用 `open_existing_monitor_schema9` 打开生产库，生产库 `user_version=9`，
**没有这张表** → `prepare` 报 `no such table` → 被上层包装成
`holding_plan_owner_read_failed`。

### 为什么之前排查没找到

`open_existing_monitor_schema9` 的 `monitor_schema9::verify()` **不检查这张表**
（它只校验 v9 的表），所以 coordinator 能正常打开、日志显示一切正常，
只有在真正读 occurrence 时才炸。而且错误被 `{e}` 空渲染吞掉了。

### 怎么提前定位的（不用等交易时段）

写了一个探针 `src/bin/holding_plan_probe.rs`：

- `inspect_holding_plan_occurrence` 是 lib pub；
- `CoordinatorConfig::production()` 接受任意 owner identity
  （不匹配的 owner 走 `Ok(None)` → `Missing`，不是错误）；
- 所以任意时刻都能复现同一条读取路径，不必等 10:30 的 I-04。

第一次跑就拿到：

```
sqlite durable-delivery failure: no such table: delivery_correlation_observations
```

### 修复

`authority_sha()` 里对缺失表跳过，并 frame 一个 `"absent"` 标记：

```rust
if !table_exists(c, table)? {
    frame(&mut h, b"absent");
    continue;
}
```

理由：schema.rs 自己写明这张表只是审计边、不是投递权威，缺失合法；
frame `"absent"` 保证哈希仍随 schema 状态变化（表被创建后哈希会变，
`binding.validate` 会正确报 `exact_owner_sql_witness_changed`）。

其他 16 张表缺失仍然报错（fail-closed 不变）。

### 验证

```
$ holding_plan_probe 601811 2026-10-16
[probe] coordinator 已打开
[probe] OK: Missing        ← 修复前是 no such table
```

### 未验证的部分

- 生产库（v9）上的真实读取：要等运行根部署后跑 probe 确认。
- `Owned` 分支从未被测到过（生产库里 9-23 之前的 HoldingPlan 记录也不会有
  correlation 观测，所以历史决策读出来都是 `Missing`）。
- 修复后能不能真的产生新决策：要等下一个交易日的 I-04 触发。

## 七、已知约束（2026-10-22 补，此前散落在代码注释和排查记录里）

这一节记的不是"待做项"，是**已经确认的系统性约束**。每条都改变了某段代码的正确写法，
但之前没有写进任何文档，导致同一类问题反复被当成新故障排查。

### 7.1 DataMode 是全局的，L5 用它判所有推送 —— 会误伤不依赖行情的推送

```
push_l5/governance.rs:181
  ctx.data_mode > profile.data_mode_min → Deny("data_quality")

v14_adapter.rs:1515  is_live_trading_kind() 里的 16 个 PushKind → data_mode_min = Degraded
                     其余 → Down
```

`DataMode` 由**全局能力集**决定（`data_mode.rs`：Quote staleness > 120s → Unsafe），
但**推送的数据来源各不相同**：

| 推送 | 实际数据源 | L5 依据 |
|---|---|---|
| P-02 竞价量能 | op 61 `CurrentAuctionObservations` | 全局 DataMode |
| HoldingPlan / T0Advice | `RealtimeQuotes` | 全局 DataMode |
| 收盘总结 / 复盘 | 日线 + 账户快照 | 全局 DataMode |

2026-10-22 实测：op 61 `outcome=available accepted=50`，数据完全正常，但因为
`RealtimeQuotes` 失败导致 `DataMode=Unsafe`，P-02 被 `Deny(data_quality)` 拒推。

**结论**：L5 的 `data_mode_min` 与推送真实数据源之间没有映射关系。
要修有两步：短期把不依赖实时报价的 kind 移出 `is_live_trading_kind`；
长期建 `PushKind → 所需数据能力` 的映射表。**这两步都还没做。**

### 7.2 `RealtimeQuotes` 是价格型功能的共同上游，它一断全断

2026-10-22 实测：`Sina` 与 `Tencent` 双 provider 同时返回
`no_verified_batch / 服务端内部错误`，连锁后果：

```
P3.3 同板块关联票        62 次「关联票查询失败」→ 规则空转
[竞价][Scanner]          consumer_unavailable=scanner_realtime_quote_not_acquired
P-02 竞价量能            DataMode=Unsafe → L5 Deny(data_quality)
持仓价格检测             「持仓价格检测暂停」
```

**排查顺序**：任何"价格型推送没发""票没被跟踪"的现象，**先看 RealtimeQuotes 通不通**，
再往下看业务逻辑。直接查业务层会绕远。

### 7.3 集合竞价的量比只有 final 有，live 只有 09:15 首段

```
AuctionStage::for_now()   （2026-10-22，c7102301c）
  < 09:25  → Live
  >= 09:25 → Final
```

- `live` 阶段的 `auction_volume_ratio` 只在 **09:15 首段**有值，其余时点返回 null。
  convert 层对此是宽容的（`auction_volume_ratio: Option<f64>`，`numeric` 校验用
  `.flatten()` 跳过 None），**不判失败**。
- 但 `prepare_auction_volume_snapshot:8546` 仍把无量比的票整条丢弃
  （2026-10-22 09:20 实测 `valid_rows=0 / missing_volume_ratio_rows=50`）。
  **这条没改**——量能榜没有量比就没有排序依据，改成"照收"需要先定
  09:25 前的排名口径。
- 结论：**09:25 前 P-02 不该产生量能榜**，这是数据属性决定的，不是 bug。

### 7.4 `no_last_traded_price` 的隔离逻辑尚未经过任何真实流量

`e014bb75f` 加了 `KnownReasonCode::NoLastTradedPrice` 和
`GrpcSource::realtime_quotes_with_isolation()`（二分隔离坏票）。
但截至 2026-10-22，生产日志里该 reason_code 出现 **0 次**——Windows 还没开始发这个码。

**这行代码是空转的**。验证方法：等日志出现
`[观察池] RealtimeQuotes 被 no_last_traded_price 拒绝, 二分隔离后 取到 N 只 / 隔离 M 只`
才算真正跑过。

另：proto 的 `ErrorDetail`（全部 35 份版本）都**没有** instruments 列表字段，
所以"按消息里的票列表剔除"在现有契约下无法实现，二分是唯一可行解。
要和列表方案，需要 Windows 在 `ErrorDetail` 加 `repeated string instruments = 12`。

### 7.5 个股新闻通道断供（2026-10-14 起）

`news_ai_assessment` 最后一条 **2026-10-14**，之后 7 天零新增。
后果：观察池的 `news_candidates=0`，四个选票入口里的"新闻催化"这一路
**七天没有进过一张票**。

排查入口（未查）：`main.rs:9333` 的 `admitted` 过滤。

**注意区分**：全球新闻路径正常（`news_ai_global_critical_v1` 一直在跑，
`seq` 持续增长），断的只是个股那条。

## 八、运营决策与拓展（2026-10-22 拍板）

### 8.1 三项已拍板

| 决策 | 内容 | 影响面 |
|---|---|---|
| D1 | 情绪型票**允许突破买**：超买门（连板/近 5 日涨幅/偏离 ma5）对情绪型豁免，放弃条件改为市场信号（竞价弱）而非涨幅计数 | P2 入场模型、P01 链路 |
| D2 | 持股周期**不定全局值**，按票的趋势分型：情绪型短周期、趋势型长周期；型每日盘后重算，型变参数切换 | 淘汰规则、复盘窗口、候选 TTL |
| D3 | 组合预算 = **单周新增仓位上限 + 优先级排序花钱**，超出只标注不拦截（不接熔断） | position_sizing、明日计划 |

### 8.2 分型规则（草案）

- 情绪型：`source='p01_preopen'` 或 近 5 个交易日内出现过涨停
  （`stock_daily.pct_chg >= 9.85`，与 P1.1 的涨停口径一致，不依赖 `is_limit_up`）。
- 趋势型：其余，走 `buy_zone` 现有回踩模型。
- 每日盘后重算一次分型，型变则生命周期参数当日切换。

### 8.3 分型参数表

| 参数 | 情绪型 | 趋势型 |
|---|---|---|
| 入场方式 | 竞价价 / 突破确认（待 Q2 定） | ma 回踩区间（现有 buy_zone） |
| 超买门 | 豁免涨幅与偏离门 | 保留现状 |
| 放弃条件 | 竞价弱（建议低开 >2%） | 击穿放弃价（现有） |
| 淘汰 | 5 自然日 | 10 自然日（不变） |
| 复盘窗 | D+1 / D+3 | D+5 / D+10 |

### 8.4 待拍板参数（均已拍定，2026-10-22）

- Q2 情绪票入场价口径：**已拍 = 两者都给**。09:25 竞价价直给
  + 盘中突破确认价提醒（依赖 RealtimeQuotes，断供时降级为只发竞价价）。
  **执行参数按 2026-10-22 回测修订**：不设低开放弃线（涨停次日低开 >2% 子集是
  唯一正期望分组：开盘买→收盘均值 +1.16%、胜率 47.7%，n=304）；改为**高开帽**——
  竞价涨幅 >6% 不给买价（该子集均值 -1.97%、胜率 28.4%，n=338，是唯一的死亡区）。
- Q3 单周新增仓位上限：**已拍 = 30% 总资产**，超出部分只标注排队、不拦截。
- Q4 竞价上浮保成交：**默认 0.5%**（待 operator 可改）。
- Q5 突破确认基准：**默认昨日最高价**（分钟锚点可靠性未验证，不采用）。

### 8.5 拓展项清单（2026-10-22 评审结论）

能直接排期（无需决策）：竞价板块热度榜（拓 1.1）、买入理由存档 + 理由失效出池（拓 1.3）、
监控事件分级（拓 2.1）、板块内地位变化（拓 2.3）、止盈/目标价侧（拓 3.1）、
fading × 持仓逐票预警（拓 4.1）、按入口归因周报（拓 5.1）、亏损票对照组归因（拓 5.2）、
财报排雷标注 + 归因加业绩维（拓 6，见下）、资金流消费接线（拓 7，2026-10-22 operator 批准，排批 2）。

拓 7 板块资金流消费接线（对应缺陷 B.7）：f62 盘后落库 10-21 已通，**剩的是消费**——
① 观察池选股加一路「f62 资金流 top 板块」入口（与涨幅榜并行，资金来源标注进 ticket note）；
② thesis 存档（拓 1.3）理由可写「主力净流入第 N」；③ 复盘周报加资金流维度。
历史缺口（10-21 前）只能解投递归档补，不回填 f62 表。

拓 6 财报/盈利的角色定位（2026-10-22 评审）：**排雷 + 归因，不进选票打分**。
短线票行情由资金/情绪驱动，财报是季度低频信息，打分只会系统性错过最强票；
但 T+1 下买入当日不能纠错，暴雷是唯一不能自愈的风险——排雷是标注（不挡买入）。
现状：F10 文本已 100% 覆盖活跃票（stock_f10_profile 44/44，四类定性文本，无结构化数字）；
实锤 002076 文本含「退市」、002131/002421 含「立案」（002131 还是持仓票）、多只含减持/解禁，
无人消费。pe/eps/roe 槽位存在但硬编码 None（outcome_daily_bars.rs:2535 / review.rs:3005）。
d15 券商研报/盈利预测 op 合同里有定义，生产可调性未验证（探针同 holding_plan_probe 思路）。
时效：10 月底三季报披露窗口，业绩变脸/预增是当前最强催化与雷，个股新闻通道断供正堵死此窗口。
代价声明：关键词抽取会误报（「退市」常现于模板化风险提示），需抽上下文 + 两周调词表。

需先探源/定口径：商品行情源（拓 2.2，chain_relation_candidate 已有商品名但无价格源）、
推荐价 vs 实际成交偏差复盘（拓 3.2，摊薄成本归因口径未验证）。

明确不做：自动调参、股权穿透式关联公司、开盘集合竞价自动执行。

### 8.6 可复用资产盘点（2026-10-22 代码全扫，含死活证据）

**A 类（活着，可直接接入）**

1. `candidate_trigger_selection` 表 + `render_candidate_triggered/invalidated` 模板
   （0 行/0 调用，骨架在）→ 触发确认闭环（批 1，模板复用不重写）。
2. `catalyst_watchlist_daily`（258 行至 10-20）+ `catalyst_watchlist_outcome`
   （135 行，含次日涨跌/是否续板/streak_today）→ 情绪票复盘（批 1）。
   注意：与 ticket 是并行两套打板跟踪，开工前先定「合并（推荐）还是分工」。
3. `entity_linker.rs`（规则消解新闻→股票，零 LLM 成本，零调用）→ P3.1 新闻断供降级（批 2）。
4. `concept_peers.rs`（stock_concepts 1265 只概念标签，覆盖比 board_member 广）
   → 拓 2.3 板块内地位变化（批 2）。
5. `render_auction_volume` 板块聚合版 + op 61 → 拓 1.1 竞价板块热度榜（批 2）。
6. ReviewLhb 推送链路活着（10-19/10-21 Delivered，网关直取，不依赖死于 7-12 的 lhb_daily 表）
   → 情绪票复盘「谁在买」席位维度（批 2）。
7. `render_event_calendar` 模板（从未接线）+ event_calendar/economic_calendar 网关
   → 2026-10-24 核查：ExternalV1 只有 `EconomicReleaseSchedule`（FRED 美国宏观发布日期，
   只有日期没有时间/国别，也不是 A 股解禁/财报日历）。**没有对的源，故不接线**，不是遗漏。
   → 排雷日历（批 2，拓 6 配套）。

**B 类（死了，设计可挖）**

- `prediction_*` 全家（samples/verifier/outcome_tracker，76 行死于 7-17）：
  「预测 vs 结果」验证框架的完整结构 → 拓 5 归因口径参考，别重新发明。
- WatchlistTracking 推送（死于 9-24）：证据——「只跟踪不行动的观察表推送」价值低，不复活。
- SectorTop / SectorAnomaly 模板（8-14 后未投递）：板块榜推送要复活时可用。

**C 类（明确不做，现阶段）**

- 多 agent 买卖指标辩论系统：项目不存在此类设施（LLM 仅在 news_ai / chain_ai / g5b
  三处做文本分析与口径治理）。规则指标的归因还没跑顺，现阶段加 LLM 信号只会多一条
  无法归因的线。若未来立项，DeepSeek 通道与 g5b 治理是现成地基。

## 十、执行细节（逐步）

> 通用前提：
> - 所有新增一次性调度用**文件 marker 判重**（`data/<feature>/<date>`），不用进程内 static；
> - 所有新增推送走 `notify::push_wechat` + 本地归档（`data/<feature>_archive/<date>.txt`），
>   **暂不新建 durable push_kind**（避免 v14 指纹 / L5 门禁变更），后续批次再收编；
> - 每批部署按规则 3：主仓 release 编译 → `diff -rq 主仓/src 运行根/src` 对齐 →
>   运行根 release 编译 → **盘后/深夜重启**（盘中不重启）；
> - 每批验收 = 连续 3 个交易日日志出现专属成功行 + 表/文件产出可查（规则 22）。

### 批 0 前置修复（当天可动）

**0.1 全市场日线补齐与调度（修 B.8）**

- 手工补数（今晚盘后，盘中禁止）：`STOCK_DB=<运行根>/data/stock_analysis.db daily_bars_build
  --codes <stock_concepts ∪ board_member.instrument_code ∪ ticket ∪ 持仓>`；HistoricalBars
  返回全历史，一次补齐 10-17 至今。
- 代码：`daily_bars_indicators.rs` 新增 `collect_full_universe_codes()`；新增调度块 **21:30**，
  marker `data/daily_bars_full/<date>`；完成后 `SELECT COUNT(*) FROM stock_daily WHERE date=<today>`，
  `<800` → `log::warn` + push_wechat「日线覆盖异常：今日 N 只」。
- 验证：次日 `stock_daily` 当日行数 ≥800；日志 `[日线全量] targets=N written=M failed=K`。

**0.2 同 code 多活跃票防护（修 B.1）**

- 位置：`database/ticket_lifecycle.rs::open_ticket`。
- 动作：INSERT 前先 `find_active_ticket(code)`；命中且 stage ∈ {observing, entry_proposed}
  → 不新开，`append_event(kind='catalyst', summary='重复入选（已有 ticket#N）')` 并返回旧 id。
  stage=holding/exited 不拦（持仓票归快照管）。
- 配套：`buy_zone_dispatch.rs:302` 观察池查询改 `SELECT code, MIN(source), MIN(open_date) …
  GROUP BY code`（去重）。
- 验证：日志 `[观察池] opened=0 appended=N` 的 N 含重复入选；SQL 同 code 活跃票 ≤1。

**0.3 明日计划归档 + 去重（修 B.5 缺口）**

- 位置：`main.rs:12757` 推送成功后。
- 动作：写 `data/buy_zone_archive/<date>.txt` 全文（字符数=日志 `[可买价] 明日计划生成 N 字`），
  写失败 `log::warn`；去重见 0.2 配套。
- 验证：归档文件存在且字数一致；正文同 code 只出现一次。

**0.4 P1.1 marker 化（修 B.9）**

- 位置：`main.rs:12135` 观察池块。marker `data/watch_pool/<date>`，成功（含 opened=0、appended>0）
  后写；失败不写、保留重试。static 只留作当日快速跳过缓存。
- 验证：当晚重启多次，日志 `[观察池] boards=` 每交易日只出现一次。

**0.5 position 事件幂等（修 B.4）**

- 位置：`main.rs:12068` 快照比对写事件前。
- 动作：`SELECT 1 FROM ticket_event WHERE ticket_id=? AND event_kind=? AND date(event_at)=?
  AND summary=?`，存在则跳过。
- 验证：同摘要同日重复事件（603915 式 ×6）消失。

**0.6 实施记录（2026-10-22，代码已改）**

| 项 | 落地位置 | 实际动作 |
|---|---|---|
| 0.1 | `monitor/daily_bars_indicators.rs:86` | 新增 `collect_full_universe_codes()`：`stock_concepts ∪ board_member.instrument_code ∪ 活跃 ticket ∪ open 持仓`；今日实测口径 **2965 只** |
| 0.1 | `bin/monitor/main.rs`（15:55 块之后） | 新增 21:30 全量块：marker `data/daily_bars_full/<date>`；成功写 `[日线全量] targets= written= coverage_today=`；`coverage < 800` → `log::warn` + push_wechat 告警 |
| 0.1 | `bin/daily_bars_build.rs` | 新增 `--all`（与 21:30 同一口径），作为手工补数 / 21:30 路径的验证入口 |
| 0.2 | `database/ticket_lifecycle.rs:135` | 同 code 命中活跃票 → 直接返回既有 id，并补写 `catalyst` 事件「重复入选（已有 ticket#N）」（同日幂等） |
| 0.2 | `monitor/buy_zone_dispatch.rs:302` | 观察池查询改 `MIN(source)/MIN(open_date) … GROUP BY code` |
| 0.3 | `bin/monitor/main.rs`（明日计划推送前） | 正文归档 `data/buy_zone_archive/<date>.txt`，写失败 `log::warn` |
| 0.4 | `bin/monitor/main.rs`（观察池块） | marker `data/watch_pool/<date>`，内容 `news_candidates/board_candidates/total/opened/appended`；成功才写、失败保留重试 |
| 0.5 | `ticket_lifecycle.rs::event_exists_same_day` + `monitor/position_change_detect.rs:269` | 写事件前查 `(ticket_id, event_kind, date(event_at), summary)`，命中跳过 |
| 附 | `bin/monitor/main.rs`（板块成分循环） | `gn_` 板块成分失败不再逐条 warn（预期缺口），合并成一行 info；BK 码失败仍 warn |

与方案原文的偏差（以代码为准，后续不再回改方案）：

1. **0.2 原文「holding/exited 不拦」，实现为「任何 `close_date IS NULL` 的活跃票都复用」**（含 holding）。
   理由：一只票同一时间只应有一张票；持仓票的加仓/减仓走 HoldingPlan，不需要第二张 observing 票，
   而选股信号以 `catalyst` 事件落在原票上，不丢信息。exited 的票 `close_date` 非空，自然不拦，可重新开票。
2. 0.1 的 marker 内容写覆盖数（`<date>` 文件里就是 coverage），日志行同时打印，便于次日不查库也能判断。
3. 21:30 块放在 `market_loop` 盘后段（15:55 轻量轮之后），与 19:00 严格复盘、16:00 明日计划互不阻塞；
   2965 只串行拉取在同一 loop 内约需数分钟，21:30 之后该 loop 无其它调度。

改前现网实测（2026-10-22 盘后只读查询）：

- `stock_daily` 逐日行数：10-14/15/16 = **1248**；10-19 = **54**；10-20 = **53**；10-21 = **49**；10-22 = **45**。
- 同 code 多活跃票 3 组：`002696`（#62 #64）、`002724`（#63 #65）、`603278`（#37 #66）。
- ticket 55（603915）`position_opened` 在 2026-10-20 有 **6 条**。
- 明日计划观察池：44 行 → 按 code 去重后 **41** 行（修好当天即少 3 行重复）。

**0.7 验证与容量实测（2026-10-22）**

编译 / 单测：

| 检查 | 命令 | 结果 |
|---|---|---|
| 类型检查 | `cargo check --bin monitor` | 通过（仅存量 unused import 警告） |
| debug 构建 | `cargo build --bin daily_bars_build` | `Finished dev in 9m40s`，891 条警告全部为存量 |
| 运行根 release | `cargo build --release --bin daily_bars_build --bin monitor` | `Finished release in 14m28s`；改事务后重建 `8m35s` |
| 单测（新增） | `cargo test --lib ticket_lifecycle` | `open_ticket_reuses_active_ticket_and_records_repeat_selection ... ok`（1 passed / 0 failed，5622 filtered out） |

单测覆盖的行为（B.1 回归）：同 code 第二次入选复用既有票 id、不新增行；重复入选写一条
`catalyst`「重复入选（已有 ticket#N）」；同日再入选不重复写事件；票关闭（`close_date` 非空）后可重新开票。

SQL 级改动在现网只读库上逐条验证：`event_exists_same_day` 查询可执行、`GROUP BY code` 去重
（44→41）、全市场口径查询（2965）。

容量实测（`--all` 2965 只，运行根 release，串行 HistoricalBars）：

- 正常段约 **66 次请求/分钟**，平均 1.55 次/只（含 provider 回退）；
- 失败码走 `router_sources_exhausted`，单只 30~60 秒，尾段退化到 **约 2 次/分钟**；
- 请求结果分布：`available` 4373 / `partial` 115 / `unavailable` 115（≈5% 非 available）；
- 写入：原实现每条 INSERT 独立隐式事务，实测 **≈1500 行/分钟**（2965 只 × 30 天 ≈ 8.9 万行 ≈ 1 小时）；
  已改单事务 `BEGIN IMMEDIATE … COMMIT`，中断整批回滚，写入降到秒级。

结论与待办：**全量一轮 40 分钟起步，失败码越多越长**，21:30 那一班必须给单只设硬超时
（建议 10s）并跳过已知失败码，否则会拖到 22:10 以后；写入已不再是瓶颈。

**0.8 容量三项修正（2026-10-22 夜，operator 选「先修再跑」）**

| 问题 | 改法 | 位置 |
|---|---|---|
| 21:30 全量占住 `market_loop`，把同链路的盘后块顶住（10-22 实测 15:55 那班被挤到 21:16 才结束，且多只票 `HistoricalBars 服务端内部错误`） | 拆成独立长驻任务 `full_universe_bars_loop()`：`tokio::spawn` 后挂进 `background_tasks` 生命周期；`market_loop` 里只留注释指向它 | `bin/monitor/main.rs` |
| 失败码每只 30~60 秒，尾巴把一轮拖到 90 分钟 | 单只硬超时 `FETCH_TIMEOUT = 10s`，超时计 `failed` 并跳过；失败明细只留前 20 条，其余只计数 | `monitor/daily_bars_indicators.rs` |
| 「全部拉完再一次性事务」——中途被杀一条都不写 | 每 `PERSIST_CHUNK = 200` 只一个事务提交，批间打 `[日线均线] 进度 i/N fetched= failed=`；失败批回滚、已提交批保留 | 同上 |
| 单轮没有上限，桥被挤住时会跑通宵 | `FETCH_BUDGET = 45 分钟`：到点停止取数，把已拿到的批次提交后返回，剩余留给下一轮或 CLI 补 | 同上 |
| 观察池块重放会重复写 catalyst（10-22 重启后 ticket 18/22/54 各多一条） | 新增 `append_catalyst_once()`：同日同票同摘要只写一次，`report.appended` 只统计真正写入的 | `monitor/ticket_watch_pool.rs` |

`DailyBarsReport` 增加 `failed` 字段，`log()` 改为
`targets= fetched= persisted_bars= with_ma20= failed=`；`daily_bars_build` 汇总行同步。

补数结果：手工三次尝试都没跑完——第一次运行根旧二进制不认 `--codes`（只刷了 46 只）；
第二、三次被失败码尾巴拖住（60~90 分钟仍在拉取阶段）手动终止，**未提交任何行**。
改成独立任务 + 10s 超时 + 每 200 只分批提交后，由 21:30 任务重新拉取，结果见 0.9。

**0.10 2026-10-24 补数复盘：被对端 HistoricalBars 阻断（实际结果）**

- 用新 CLI（10s 单只超时 / 每 200 只一事务 / 45 分钟预算）跑
  `daily_bars_build --date 2026-10-23 --all`：
  `targets=2965 fetched=0 persisted_bars=0 failed=270`，`stock_daily` 当日仍 **0 行**。
- 真因不在超时设置：单票直调桥（000001, days=30）返回 `router_sources_exhausted`，
  四路全灭 —— Tdx `[E2103] declared bars without row bytes`、
  Tencent `day bar row has 7 fields; expected 6`（即 handoff 第 3 项那处「已修未部署」）、
  Sina `daily amount is unavailable at 2026-09-04`（质量门整批拒）、Baidu 403。
- 结论：**全市场日线在补上之前，任何依赖它的验收都不成立** ——
  perf 的 D+N（除活跃票）、市场基准（n=47~53）、P6 归因样本、5.2 成交偏差的基准价。
- 已做的事：把实测报文写进 `handoff-windows-externalv1-20261024.md` 第 3 项并升级为 P0；
  周报（4.3/4.4）代码不依赖 10-23 数据，可先跑，10-22 批次会显示空行。

**0.11 2026-10-24 盘后文件通路：日线改走通达信 vipdoc（实测结果）**

- 0.10 的四路全灭是**实时行情服务器协议**的问题；复盘用的日线本来不必走它。
  通达信盘后数据（`C:\new_tdx64\vipdoc\{sh,sz}\lday\*.day`）是本地定长文件，
  自带成交额、约 5 年历史、无限流 —— operator 2026-10-24 指出这条，确实是更合适的源。
- 落地：`src/bin/tdx_day_import.rs`（新）。记录 32 字节：
  `date u32(YYYYMMDD)`、`open/high/low/close u32(分)`、`amount f32(元)`、`volume u32(股)`、`reserved`。
  入库口径：价格 /100、volume /100（股→手，与 `stock_daily` 既有口径一致；
  用 000001 10-22 对账：TDX 129,764,872 股 → 1,297,648.72 手，与桥给的值逐位相同）、
  amount 原样、`pct_chg` 用文件内前收算。只收 A 股（`sh6*`、`sz00*`/`sz30*`），
  指数（sh000/sh880/sz399）与 B 股（sh9*/sz2*）跳过；不动 `ma*`/`volume_ratio`。
- 传输：Windows VM 里 `\\Mac\Home` 是**离线缓存**（Windows 侧 `dir` 能看到 4,846 个文件，
  Mac 侧一个都没有）；最后走「VM 内 tar 打包 → `curl -T` PUT 到 Mac 的临时上传端」，
  315 MB 两个包约 30 秒传完。
- 实测（2026-10-24 11:47）：`files=5227 rows=6187698 errors=0 range=2021-08-02..2026-10-22 elapsed=289s`；
  `stock_daily` 从 49,016 行 / 3,194 只 → **6,187,758 行 / 5,229 只**；
  2026-10-22 覆盖 47 → **5,218** 只。库 2.68 GB → 4.6 GB。
- 边界：TDX 本地只保留约 1,264 根（2021-08 起），更早的历史没有；
  文件 mtime 停在 10-22 16:00，**2026-10-23 仍缺** —— 要在 Windows 上跑一次
  「盘后数据下载」后再同步。
- MA 回补（2026-10-24 13:15，`scripts/backfill_daily_ma.py`）：`updated_rows=6,171,628`、52s、
  只填 NULL（不覆盖 15:55 任务算过的行）；剩余 99,294 个 NULL 是每只票最早的 <20 根（历史不足，
  预期）；`ma20 IS NOT NULL` = 6,088,464。000001 10-22 ma5=11.46 与手算一致。
- 21:30 增量同步：2026-10-24 已接线并实测（见 0.14）；provider 路径保留为兜底。
- 补：周报重算（2026-10-24 14:18 终版，`ticket_weekly_report --date 2026-10-23`，
  10-23 日线补齐后重跑）—— 超额列第一次出真数（此前一律「样本不足」）：

  | 入口 | n | 胜率 | 均值 | 中位 | 超额 |
  |---|---|---|---|---|---|
  | P01 | 7 | 71% | +5.35% | +9.99% | +5.04% |
  | 持仓 | 1 | 100% | +1.64% | +1.64% | +1.81% |
  | 轮动 | 31 | 45% | +1.18% | -0.09% | +0.65% |
  | 新闻 | 2 | 50% | -4.01% | -4.01% | -5.09% |

  本周 41 只、**D+1 可算 41**、**D+3 可算 34**（10-23 补齐前分别是 36 / 18）。
- 分型翻转：同一批 41 只，10-23 缺数据时统计为「情绪 23 / 趋势 18」，补齐后变成
  **情绪 13 / 趋势 28** —— 分型依赖「近 5 根日线是否涨停」，日线覆盖不足时会把票误判成情绪型。
  以后看到分型分布突变，先查日线覆盖，别急着调阈值。
- 观测（未根治）：`descriptor_attestation_ambiguous: N descriptors match the pinned main identity`
  （perf 报 2、周报报 3），r2d2 记 ERROR 但进程正常跑完；疑似与连接池多连接有关，
  尚未定位，列入待查，不影响本次结论。


**0.12 2026-10-24 桥内修复：Tencent 接受 7 字段 + 重启（实际结果）**

- 归因更正：0.10 写的「死在 Windows 侧 provider 路由」是错的，已向对方收回两次。
  `router_sources_exhausted` 是本机 `data_gateway::review::HistoricalDailyBars` + `router` 的输出，
  请求不出 Mac（对方 10:02 用 ExternalV1 实测 Tencent 30 条成功，同源 crate 不同 pin）。
- 修复：`magic-market-data-rs @ 75ee2a2` 的 `magic-tencent-rs` 日线行要求恰好 6 字段，
  除权日行带第 7 个元素（分红对象）。已 vendored 到
  `.worktrees/tdx-local-provider-20260923/vendor/magic-tencent-rs` 并加 `[patch]`，
  改为非分钟线接受 6/7 字段、忽略第 7 个（仍 Unadjusted）。release 4m20s。
- 部署：10:15 换二进制（旧的在 `grpc_market_server.bak-20261024`），10:20 监听（285s）。
- 探针：默认路由 `provider=Baidu complete=true`，000001/30 根含 2026-10-23；
  但 `daily_bars_build --all` 仍 `fetched=0` —— Tencent 不再报 7 字段，
  改成 **`daily amount is unavailable`**（`historical_bars.rs:863` 要求每根都有 amount）；
  Sina 同一道门，Tdx 空 payload，Baidu 403。四路都不给 amount，桥这条路对日线不构成解锁。
- 结论：日线的正解是 0.11 的盘后文件；桥保持现状（RealtimeQuotes 等价格型功能正常）。
- 待查：显式 `preferred_provider` 四种全部 `router_sources_exhausted`（生产不传，
  不阻塞；与默认路由落到 Baidu 相矛盾，需要单独复现）。

**0.13 2026-10-24 复盘：本周 41 只票是怎么选出来的（实测）**

- 构成：10-19 18 只（轮动 14 / 新闻 2 / P01 2）、10-20 16 只（轮动 15 / 持仓 1）、
  10-21 2 只（P01）、10-22 5 只（轮动 2 / P01 3）。合计 wheel 31 / P01 7 / 新闻 2 / 持仓 1。
- 轮动选择链（`ticket_watch_pool::collect_board_picks`，`BOARD_TOP_N=10`、`BOARD_PER_BOARD=3`）：
  `board_ranking_daily` f3 前 10 → `board_member`（TDX）+ 东财 BK 成分 →
  排序「今日实时涨停 > 板块龙头 > 日线涨停 > 涨幅」→ 每板块取 3 → 跨板块同票合并（`hits`）。
- **实测到的三个静默降级**（来自 10-19~10-22 的 note 与日志）：
  1. `成分股 2026-10-16`：观察池盘前跑，当日日线还没写，`price_date` 退到最近一个
     `COUNT(*) >= 50` 的交易日。10-19 那批用的是 **10-16** 的涨幅，10-20 那批也是 10-16，
     10-22 那批是 10-20 —— 即「2~3 个交易日前的强势股」被当成当日强势股。
  2. `东财板块成分 0 个板块`（日志）：eastmoney_members 为空 → 只有 TDX `board_member`
     有成分的板块能出票。10-20 榜前四（基因测序 +4.01%、科创50 +3.25%、水域改革 +3.04%、
     鸿蒙概念 +2.63%）一只都没选出来，实际入选的是风电/草甘膦/仿制药/国产软件/专精特新…
     —— 榜是东财口径、成分是 TDX 口径，交集决定了谁被选，且不报警。
  3. `板块龙头拉取失败` + `板块龙头 0 只`（日志）：leader 优先级从未生效，排序全落到
     「日线涨停 > 涨幅」，而涨幅又来自降级后的旧日期。
- 结果（用 10-24 补齐的全市场日线重算）：
  - 轮动 31 只：当日上涨 15 / 下跌 16；D+1 +1.24%（中位 -0.09%）；
    有 D+3 的 18 只里 3 正 14 负，中位 **-5.04%**；剔除 603278(+33.1%)、000530(+21.7%)
    两只尾部后 D+3 均值 **-5.40%**。
  - P01 7 只：D+1 +1.38%（n=4）、D+3 +7.53%（n=2，全靠 603278）；
  - 新闻 2 只：新闻是 2026-10-14 的（5 日窗口），600403 D+3 **-18.1%**；
  - 持仓 1 只：603915 只有「持仓快照出现但无观察记录」，无基准价。
  - 全部 41 只 D+1：n=36、均值 +0.97%、中位 -0.08%、正 17 / 负 19 —— 隔日接近随机。
- 三个重复开票：603278（10-19 轮动 + 10-22 P01）、002696、002724（10-21 与 10-22 各一张），
  去重复用（`eddb6d49e`）当时未部署（**2026-10-24 已随批 0 部署**）。
- 结论：本周 41 只的收益几乎全由 603278 一只贡献；选股链路的真实行为是
  「用 2~3 天前的涨幅、在 TDX 概念板块里、每板块取 3 只」，而不是方案里写的「当日强势板块接力」。

**0.14 2026-10-24 21:30 全市场日线改走通达信盘后文件（已接线、已实测）**

- 背景：provider 四路全灭（0.10/0.12），手导只能补一次；把「VM 拷 lday → 导入」做成可调度一步。
- 链路：`prlctl exec` 在 VM 内 `tar` 两个 lday 目录 → `curl -T` PUT 到 Mac 临时接收端
  （`scripts/tdx_put_server.py`，`10.211.55.2:8911`）→ 解压到 `~/tdx_lday` →
  `tdx_day_import --since 目标日-10d` → 校验当日覆盖 ≥ 800。
- 退出码（monitor 依赖）：0 成功 / 20 文件过期（TDX 客户端没下当日）/ 21 传输失败 /
  22 导入失败 / 23 覆盖不足。只有 0 才写 `data/daily_bars_full/<date>` 并跳过 provider；
  其它情况退回原 provider 路径并告警（`[日线全量] 通达信同步未成功 exit=N`）。
- 实测（13:58）：`SYNC_TARGET_DATE=2026-10-23` → 传输 96M+80M、解压 9,220 个文件、
  导入 `files=5221 rows=46940 range=2026-10-13..2026-10-23 elapsed=9.5s`、
  当日覆盖 **5,219**（门槛 800）→ exit 0。
- 意外收获：TDX 客户端其实已有 10-23 数据。此前按 `.day` 的 mtime 判成 10-22 是错的
  —— mtime 是文件写入时间，不等于数据最后日期；要读末条记录的日期字段（脚本已这么判）。
  10-23 已入库 5,219 只，MA 已回补（`updated_rows=104,513`）。
- 边界：VM 必须开机且已登录；TDX 客户端要在收盘后跑过「盘后数据下载」，否则 exit 20。

**0.9 2026-10-22 夜间验收（实际结果）**

- 21:30 全量任务：**没有跑成**。22:39 重启后新任务在 22:45 启动，但本机桥在此之前
  已经因 `Too many open files (os error 24)` 停止服务（旧进程 EMFILE，22:39:34），
  所有 HistoricalBars 请求都在 10s 客户端超时处被取消（`The operation was cancelled`）。
- 桥重启：`kickstart -k` 后主线程停在 `StatementIterator::next`（`sample` 证实），
  即启动期的全链审计；大库上耗时约 **19 分钟**，前几次重启都在审计中途被杀，看起来像卡死。
  最终 23:29 恢复监听。
- 顺带修掉一个基础设施问题：桥的 plist 没有 `SoftResourceLimits`，继承系统
  `maxfiles=256`，旧进程 22:39 就是被 fd 耗尽打死的。已加
  `SoftResourceLimits.NumberOfFiles = 8192`（备份 `com.northofqing.grpc-market-server.plist.bak-*`）。
- 为不再和桥的启动抢锁：今晚 **停掉 monitor、写 `data/daily_bars_full/2026-10-22` marker
  跳过全量**，23:29 重新拉起 monitor（PID 19189，状态 0）。
- `stock_daily` 当日覆盖仍为 **47**（10-21=49、10-22=47），**没有补到全量**。

遗留（明早开盘前）：用新 CLI 补 10-22——
`STOCK_DB=<运行根>/data/stock_analysis.db ./target/release/daily_bars_build --date 2026-10-22 --all`，
新版本自带 10s 单只超时、每 200 只一事务、45 分钟预算，跑完看 `fetched / failed` 与覆盖。

### 批 1 分型体系 — **已完成（2026-10-23）**

**1.1 分型（regime）计算（D1/D2 的地基）— 已完成（2026-10-23）**

- 存储：**不加列**——用 `ticket_event(kind='regime', summary='emotion|trend|<reason>')`，
  每日 **15:42**（观察池建完）对 active tickets 重算，取每票最新一条为当前型。
  理由：ticket_lifecycle 加列要动 schema 版本（v9 钉死，P4 教训）。
- 规则：情绪型 = `source='p01_preopen'` ∪ 近 5 交易日出现涨停
  （阈值按 1.2 分板）；其余趋势型。
- 验证：日志 `[分型] emotion=N trend=M`；SQL 每票最新 regime。

**1.2 20cm 阈值分档（修 B.10）— 已完成（2026-10-23）**

- 新增 util `limit_up_pct(code)`：300/301/688/689 → **19.5**，其余 → **9.85**；
  替换 `ticket_watch_pool::LIMIT_UP_PCT` 全部用法、regime 判定、回测脚本。
- 边界：ST 5% 板无名称源可判别，不处理，文档注明。

**1.3 情绪票竞价买价（Q2=c / Q4=0.5%）— 已完成（2026-10-23）**

- 位置：`auction_watch_loop`（main.rs:14437），09:25-09:32 `observe()` 拉完调出口。
- 动作：取 regime=emotion 活跃票，按竞价涨幅分档：`>+6%` 不给价（「高开过多不追」）；
  `+2~+6%` 给竞价价标「轻仓」；`-2~+2%` 给 竞价价×1.005 标「保成交」；`<-2%` 给竞价价
  标「低开博弈区」。组一条 push_wechat，文案必带「竞价买入当日 T+1 不可卖」；
  marker `data/auction_price/<date>`。
- 验证：日志 `[竞价买价] emotion=N quoted=Q skipped_high=K`；marker 存在。

**1.4 盘中突破确认（Q5=昨日最高价）— 已完成（2026-10-23，模板未用，见 1.7 偏差 2）**

- 位置：`watch_pool_monitor::scan` 新增第五规则。缓存：每日 09:26 / 13:01 预热
  entry_proposed 票的 `buy_zone::compute` 与昨高（`stock_daily.high`），内存 HashMap，
  扫描只比价不查库。
- 条件：现价 ≥ 昨日最高 且 当日涨幅 <6% → push `render_candidate_triggered` 文案
  （1 票/日限 1 次，复用 alerted_at）；写 `candidate_trigger_selection` +
  `ticket_event(kind='entry_triggered')`。
- 边界：RealtimeQuotes 合同无量比字段（2026-08-31 注释），**不加量能条件**；
  无分钟线回测，上线后观察记录两周。
- 验证：日志 `[触发确认] scanned=N triggered=M`；表行数增长。

**1.5 价格失效（entry_invalidated）— 已完成（2026-10-23，板块退出条件未做，见 1.7 偏差 3）**

- 条件任一：现价 < 放弃价（缓存同上）；所属板块退出 top10（C 规则日检）；thesis 失效
  （批 2）；时效——趋势型超 3 交易日、情绪型跨日。
- 动作：push `render_candidate_invalidated` + `ticket_event(kind='entry_invalidated')`；
  **只作废价格，不淘汰票**（stage 不变）。
- 验证：日志 `[价格失效] n=`；事件表增长。

**1.6 淘汰/复盘窗参数化（D2）— 已完成（2026-10-23）**

- `ticket_eviction`：emotion → `MAX_OBSERVE_DAYS=5`；trend → 10（现行为）；型别取 1.1 事件。
- `watch_pool_perf`：emotion 批 D+1/D+3、trend 批 D+5/D+10 分列输出。
- 验证：淘汰日志 reason 带型别；perf_log 两段。

**1.7 实施记录（2026-10-23，批 1 全部落地，commit 621ea15cf）**

批 0 先入库成独立 commit `eddb6d49e`（工作区原本挂着 8 个未提交文件，
没有可回滚基线就无法判断本批改动是否真把问题修好）。

| 项 | 落地位置 | 实际动作 |
|---|---|---|
| 1.1 | `monitor/ticket_regime.rs`（新）+ `main.rs` 15:37 块 | `Regime::{Emotion,Trend}`、`classify`、`resolve`（无事件则现算）、`recompute_active`。写 `ticket_event(kind='regime', summary='emotion\|理由')`；**只在型别/理由变化时追加**，值相同跳过（重启重放不产生重复行）。`observe_days()` 5/10、`perf_periods()` D+1/D+3 与 D+5/D+10 由这一处定义，淘汰/复盘/竞价买价/触发确认全部复用。 |
| 1.2 | `ticket_regime::limit_up_pct` | 300/301/688/689 → 19.5，其余 9.85。替换 `ticket_watch_pool` 的 `LIMIT_UP_PCT` 常量与 `buy_zone` 的 `LIMIT_UP_PCT_THRESHOLD`（原 9.8，20cm 板连板数虚高 → 超买门误杀）。回归测试：`300750` +10.02% 判趋势型、`002696` +10.02% 判情绪型。 |
| 1.3 | `monitor/ticket_auction_price.rs`（新）+ `auction_watch_loop` | 复用同一批 `AuctionRow`（不额外拉 op 61）。分档：>+6% 不给价 / +2~+6% 轻仓 / -2~+2% 上浮 0.5% 保成交 / <-2% 低开博弈区；正文固定带「竞价买入当日 T+1 不可卖」。推送成功才写 marker `data/auction_price/<date>`，失败保留重试。无情绪型票 → 不推空消息，日志写「不是失败」。 |
| 1.4 | `monitor/ticket_entry_trigger.rs`（新）+ `watch_pool_monitor_loop` | 每日 09:26 / 13:01 两个槽位预热 `entry_proposed` 票的昨高 + `buy_zone` 区间 + 分型（内存 HashMap），扫描只比价。条件：现价 ≥ 昨高 且 当日涨幅 < 6%。命中写 `candidate_trigger_selection`（PK 天然 1 票/日一次）+ `ticket_event(kind='entry_triggered')`，即时推送。 |
| 1.5 | 同上 + `main.rs` 15:42 块 | 盘中：现价 < 放弃价 → `kind='entry_invalidated'`（摘要不带现价，带进去永远判不出重复）。盘后：趋势型 > 3 个交易日、情绪型跨日未触发 → 同一事件。**只作废价格，不改 stage**。 |
| 1.6 | `ticket_eviction` + `watch_pool_perf` | 淘汰上限取 `ticket_regime::resolve(...).observe_days()`，reason 带型别；`watch_pool_perf` 分两段输出（情绪 D+1/D+3、趋势 D+5/D+10），CLI `--days` 仍可显式窗口。 |

与方案原文的偏差（以代码为准）：

1. **1.1 调度从 15:42 提前到 15:37**。15:38 的淘汰要用当日分型决定观察期上限，
   排在淘汰之后等于永远用昨天的型；分型只依赖日线，15:37 可算，不需要等 15:40 观察池。
2. **1.4 没有用 `render_candidate_triggered` 模板**。该模板必填 `grade` / 三类证据质量 /
   仓位上限，这些在本链路没有数据源，硬填等于编造（BR-222）。改为简明文案
   （`⚡ 突破确认 代码 名称 现价 涨幅 — 型别｜突破昨高 …；区间 …`），
   `candidate_trigger_selection` 照原方案落表，后续接上证据质量再换模板。
3. **1.5 的「所属板块退出 top10」条件未实现**。`board_member` 只覆盖成分拉取成功的板块，
   「表里没有」≠「不属于」，用它作废价格会误杀；明日计划的 C 规则已经在做同一件事，
   再叠一条会重复扣票。已改为 2.8 的「所属板块退潮」标注（提示不拦截）。
4. **1.6 的 perf 分母变了**：来源从 `board_rotation/news_catalyst` 扩到
   `+p01_preopen/money_flow/holding` —— 原来 P01 与资金流票完全不在选股表现里，
   等于只统计了一半推荐。

验证（本机，2026-10-23 深夜，**非交易时段**）：

- `cargo check --lib --bin monitor` 通过（仅存量 unused 警告）。
- `cargo test --lib ticket_`：33 passed / 0 failed（含 1.1 的 5 个、1.2 的板别阈值、
  1.3 的 5 个分档、1.4/1.5 的 4 个判据）。`cargo test --lib watch_pool_perf` 同批跑。
- **没有产出可验**：分型/竞价/触发全部依赖交易时段与实时行情，今晚只能证明「编得过、测得过」。
  真正的验收是下一交易日：日志出现 `[分型] scanned= emotion= trend=`、
  `[竞价买价] emotion=N quoted=Q`、`[触发确认] 预热`、`[价格失效] 时效检查`，
  且 `scripts/phase_acceptance.py` 新增的「批1.1/1.3/1.4/1.5」四项至少达到「部分」。
- 运行根未部署（**2026-10-24 已部署，monitor 重启 PID 3518**）：本批只改主仓；部署按规则 3。

### 批 2 接线拓展（2026-10-24：11 项完成 9 项）

**2.1 09:25 板块热度（拓 1.1，并入 1.3 同一条消息）— 已完成（2026-10-23）**：竞价 rows 按 board_member 聚合，
输出 top5「板块名 + 竞价均涨幅 + 竞价量比中位」；不足 5 个按实际。

**2.2 thesis 存档与理由失效 — 已完成（2026-10-24，operator 选 B：并进 C 规则）**：
`open_ticket` 写 `kind='thesis'`（note 截断 160 字，同日同摘要幂等）；失效**不新增第三处判据**，
并进明日计划的 C 规则——票所属板块全部退出当日 top10 时写 `kind='thesis_invalidated'`
（只标注、不改 stage；出池仍归 `ticket_eviction`）。落点：
`database/ticket_lifecycle.rs`（open_ticket + `mark_thesis_invalidated`）、
`monitor/buy_zone_dispatch.rs`（C 规则 drop 处调用）。与原文偏差：原文 15:50 独立作业、
连续 2 日判定、第三规则出池，全部取消（与 C 规则/2.8 重复）。

**2.3 资金流选票入口（拓 7）— 已完成（2026-10-23）**：观察池新增 `collect_money_flow_boards`——读
`board_ranking_daily rank_fid='f62'` 前一日 top10 → 成分股取涨幅前 3，source='money_flow'；
日志 `mf_candidates=N`；10-21 前无 f62 数据则跳过（不补造）。

**2.4 新闻降级 — 已撤销（2026-10-24，探针结论）**：`news_items` 是**按票拉取**的存储
（7 天 6,394 条但只有 55 个不同 code），`entity_linker` 在这 55 只上匹配不增加覆盖；
真正堵的是 AI 评估段（最后一条 2026-10-14 06:50），已另立排查项，不再用 2.4 兜底。

**2.5 概念扩展（拓 2.3）— 已完成（2026-10-24）**：P3.3 关联票 = board_member ∪ concept_peers；日志带来源分布。

**2.6 ReviewLhb 接入复盘 — 已完成（2026-10-24）**：LHB 复盘生成后，对活跃 emotion 票匹配，写 `kind='lhb'`
摘要（席位/净买额）；链路走网关直取，不依赖死表 lhb_daily。

**2.7 排雷（拓 6 部分）— 已完成（2026-10-23）**：每日 **16:20** 扫 F10 四类文本关键词
（退市/立案/预亏/商誉减值/减持/解禁，取原文 40 字片段），命中写 `kind='risk_flag'`；
render_plan 渲染「⚠ 有雷」；event_calendar 可用则加解禁/财报日历行。
边界：关键词误报，两周调词表。
补充（2026-10-22 路由盘点）：ExternalV1 合同里有 `Announcements` / `MarketAnnouncements`
capability（见 grpc_source.rs STATIC_OPENING_CAPABILITY_FAMILIES），Mac 侧零消费——
公告通道不是不存在，是没接线；F10 关键词扫是过渡，公告 op 探针通过后可升级为权威源。

**2.8 fading × 持仓（拓 4.1）— 已完成（2026-10-23）**：**15:36**（轮动信号 15:34 之后）fading ∪ board_member
× 持仓/ticket，render_plan 头部逐票标注「所属板块退潮」。

**2.9 监控分级（拓 2.1）— 已完成（2026-10-23）**：scan 规则分级——L1（价格 ±3%、新闻命中）→ push_wechat
即时（限 1 次/票/30min）；L2（tick 变动、关联票）→ 仅日志（现行为）。

**2.10 止盈/目标价（拓 3.1）— 已完成（2026-10-23）**：render_plan 持仓段加目标价 = 20 日最高、
移动止盈线 = max(成本, 近 5 日低) 破位提示；不做自动卖。

**2.11 priority 排序接线（拓 8）— 已完成（2026-10-23）**：render_plan 新买入段按 `rank_watch_pool` 分数排序，
标注 ①②③ 建议顺序。

**2.12 实施记录（2026-10-23，批 2 完成 7/11）**

| 项 | 落地位置 | 实际动作 | 验收看什么 |
|---|---|---|---|
| 2.1 | `ticket_auction_price::board_heat` | 竞价 rows 按 `board_member` 聚合，只取成员 ≥2 的板块，按竞价均涨幅取前 5，量比给中位数；并入 1.3 同一条消息（不另推）。 | 竞价推送正文出现「📊 板块热度」段 |
| 2.3 | `ticket_watch_pool::collect_money_flow_boards` | 把板块路抽成 `collect_board_picks(board_date, rank_fid, source, label, …)`，f3→`board_rotation`、**当日 f62**→`money_flow`（当日榜不在才退最近一日）。f62 无数据返回 0，不补造。 | 观察池日志 `mf_boards= mf_candidates= mf_added=`；`phase_acceptance.py` 的「批2.3」 |
| 2.7 | `monitor/ticket_risk_flag.rs` + `main.rs` 15:52 | F10 四类原文扫 6 个关键词（退市/立案/预亏/商誉减值/减持/解禁），命中写 `kind='risk_flag'` + 抽 ±20 字片段，一条消息汇总推送；`render_plan` 持仓段与新买入段渲染「⚠ 有雷（标注，不挡操作）」。 | 日志 `[排雷] scanned= hits= written=`；明日计划正文出现「⚠ 有雷」 |
| 2.8 | `buy_zone_dispatch::render_plan` | 读 `board_rotation_signal status='fading'`，持仓票与新买入票逐票标「⚠ 所属板块退潮」。 | 退潮板块的持仓票正文多一行 |
| 2.9 | `watch_pool_monitor_loop` | L1（价格 ±3%、新闻命中）→ `push_wechat` 即时，沿用 30 分钟同票同因去重；L2（较上次急变、同板块关联票）→ 仅日志。 | 日志出现 L1 推送；L2 仍只进日志 |
| 2.10 | `buy_zone_dispatch` 持仓段 | 目标价 = 20 日最高（参考）；移动止盈 = max(成本, 近 5 日低)，跌破提示；不自动卖、不改建议动作。 | 持仓段出现「目标价」「移动止盈」两行 |
| 2.11 | `buy_zone_dispatch` 新买入段 | 按 `ticket_priority::rank_watch_pool` 分数降序，①②③ 标建议顺序并附分数；取不到分数退回建议仓位排序并在正文写明。**只排序不拦截**。 | 新买入候选按分数从高到低，第四名起用数字 |

| 2.5 | `concept_peers::ConceptIndex` + `watch_pool_monitor::load_peer_alerts` | 原来 `peers_of` 每次调用全表扫 `stock_concepts`（30 秒一轮 × 十几只票 = 十几次全扫）。改成 `ConceptIndex::load` 一次装载 + `peers_many` 按票分组；P3.3 的关联票改为 `board_member ∪ 概念共现`，文案区分「同板块」/「同概念」，同概念只报最强一只。 | 日志里出现 `同概念「光伏、储能」…`；单轮行情请求数不增加（受 `PEER_QUERY_LIMIT`） |
| 2.6 | `monitor/ticket_lhb_sync.rs`（新）+ `lhb_sync_loop` 21:40 | 探针实测投递归档 35/35 条正文含「营业部/席位/净买/机构专用」，因此**不新增 op**：只读 `durable_delivery.sqlite3`，解析 `N. SZ300296 排名净买 1.83亿` + 买入席位前两席，给活跃**情绪型**票写 `kind='lhb'`（同日同摘要幂等）。marker `data/lhb_sync/<date>`，当日无 LHB 推送不写 marker、5 分钟重试。 | 日志 `[龙虎榜] decisions= parsed= matched= written=`；`SELECT COUNT(*) FROM ticket_event WHERE event_kind='lhb'` |

偏差（与 2.3 原文）：原文写「前一交易日 f62」，实现改为**当日 f62**。原因是成分映射
（`eastmoney_members`）由调用方按**当日**榜单 top 板块拉 BK 成分——用前一交易日的榜，
名字/代码对不上，入口会永远选出 0 只。`board_ranking_daily` 的 f62 在 15:30 已写，
15:40 观察池读得到；当日没有才退最近一日（此时成分可能缺，`mf_candidates=0` 属预期）。

批 2 收尾（2026-10-24 晚）：11 项全部有结论 —— 9 项已实现，2.2 按 B 落地
（存档 + 失效并进 C 规则），2.4 撤销（探针证明不成立）。下面是当时保留的两条记录：

- **2.4 新闻降级（entity_linker）——已撤销。** 2026-10-24 实测：`news_items` 逐日仍在进
  （10-19 629 / 10-20 571 / 10-21 689 / 10-22 292 / 10-23 202 条），但 7 天里只有 **55 个不同 code**，
  且每个 code 都是「我方按票去拉」（`post_close_news_review` 拉持仓∪活跃票 30 天）——
  它是**按票拉取的存储**，不是全市场新闻流。①堵的是 AI 评估段（`news_ai_assessment`
  最后一条 2026-10-14），不是新闻采集；②在 55 只票上做实体识别没有增量；
  ③P3.1 的新闻监控已经在用 `news_items.code`，不受 AI 断供影响。
  真正该做的是查 AI 评估为什么停（另立排查项），不是再加一条读同一份窄数据的链。

### 0.17 情绪—逻辑层（2026-10-24，采纳文章框架里可测的三样）

来源：operator 转来的一篇「逻辑—情绪」交易长文。整篇是主观交易框架，不可整体照搬；
按「可取证、可量化、可证伪」筛完，只采纳三样，其余列条件。

**一、采纳并落地**

1. **市场情绪周期仪表**（`monitor/market_regime.rs`，新）
   - 15:35 落 `limit_up_pool_daily`（涨停池快照：连板高度/封单额/炸板次数/首封时间/板块）
     与 `market_regime_daily`（涨停家数、最高连板、炸板数、跌停家数、昨日涨停今日溢价、五档阶段）。
   - 五档：冰点/修复/发酵/高潮/退潮。**阈值预注册、不按周调**：
     冰点 涨停<40；退潮 昨涨停溢价≤−1.5%（昨池≥40）或涨停数<昨池×0.6；
     高潮 涨停≥100 且最高连板≥6；发酵 涨停≥60；其余 修复。
   - 用途只有两个：高潮期压掉连板≥4 的高位追价、冰点期放宽门槛。**不参与选股排序。**
2. **买点分区**（`ticket_entry_proposal` / `ticket_auction_price`）
   - 连板 ≥4（`market_regime::EMOTION_STREAK`）视为情绪段：不给 ma 回踩价
     （日志 `emotion_phase=N`），竞价路径也只在非高潮期才给价；高潮期直接列「情绪高潮·不追」。
   - 依据不是文章的断言，而是我们自己的数：涨停次日触及 ma10 仅 15.4%；P01 三个连板提案 0/3 成交。
3. **逻辑档案最小版**（`ticket_lifecycle::record_logic` + `src/bin/ticket_logic.rs`）
   - 三字段：一句话逻辑 / 证伪条件 / 兑现节点；写 `ticket_event(kind='logic')`，同日幂等。
   - **不做强度打分**：没有同类事件的历史分布校准，分数只会自我说服。

**二、明确不采纳（附条件）**

| 项 | 为什么不 | 什么条件下再做 |
|---|---|---|
| 逻辑强度评分卡（强/中/弱） | 无历史 CAR 分布校准，等于拍脑袋 | 逻辑档案积累 ≥3 个月、每类事件 ≥30 条 |
| 产业链弹性排序 | `chain_relation_candidate` 产出 153/153 全 NULL | 产业链数据可用（公告/营收结构） |
| 公告全文 / 互动易抽取 | ExternalV1 有 Announcements 能力，Mac 侧未接线；AI 新闻评估自 2026-10-14 断供 | 公告 op 接线 + AI 通道恢复 |
| 分笔 / 竞价撤单 / 封单秒级 | 无对应 op | 对端提供逐笔或竞价明细 |
| 打板成交模型 | 依赖上一条 | 同上 |

**三、可证伪命题（4~6 周后回答）**

- 「强逻辑票更抗波动」：按逻辑档案是否有明确兑现节点分为两组，比较 D+3 回撤中位数。
- 「情绪高位的追价是负期望」：比较高潮期与冰点期新开票的 D+1 均值/可成交率。
- 两条都在周报口径内，样本量提示沿用 0.15 的 need_n。

### 0.16 建议归因扩面（2026-10-24 已完成）

- 背景：`advice_outcome_tracking` 原来只接 `T0Advice`（20 行 / 10-19~10-22），
  HoldingPlan 与入场提案的推送不进归因表 —— 只有一种建议在闭环，其余建议质量无数据。
- 实施：
  - `record_advice_push_simple`：`occurrence_identity = push_kind:date:code`，天然幂等；
  - 入场提案：`ticket_entry_proposal::propose_for_observing` 在 stage 推进成功后落
    `push_kind='EntryProposal'`（best-effort，失败只记 error 不挡提案）；
  - 持仓建议：`holding_plan::dispatch_candidate` 包一层，投递成功（含 AlreadyOwned 二次治理路径）
    后落 `push_kind='HoldingPlan'`；
  - 回填：把已有 37 条 `entry_proposed` 事件补成归因行（10-21 33 / 10-22 4），
    等 15:50 的 `backfill_advice_outcomes` 算 T+1/T+3。
- 现状（SQL）：`T0Advice` 20 行 + `EntryProposal` 37 行。
- 验证：`cargo check --lib --bin monitor` 0 error（该模块无单测，编译与 SQL 计数为证）。
- 边界：明日计划是整段推送、没有逐票 binding，不落归因；它的逐票价格以 `entry_proposed` 为准（已覆盖）。

### 0.15 方法论加固（2026-10-24 已完成：代码 + 单测 + 实数据 + 部署）

方案条目之外、但会让现有结论站不住的三件事，已按优先级全部落地：

1. **统计口径升级（周报）**：现在用「减等权市场」算超额、只给均值/胜率。实测：
   轮动 D+1 t=1.25、D+3 t=−0.67（均不显著）；D+3 原始 −2.04% 经 60 日 beta 调整后
   **alpha 均值 −0.03%、中位 −2.55%**（那 −2% 基本是 beta）；D+1 alpha 均值 +0.80%、中位 −0.33%。
   已改为 beta 调整 + bootstrap 置信区间 + 样本量提示（按实测 σ 重算：D+1 约需 315 个、D+3 约 1,396 个）。
2. **成交可行性**：37 个 `entry_proposed`，次日只有 19 个触及区间下沿、2 个只摸上半区、
   **16 个完全没碰到（43%）**。按「提案价必成交」算绩效会系统性高估；周报已同时给
   「可成交 n / 提案 n」（P01 0/3、轮动 16/27、新闻 1/2）。
3. **PIT（point-in-time）**：`board_ranking_daily` 有 trade_date，但 `board_member` **没有日期列**，
   每天覆盖 —— 回看历史「所属板块」用的是今天的成分，属前视。需要每日快照或 snapshot_date。

实施（2026-10-24 晚）：

- **1+2 周报（`monitor/ticket_weekly_report.rs`）**：
  - `beta_of`（60 日日收益对全市场等权回归，<30 天返回 None）；
  - `alpha_d1/alpha_d3 = 个股收益 − beta × 市场同期收益`；
  - `bootstrap_ci`（xorshift 固定种子 2000 次，95% 区间；n<5 不给）；
  - `need_n` = 7.85·σ²/1%（识别 1% 边际所需样本量）；
  - `fill_status`：解析 `entry_proposed` 摘要里的区间（`12.08-12.32｜…`），
    与次日最低价比 → 可成交 / 半触及 / 未触及；按来源统计「可成交 n/提案 n」；
  - 正文每个来源多一行 `alpha[a,b]｜可成交x/y`，页脚加口径与样本量提示。
- **3 PIT（`monitor/board_member.rs`）**：新增 `board_member_snapshot`（PK board_code+instrument_code+trade_date），
  `build_from_ranking` 每次重建后按当日快照（先删后插，同日可重入）；
  另给 `boards_as_of(code, date)` 做 PIT 查询（取 ≤ 该日的最近一份快照）。
  日志新增 `pit_snapshot=` 字段。
- 验证：`cargo check --lib --bin monitor` 0 error；`cargo test --lib ticket_weekly_report` **6 passed**
  （新增 parse_zone / bootstrap 确定性 / need_n 单调 3 个）。
- **实测（2026-10-24 20:11，`ticket_weekly_report --date 2026-10-23`）**：

  | 入口 | n | 原始均值 | alpha（95% CI） | 可成交/提案 |
  |---|---|---|---|---|
  | P01 | 7 | +5.35% | +5.18% [-1.2, +11.2] | **0/3**（3 个提案次日全部没回踩到区间） |
  | 持仓 | 1 | +1.64% | +1.84%（n<5） | 无提案 |
  | 轮动 | 31 | +1.18% | +0.52% [-1.1, +2.5] | 16/27（59%，半触及 1、未触及 10） |
  | 新闻 | 2 | -4.01% | -3.81%（n<5） | 1/2 |

  样本量：D+1 n=41（识别 1% 边际约需 **315**）；D+3 n=34（约需 **1,396**）。
- 结论（这次升级直接改变了读后感）：
  1. **P01 的全场最高 alpha 建立在 3 个一次都没成交的提案上** —— 收益不可实现；
     之前「P01 +7.48% 超额」的结论作废，因为它没算「能不能买到」。
  2. 轮动 alpha +0.52%、区间跨 0，且只有 59% 的提案可成交 —— 目前不能判定有优势。
  3. 新闻/持仓样本 <5，不给区间，也不参与排序。
- 部署：monitor 20:03 重启（PID 3518），PIT 快照从下一个交易日起逐日积累（历史日无快照，回看仍不可用）。

后续（成本模型、多重检验校正、杀死规则、生存分析定持有期）写在分析记录里，暂不排期。

### 批 3 预算层（Q3=30%）— **已完成（2026-10-24，口径 C）**

**3.1 周预算状态**：本周已用 = 本周新增持仓成本（快照 `position_opened` 对应
quantity × snapshot cost_price 求和）；预算 = 总资产（user_account_summary，缺则
最近 real_account_snapshot）× 30%；余量 = 预算 − 已用。

**3.2 集中度**：单板块本周新增 ≤ 15%（预算一半）；超限票在明日计划标「板块集中度高·排队」。

**3.3 排序花钱**：候选按 priority 分数降序，逐票标「建议顺序 / 占用预算 / 剩余预算」；
超预算标「排队」——**不拦截**。

**3.4 状态（2026-10-24）：3.1/3.2/3.3 已完成，口径 C（两源取 max）。**

- 3.1 `monitor/weekly_budget.rs`：`used = max(快照差分, 台账买入)`；
  快照差分 = 本周初快照 → 当前快照逐票 `max(0, 数量差) × 成本价`；
  台账 = 本周 `trades.direction='buy'` ∪ `stock_position.buy_date` 本周，两本台账取较大者；
  预算 = 最近账户总资产 × 30%。无总资产/无快照时返回 Err，正文只写「不可用」，不猜数。
- 3.2 板块集中度：单板块本周新增上限 = 总资产 × 15%；超限的候选标
  「⏸ 板块集中度高/超预算·排队」并挪到候选末尾（只标注与排序，不挡买入）。
- 3.3 排序花钱：先按 priority 分数排序，再逐票标「占用预算 X（本周剩余 Y）」。
- 实测（2026-10-24 19:25，`tomorrow_plan --date 2026-10-23`，与 monitor 16:00 同一函数）：
  正文出现 `💰 本周预算：已用 6395 / 预算 15483（台账）｜剩余 9088；单板块上限 7742`，
  候选逐票 `占用预算 155（本周剩余 8933）`、`… 8778`（逐票扣减生效）。
- 口径发现：`已用` 走的是台账而不是快照 —— 因为 603915 是**周内开仓又平仓**
  （10-20 买 500 股 @12.79，10-21 卖出），当前快照里已经没有它，
  快照差分（当前 vs 周初）天然看不到这种票；台账（`stock_position`）记着这笔 6,395。
  两源取 max 正好覆盖这个缺口，这也是选 C 而不是单选快照的原因。
- 待验证：下周有新的买入/加仓时再看一次头部三个数字是否与手工算的一致。
方案写「快照 `position_opened` 对应 quantity × 快照 cost_price」，但 `position_opened`
事件只在相邻两份快照的差量里产生，跨周的第一份快照没有基线；用
`trade_ledger` 的推断买入又是另一套口径（BR-215 允许它缺）。两个口径对不上时
预算会算错，而预算层只标注不拦截——错标注比没有标注更误导。先定口径，再写代码。

### 批 4 复盘归因（2026-10-23：4.1/4.2 完成）

**4.1 perf_log 口径修正（修 B.11）— 已完成（2026-10-23）**：基准价按 source 分——`p01_preopen` → open_date
**开盘价**（当日可买）；其余 → open_date 收盘价。

**4.2 基准对照 — 已完成（2026-10-23）**：批次胜率旁加「全市场等权同日收益」；样本 <800 标「基准不可信」。

**4.3 入口归因周报（拓 5.1 + 5.2）**：**周五 17:00** 聚合按 source × D+1/D+3
胜率/均值/超额；亏损票条件对照附后；push_wechat 简化版（报告整理简化后推送）。

**4.4 归档**：周报同时写 `data/perf_log/<date>_weekly.txt`。

**4.5 实施记录（4.1~4.4 全部完成）**

- 4.1 已完成：`watch_pool_perf::render` 基准价按 source 分——`p01_preopen` 取
  `open_date` 开盘价（09:00 开票、当日可买），其余取收盘价；来源扩到
  `board_rotation / news_catalyst / p01_preopen / money_flow / holding`。
- 4.2 已完成：批次汇总每个窗口多一列「D+N 市场」= 同日全市场等权收益 + 样本数；
  样本 < 800 标「不可信」（当前日线覆盖只有几十只，这一列会如实显示不可信）。
- 4.3/4.4 已完成（`feba9a345`，2026-10-24）：`ticket_weekly_report` 周五 17:00 推送 +
  归档 `data/perf_log/<date>_weekly.txt`（归档文件兼判重 marker）；同日修
  `no_base_price`（无基准价的票计入分母并单列，`b4d761aae`）。
  10-23 终版实测见 0.11（41 只、D+1 全可算、超额列出真数）。

### 批 5 探源

**5.1 商品行情源 — 已完成（2026-10-24）**：`monitor/commodity_price.rs` +
`commodity_price_daily(code, trade_date)` / `commodity_symbol_map` 两张表；
16:10 日更（新浪 `hq.sinajs.cn`，GBK + Referer，内盘取字段 8、外盘取字段 1）；
空报价（动力煤 `nf_ZC0`）不写行、日志记「无源」，不补 0。9 个品种：
螺纹钢/铁矿石/铜/铝/焦炭/黄金/纽约黄金/纽约原油/动力煤。

**5.2 成交偏差（拓 3.2）— 脚本完成，样本待数据（2026-10-24）**：先做离线分析（entry_proposed 区间 vs 快照 cost_price
偏差分布），口径确认后再上报表。

**5.3 探源结果（2026-10-24，实测）**

5.1 商品行情源：**可用**。新浪内盘期货连续合约从 Mac 直连返回真实价格：

```text
nf_RB0 螺纹钢连续 3042.000   nf_I0 铁矿石连续 670.500
nf_CU0 铜连续    108420.000  nf_AL0 铝连续    23575.000
nf_J0  焦炭连续   1931.500   nf_ZC0 动力煤    空（合约无报价）
hf_CL  纽约原油   103.156    hf_GC  纽约黄金   4006.366
```

- 覆盖 `chain_relation_candidate` 的高频品种：钢材→RB、铜→CU、电解铝→AL、
  黄金→GC/AU、天然气→外盘（无内盘对应）、动力煤→**无报价**；
- 电力/纸张/医药中间体/电子元器件这类**没有期货合约**，只能找现货指数（生意社/百川），
  HTML 抓取脆弱，先不做；
- 已落地（2026-10-24）：表 `commodity_price_daily` + `commodity_symbol_map`，
  16:10 日更，实测 8/9 落库（ZC 动力煤无报价 → 记 missing，不补 0）。

5.2 成交偏差：**脚本可用，样本为 0**（`scripts/analyze_entry_deviation.py`）。

```text
entry_proposed 事件 37 条（10-21 33 条 / 10-22 4 条）
最新持仓快照 2026-10-22T23:35+08:00
可测样本 0：区间内 0 / 低于下沿 0 / 高于上沿 0
未纳入：老仓 0 / 提案后快照里没有该票 37
```

结论：**10-21 的 33 个提案，到 10-22 收盘为止一个都没进快照** —— 也就是
「提案给的价位」与「实际操作」这两组数据至今零交集。这不是脚本问题：
10-23 没有导入快照，最后一根快照是 10-22 23:35。
下一步：等下一份快照导入后重跑，才能谈「给价偏高/偏低」；在此之前不上报表。

### 跨端依赖（Windows / ExternalV1，2026-10-22 路由盘点）

外发文档：`docs/handoff-windows-externalv1-20261022.md`（→ 对端回执
`…-response.md` → 我方答复 `…-macreply.md`）。

**对端回执要点（2026-10-22 15:40–15:56 mTLS 实测）：**

- **P0（新增，比原第 1 项紧急）**：push2.eastmoney.com 家族被源出口 IP（116.237.144.102）
  端点级拦截，自 10-21 20:38 起。影响 BoardConstituents(Eastmoney) / BoardFlows(f3/f62) /
  MarketRankings / FundFlow 分钟线 / BoardMemberships(Eastmoney)。实测我们 10-22 的
  f62 榜落库 **0 行**，f3 新浪臂 175 行正常。对端三选一（等/换 IP/IPv6），我们选等。
  **原判断「板块榜 f3/f62 均已通」作废。**
- 原第 1 项（5 个板块失败）**责任在我们**：这 5 个板块只有新浪码 `gn_*`、无 BK 映射，
  我们的请求按设计回退到 `tdx:industry:<名>`，TDX 两个目录里没有这些名字。
  修正：只有 `BK…` 码的板块走 Eastmoney 臂，`gn_*` 不再回退 TDX。
- 第 2 项 no_last_traded_price：对端 63d488c 已于 10-22 09:00 上线并按契约发码
  （消息形如 `no last-traded price … N instrument(s): codes`，retryable=false）；
  我们 09:00 后日志仍 0 次——**通道归属待确认**（我们行情走本机桥，可能不是直连 ExternalV1）。
- 第 3 项 typed instruments：字段 12 可用但需对端 Gate A。**operator 拍板 = 要**，
  请对端走 Gate A 增加 `repeated string instruments = 12`；字段上线前我们维持二分隔离，
  不另做文案解析。字段上线后：解析 instruments → 剔除缺价码 → 重试（调用量 2N → 2）。
  **Gate A 已拍（2026-10-22）**：D1a / D2a / D3a / D4a / D5a，附三条补充要求
  （顶层字段=最终失败臂列表、交付附 Gate C 真实样本、文案逐字节不变）——
  见 `docs/handoff-windows-externalv1-20261022-gatea-decision.md`。
  交付后我方动作：更新 vendored proto 并重生成客户端 → Gate C 样本验证解码 →
  切换为列表剔除。
- 第 4 项量比/成交额：`amount`（当日累计成交额）已在每条 quote 里；`volume_ratio` 仅竞价
  记录有。1.4 的量能条件改用「amount vs 5 日均额」，不追新字段。
- 第 5 项 HistoricalBars：根因是对端 Tencent 解码器不接受除权日第 7 元素（分红对象）；
  已修未部署。**我们的日线走本机桥**，需确认桥是否共用同一 crate；另：带 start/end 的
  请求会被 Tencent 臂整体拒绝，桥需改为「省略日期 + limit」。

真需要对端的（更新后）：
1. P0 恢复（等待）+ 恢复后按 BK 清单回记录数。
2. 本机桥 RealtimeQuotes/HistoricalBars 的通道归属答复（转发 or 桥内实现）。
3. `no_last_traded_price` 消息格式视为合同承诺（已答应）。

**不是对端问题的（明确排除）**：个股新闻断供（news_items 每日 570~690 条在进，
AI 评估 Mac 侧断）、公告通道未接线（Mac 侧）、竞价 op 61/涨停池已通。

## 十一、专家级证据与验证方案（2026-10-26 新增）

> 本节回答的不是“系统为什么给出这个数”，而是“凭什么相信这个数”。
> 前者是代码路径归因，后者需要原始素材、独立复算和样本外结果。两者不能互相代替。
> 状态：待实施；不改变现有选股规则、不自动交易、不新增 schema 列。

### 11.1 触发案例：华瓷股份(001216)

2026-10-26 09:25 的推送原文：

```text
001216 华瓷股份 竞价 26.60（-5.41%）→ 买价 26.60〔低开博弈区〕
```

同一交易日可核对的事实：

| 时间 | 事实 | 证据 |
|---|---|---|
| 09:00 | P01 推送 3 只“样本观察”，华瓷为第 3 只；分类“MLCC粉体+氧化锆微珠+日用陶瓷” | `data/push_log/2026-10-26/` 当日归档；`ticket_lifecycle` #69 |
| 09:25 | 竞价买价任务 `emotion=15 quoted=14 skipped_high=1 skipped_phase=0` | stderr `[竞价买价]` 行 |
| 09:39 | 另一条盘中信号链：`共振=-96 建议=回避/卖出` | stderr `[信号融合]` 行 |
| 09:45 | HoldingPlan 给“加仓观察”，现价 25.31，成本 26.61，500 股，浮亏约 -4.9% | `durable_delivery` 当日 HoldingPlan 归档 |
| 09:25 时只读查库 | `limit_up_pool_daily` / `market_regime_daily` 两张表不存在 | 运行根 `stock_analysis.db` `sqlite_master` |
| 台账 | ticket #69 note 写 `streak=4`、推荐价 28.12 | `ticket_lifecycle` / `ticket_event` |
| 原始日线 | 10/19 +10.00%、10/20 -5.76%、10/21 +10.00%、10/22 +1.43%、10/23 +10.02% | `stock_daily` |

注：`market_regime` 两表是 2026-10-24 才加入的盘后表，10/26 09:25 前还没有经历过一个交易日的 15:35 写入；
10/26 15:35 之后已首次写入（1 行市场阶段、55 行涨停池），表不存在不等于代码没上线；
但 `streak_on` 只查当天行，09:25 的结构问题仍然成立。

最后一行说明：**上游字段 `streak=4` 不能直接当作“四连板”事实**，必须先核对源字段口径。
本次现有证据只能达到下文 L1（系统日志 + 台账 + 已接纳行情），没有达到 L2/L3，
因此不能回答“财报不佳是否应改变这个买价”。

### 11.2 目标与边界

目标：

1. 每一个带价格的 ticket 决策都有可追溯的证据包，覆盖“选入理由、定价依据、风险/基本面、持仓上下文”四层。
2. 证据缺失必须显式写“缺失/未核实”，不能用 0、空串或“系统默认”代替。
3. 原始行情、原始涨停池字段、公告/财报原文、账户快照至少各有一条独立来源；单靠推送正文不算。
4. 每一条可执行价格都能被独立脚本从原始素材重算，且结果可归档、可复核。
5. 推荐效果用预先登记的样本外结果衡量，不用单个案例证明规则正确。

不做：

- 不把财报打分塞进选股排序（沿用 8.5 拓 6：财报只做排雷/归因，不进选票打分）。
- 不自动调参、不自动交易、不根据单日结果关闭规则。
- 不因缺少数据而编造财务数字、资金流、竞价盘口或关联公司。
- 不新增 `ticket_lifecycle` 列；新增状态优先用 `ticket_event` 或文件归档（铁律 26）。

### 11.3 证据分级（本方案统一口径）

| 等级 | 内容 | 能证明什么 | 不能证明什么 |
|---|---|---|---|
| L0 | 推送正文、系统摘要 | 系统当时这样说了 | 数据是否真实、判断是否正确 |
| L1 | L0 + 原始行情/涨停池 batch id、source binding、确定性回放 | 系统当时看到了什么、如何算出该价 | 财报是否真实、外部世界是否认同 |
| L2 | L1 + 公司公告/财报原文/完整新闻原文 | 公司披露了什么、信息来源是什么 | 两家数据源是否一致、规则是否有效 |
| L3 | L2 + 第二独立来源逐字段核对 | 关键事实不是单一供应商错误 | 未来收益是否为正 |
| L4 | L3 + 预先登记的样本外结果（含成本、可成交率、对照组） | 规则在历史样本外是否有稳定优势 | 未来一定盈利、单票一定正确 |

华瓷本次：**L1**。L2 未做，L3 未做，L4 未做。
`market_regime` 高位门未生效的排查结论属于 L1 机制证据，不等于“财报差的票不能买”。

### 11.4 工作项与落点

| 编号 | 优先级 | 工作项 | 主要落点 | 产出 |
|---|---|---|---|---|
| 6.1 | P0 | 09:25 高位门修复与 streak 口径 | `market_regime.rs`、`ticket_auction_price.rs`、`main.rs` | 可解释的高位门，不再静默按 0 处理 |
| 6.2 | P0 | 原始字段语义探针 | `grpc_bundle_probe` / 新 `limit_pool_probe` | `streak` 等字段的数据字典 |
| 6.3 | P1 | ticket 证据包 | 新 `ticket_evidence.rs`、`ticket_event`、文件归档 | 每次决策的 L1 JSON + 摘要 |
| 6.4 | P1 | 持仓上下文 | `portfolio` / 快照 / 竞价输出 | “新买/加仓”与仓位风险可见 |
| 6.5 | P1 | 公告原文接线 | `EventCalendarGateway::market_announcements` | 公告标题/日期/链接/来源哈希 |
| 6.6 | P1 | 结构化财务事实 | `CompanyDataGateway::financial_statements` | 原始报表行、报告期、公告日 |
| 6.7 | P1 | 原始竞价归档 | `auction_watch` / `auction_watch_loop` | 每日可重放的竞价原始行 |
| 6.8 | P2 | 条件收益与样本外评估 | 新 `scripts/ticket_expert_eval.py` | 含成本、对照组、置信区间的报告 |
| 6.9 | P2 | 独立审计脚本 | 新 `scripts/ticket_evidence_audit.py` | 每日 PASS/PARTIAL/FAIL |
| 6.10 | P1 | 输出语义与冲突披露 | `ticket_auction_price` / `p01` / HoldingPlan 渲染 | 不再把“参考价”写成“买价” |

#### 6.1 P0：09:25 高位门修复与 streak 口径

**已确认的机制问题**

`ticket_auction_price::build` 的高位过滤：

```text
streak >= EMOTION_STREAK && phase == Some(Climax) -> skipped_phase
```

但 `streak_on(as_of=today)` 只查 `limit_up_pool_daily.trade_date = today`，而该表由
15:35 的盘后任务写入；09:25 时当日行必然不存在。只读查库时该表本身也不存在。
`streak_on` / `phase_on` 查询失败返回 `0` / `None`，于是本次 `skipped_phase=0`，
并不是“系统判断它不属于高位”。

**动作**

1. `market_regime::ensure_schema` 在 monitor 启动时也执行一次；不允许只在 15:35 首次建表。
2. `streak_on` 改为取 `trade_date <= as_of ORDER BY trade_date DESC LIMIT 1`，返回
   `Option<u32>`；无数据返回 `None`，不再把未知压成 0。
3. `ticket_auction_price` 分别记录 `streak`、`streak_source_date`、`phase`、
   `phase_source_date`；未知时在正文/证据包写“高位状态未核实”，不得写成“已检查”。
4. 保留现有语义：只有 `phase == Climax` 且 `streak >= 4` 才跳过；其他阶段继续给价。
   是否“未知即不报价”是产品决策，见 11.6 D4；默认先只标注，不拦截。
5. P01 的 `streak` 台账字段仍保留，但必须先经 6.2 探针确认语义后才能展示为“连板”。

**验证**

- `cargo test --lib market_regime`、`cargo test --lib ticket_auction_price`：
  无当日行、有前一日行时取前值；无表时返回 None；Climax + 4 板跳过；非 Climax 不跳过。
- 连续 3 个交易日日志出现 `streak_source_date=`、`phase_source_date=`、`skipped_phase=`，
  且每次跳过都能回指到一条已知日期的快照。
- 华瓷案例回放：至少输出“streak 来源/是否未知”，不能再出现无法解释的 `skipped_phase=0`。

**做不到**

只修“读取时点”和“未知标记”，不修上游 `streak` 的口径；不保证高位门从此一定拦截，
因为是否拦截还取决于市场阶段是否被判定为高潮。

#### 6.2 P0：原始字段语义探针

**目的**：把 `LimitPools` 原始响应中的 `streak / price / sealed_amount / break_count /
first_seal_at / board_name` 与 `stock_daily` 原始日线逐票对照，确认“连板”的确切含义。

**动作**

1. 扩展 `src/bin/grpc_bundle_probe.rs` 或新增 `src/bin/limit_pool_probe.rs`：
   对指定交易日、指定 code 打印原始 `LimitPoolEntry` 全字段 + 该票最近 10 根日线。
2. 对 2026-10-23 的 3 只 P01 head 做逐票核对，至少包括 001216、603278、002724。
3. 把结论写入 `docs/data-dictionary/limit-pool-fields.md`（新建；若无该目录则写入
   `docs/data-dictionary.md`）：字段名、源类型、样例、是否等于连续涨停、缺失含义。
4. 在未确认前，所有用户可见文案把 `streak` 写成“涨停池高度字段”，不写“四连板”。

**实测起点**

001216 的 `streak=4` 与 10/19~10/23 原始日线不一致（中间有 -5.76% 和 +1.43% 两根），
因此上游极可能是“近 N 日涨停次数/区间高度”而不是连续涨停。这个判断必须先由原始响应确认，
不能只看台账就定案。

**验收**

- 探针输出保存到 `data/ticket_evidence/probes/<date>-limit-pool.json`；
- 每个 P01 head 都有“原始 streak / 日线重算值 / 差异原因”三列；
- 数据字典里不再有“连板”歧义词；文末写明未核对的字段。

#### 6.3 P1：每次决策的 ticket 证据包

**设计**

新增 `src/monitor/ticket_evidence.rs`，不新增数据库列。每次关键决策写两份：

1. `ticket_event(kind='evidence_bundle')`，summary 只放
   `path|sha256|level=L1|missing=...`，便于按 ticket 检索；
2. 文件 `data/ticket_evidence/<date>/<code>-<occurrence>.json`，保存完整证据。

证据包最小字段：

```json
{
  "schema_version": "ticket-evidence-v1",
  "business_date": "2026-10-26",
  "code": "001216",
  "ticket_id": 69,
  "captured_at": "...",
  "level": "L1",
  "selection": {
    "source": "p01_preopen",
    "concept": "MLCC粉体+氧化锆微珠+日用陶瓷",
    "limit_pool_batch_id": "...",
    "streak_raw": 4,
    "recommend_price_raw": 28.12,
    "news": [{"title": "...", "source_name": "...", "published_at": "...", "canonical_url": null}]
  },
  "pricing": {
    "auction_batch_id": "...",
    "auction_source_at": "...",
    "auction_price": 26.60,
    "auction_pct": -5.41,
    "tier": "bargain",
    "quoted_price": 26.60,
    "streak": null,
    "streak_source_date": null,
    "phase": null,
    "phase_source_date": null
  },
  "portfolio": {
    "position_quantity": 500,
    "cost_price": 26.61,
    "market_value": null,
    "weight_pct": null,
    "source": "user_confirmed_snapshot"
  },
  "fundamentals": {
    "status": "unavailable",
    "reason": "financial_statements_not_fetched"
  },
  "missing": ["official_filing", "independent_financial_source", "raw_auction_depth"],
  "source_hashes": {}
}
```

**接入点**

- P01 开票后：`p01.rs::record_p01_tickets`；
- 09:25 竞价买价：`ticket_auction_price::build` 返回前或 `auction_watch_loop` 推送前；
- 盘中/持仓动作：后续接入 HoldingPlan 的 source binding，先做 P01 + 09:25 两条。
- 所有字段必须带 `source` / `observed_at` / `batch_id` / `sha256`（有则填，无则 `null` 并进 missing）。

**验收**

- 任取一个 ticket，能从 `/data/ticket_evidence/<date>/` 还原当时的选入、定价、持仓、缺失项；
- `sha256` 与文件内容一致；重放脚本能算出同一个 `quoted_price`；
- 一条证据缺失一定在 `missing` 中出现，不允许空值静默通过。

#### 6.4 P1：持仓上下文（先看账户，再看买价）

**原因**：华瓷案例中，09:45 快照已有 500 股、成本 26.61；26.60 不是“新买一只票”，
而是对已浮亏仓位继续加仓。只给单票买价，等于隐藏了真实风险。

**动作**

1. 读取已确认快照/当前持仓（`portfolio::load_positions()` 及 `user_position_snapshot`），
   在证据包里写 `position_quantity / cost_price / pnl_pct / weight_pct / available_quantity`。
2. 09:25 推送增加一行：
   `持仓：已有 500 股，成本 26.61，浮亏 -4.9%（本次为加仓观察，不是新买入）`；
   无持仓时明确写 `持仓：无`，不能省略。
3. 读取 `weekly_budget` 的剩余预算和单板块集中度，写入证据包；正文只标“预算占用/排队”，
   不硬拦截（沿用 D3）。
4. 找不到确认快照时写 `portfolio.status=unavailable` 并说明原因，不用成本 0 或数量 0 代替。

**验收**

- 用华瓷 10/26 快照做 fixture，输出必须含 `已有 500 股/成本 26.61`；
- 无持仓的票不得出现“加仓”字样；
- 金额、数量、成本与快照逐字段相等。

#### 6.5 P1：公告原文接线（L2 的第一步）

现有 `EventCalendarGateway::market_announcements(date, limit)` 已经返回
`EventAnnouncement { announcement_id, code, category, title, published_at, canonical_url }`，
但当前只服务新闻告警，不写 ticket 证据包。该通道是 CNINFO 聚合，不是交易所原文全文。

**动作**

1. 每日对活跃 ticket 的 code 过滤 `EventAnnouncement`，把命中项写
   `ticket_event(kind='filing')` + 证据包 `filings[]`。
2. 使用 `canonical_url` 直接回链原文；不把标题改写成“利好/利空”。
3. 若公告通道失败，写 `filings.status=unavailable` 和 reason；F10 关键词只作为
   `risk_flag` 的过渡来源，不冒充公告原文。
4. 对“财报差”的判断，必须优先读原文/结构化报表；聚合标题只能作为线索。

**验收**

- 连续 3 个交易日活跃票的公告覆盖数、命中数、失败原因均可见；
- 一条已知公告能用 `announcement_id + canonical_url` 回查；
- 不在证据包中出现无来源的“重大利好/利空”结论。

**做不到**

`MarketAnnouncements` 是当日全市场分页，limit 有上限；不能保证覆盖所有历史公告。
历史公告全文需要另建下载/解析链，先列为后续项，不在本批承诺。

#### 6.6 P1：结构化财务事实（只做证据，不做选股打分）

现有 `CompanyDataGateway::financial_statements(codes, kind)` 走
`FinancialStatements`，返回 `FinancialStatement { report_period, announced_on, lines, evidence }`；
原始行有 `key / source_label / value / unit`，缺失保持 `None`（BR-222）。

**动作**

1. 对 P01/持仓活跃票拉取资产负债表、利润表、现金流量表；证据包只存原始行和报告期，
   不在拉取层做“好坏”结论。
2. 新增 CLI（建议 `src/bin/ticket_fundamentals.rs`）生成一份规范化摘要：
   - 报告期、公告日、币种、数据源、batch id；
   - 营收/净利润/经营现金流、应收、存货、负债等**实际存在的行**；
   - `missing_lines[]` 与 `unavailable_reason`。
3. 只计算源数据足够且定义明确的指标：营收同比、净利润同比、OCF/净利润、应收/营收、
   存货周转、资产负债率、毛利率；任一输入缺失则整项标 `unavailable`，不插值。
4. 第二独立来源（Wind/Choice/券商导出或另一供应商）先做探源；当前
   `FINANCIAL_STATEMENT_PROVIDER_ORDER` 只有 Sina，不能自称“双源核对”。

**验收**

- 华瓷能取到 2026 三季报或明确写 `report_not_available`；
- 每个数字带 `report_period + announced_on + source + batch_id`；
- 同一指标在第二个来源出现差异时，输出两值、差异和以哪个为准的理由，禁止静默取平均。

#### 6.7 P1：原始竞价归档（为以后独立复算）

现在的 09:25 推送只保存渲染正文；`AuctionRow` 没有 batch id / source_at / observed_at，
事后无法从原始行重算 26.60。

**动作**

1. 扩展 `AuctionRow` 或在 `auction_watch::observe` 内保留 `GatewayBatch` 的 evidence；
2. 每日 09:25 成功后写 `data/auction_raw/<date>.json`，每行至少：
   `code / name / auction_price / auction_pct / auction_volume_ratio / provider /
   source_at / observed_at / batch_id`；
3. 写文件成功再写 `data/auction_price/<date>` marker；失败重试，不能只写 marker；
4. 回放工具读取原始文件，重新执行 `tier_for` / `quote_price`，必须得到同一价格。

**验收**

- 华瓷 10/26 原始文件存在，回放得到 26.60 / Bargain；
- `source_at` 与推送中 09:25 的竞价时刻一致；
- 连续 3 个交易日原始文件行数等于当日 active+持仓报价数（缺失单独计数）。

**边界**

op 61 提供的是竞价终态报价，不是完整逐笔/盘口深度；无法据此验证成交概率和撤单，
只能验证“系统拿到的竞价价是什么”。完整盘口需要新的数据源，见 11.6。

**2026-11-03 状态**：已实现 `AuctionRow` 证据字段和 `write_raw`
（`data/auction_raw/<date>.json`），主循环在推送前写原始文件，失败重试；
`source_at` 仍按 op61 合同为 null，不伪造。待 2026-11-04 09:25 用真实回执
验收行数、批次证据和可复算价格。

**2026-11-04 补充**：新增只读 `scripts/auction_raw_replay.py`，从
`data/auction_raw/<date>.json` 重算 `tier_for`/`quote_price`，支持
`--code --expect-tier --expect-price` 断言；已用 001216/26.60/Bargain
样本验证。真实文件仍待下一个交易日 09:25 生成。

**2026-11-12 复放**：5 个原始文件全部可解析、无 excluded 行：
11-06 rows=138、11-09 rows=138、11-10 rows=66、11-11 rows=59、
11-12 rows=47；无报价行 11-06=5、11-09=1、11-10=4、11-11=4、11-12=2
（`SkipHigh` 或价格非正）。11-03~11-05 仍无原始文件，不能事后补造。
同日只读比对（`scripts/ticket_auction_raw_gap.py`）：11-12 原始 47 行，
活跃 ticket 68 个，缺 21 个；其中 19 个 `regime=trend`，不属于 09:25
情绪竞价报价池，属预期；2 个 `regime=emotion`（000995、600853）对应
当日 marker `emotion=21 quoted=19 skipped_high=2`，即高开超过 6% 被跳过，
不是原始文件丢行。6.7 行数对账剩余项只剩 11-03~05 历史文件缺失。

#### 6.8 P2：条件收益与样本外评估

**目的**：回答“财报差的低开情绪票是否更差”“26.60 这类价位是否有正期望”，
而不是用华瓷一只票的涨跌下结论。

**预先登记（必须先写后跑）**

新建 `data/research/ticket_expert/2026-10-26-preregistration.json`，至少写：

- 研究问题与方向（例如“财务质量差的低开组 D+1 均值更低”）；
- 样本定义：涨停次日、竞价/开盘低开 >2%、剔除停牌/ST/无法成交；
- 分组：财务质量（OCF/净利润、净利润同比、应计项）、是否有底仓、streak 口径、市场阶段；
- 主要指标：D+1/D+3 收盘收益、相对行业/市场超额、最大回撤、可成交率；
- 成本：双边 0.2% 作为基准，另做 0.1%/0.3% 敏感性；
- 样本切分：按时间前 60% 训练、后 40% 验证，或 walk-forward；
- 最小样本量与“不结论”阈值；
- 文件 sha256 与生成时间。

**脚本**

`scripts/ticket_expert_eval.py`（只读 `stock_analysis.db` + 证据包）：
1. 用 `stock_daily` 原始日线构造事件样本，严格按公告日/交易日做 PIT；
2. 同一交易日、同行业或同市值组做对照；
3. 输出均值、中位数、胜率、bootstrap 95% CI、可成交率、最大回撤；
4. 按财务质量分组做交互检验，报告样本量；n 不足时只写“样本不足，不结论”；
5. 结果写 `data/research/ticket_expert/<date>-report.json` + Markdown 摘要。

**验收**

- 预登记文件先于结果文件存在且 hash 可查；
- 报告中每个结论都有 n、区间、成本假设和对照组；
- 样本外区间不参与调参；如果规则是在全样本上选的，明确标“探索性，不是验证”。

**边界**

历史竞价数据此前没有落库，6.7 只能从上线日起积累；在积累足够前，历史回测用
开盘价近似竞价价，报告必须标注“近似，不是真实竞价成交”。

#### 6.9 P2：独立审计与第三方可复现

新增 `scripts/ticket_evidence_audit.py`，只读运行，不写生产库。检查项：

1. 每个 P01/09:25/HoldingPlan 决策是否都有证据包；
2. 每份证据包是否有 `source/batch_id/observed_at/sha256`，是否存在未来时间；
3. 用原始竞价文件重算 `quoted_price`，与推送正文一致；
4. 原始涨停池字段与数据字典一致；`streak` 语义未确认时标 `UNVERIFIED`；
5. 结构化财务事实是否能回链到报告期/公告日；第二来源缺失时标 `SINGLE_SOURCE`；
6. 记录冲突：同一票同日出现“加仓”与“回避/卖出”时必须列出，不得只保留一条。

输出 `data/audit/ticket_evidence/<date>.json`，状态 `PASS / PARTIAL / FAIL`，
并打印每个失败项的修复入口。第三方只需数据库只读副本 + `data/ticket_evidence` +
`data/auction_raw` + 脚本即可复算。

**2026-11-12 统一入口**：新增 `scripts/ticket_audit_all.py`，把 6.9 决策包审计
与可选 WP6 包审计串成一个只读入口，不复制两套规则；无 WP6 包时明确 SKIP。
11-12 实跑：65 个决策包 PASS，WP6 SKIP，`RESULT: PASS`。
同日决策覆盖：P01 `1/1` 有包；`board_rotation` 25 个决策无证据包，
按当前 6.3 范围明确标为“其他来源无包”，不伪装成 PASS 覆盖。

**验收**

- 连续 3 个交易日 `PARTIAL/FAIL` 项有明确原因，不允许“没检查”；
- 任何 `PASS` 必须能从原始文件复算出同一结论；
- 审计脚本不依赖主进程内部状态。

#### 6.10 P1：输出语义与冲突披露

现有文案把所有档位都叫“买价”，但实际含义不同：

- 09:00 P01 是“样本观察”，不是推荐买入；
- 09:25 是情绪型竞价参考，不是成交承诺；
- 09:45 HoldingPlan 是持仓动作建议，不是新买入。

**动作**

1. `ticket_auction_price::PriceLine::render` 把“买价”改为：
   `竞价参考价`；无原始行情/证据包时写 `参考价（证据不足）`，不写“买价”。
2. 有底仓时前缀 `持仓加仓参考`；无底仓才可写 `新买入参考`。
3. 同日出现 `signal_fusion` 负分或 `risk_flag` 时，证据包和正文加一行：
   `⚠ 冲突/风险：...`，不能静默省略。
4. P01 标题保持“样本观察”，不改成“推荐”；如果未来要升级为推荐，必须先达到 L2+
   并由 operator 拍板，不能在代码里偷偷改词。

**验收**

- 华瓷回放正文出现“竞价参考价 26.60 / 低开博弈区 / 已有 500 股 / 高位状态未核实”；
- 无证据时不得出现“买价/建议买入”；
- render 单测覆盖“有底仓/无底仓/冲突/证据不足”四种情况。

**2026-11-10 实施（未启用开关）**：`PriceLine` 增加 `position:
PositionContext{Held,NoPosition,Unknown}` 与 `risk_note`；参考价正文前缀
`持仓加仓参考｜ / 新买入参考｜ / 持仓未知｜`；`risk_flag` 取最近 5 日
（`ticket_event`），正文追加 `⚠ 风险提示：…`，与参考价同时存在时追加
`｜冲突：风险提示与参考价同时存在`；legacy 文案不变。证据包
`pricing.risk_note` 同步落盘。`signal_fusion` 分值只在盘中告警链路内存计算、
未落库，本轮不参与冲突判定，避免伪造。单测覆盖有底仓/无底仓/持仓未知/有价冲突/
无价仍披露/legacy 不新增风险行。开关关闭时，09:25 仍生成一份参考语义
正文写 `[6.10-shadow]` 日志（不推送），用于切换前逐日对照。
仍未做：`push_templates` 的「低吸参考」等模板矩阵逐项验收。
2026-11-14 复查：11-13 的 12 条 `candidate_triggered` 缺「参考区间/非自动买入」
是 `81a4ee4be`（11-13）修复前的旧消息；当前 `ticket_entry_trigger` 模板与测试
已含这两项，11-14 文案审计无同类告警。6.10 剩余的是逐模板矩阵，不是这条。
2026-11-12 已在运行根 `.env` 设 `TICKET_OUTPUT_CONTRACT=1`，随 15:05
重启启用参考语义；09:25 与候选触发模板统一使用「参考价/参考区间」，
不再把参考价写成「买价」或下单动作。P01 正文不含价格语义，无需切换。
新增 `scripts/ticket_push_wording_audit.py`：按 `data/push_log/<date>/*.md`
首行识别 09:25/候选/持仓/定向模板，`--expect reference` 时检查
「竞价参考价」「参考区间」「非自动买入」「T+1 不可卖」，禁止「买价/低吸」。
11-12 基线 138 个推送，09:25 仍为 legacy（20 处「买价」），
`--expect reference` 按预期 FAIL；下一交易日 09:35 自动复验。

**2026-11-13 突破确认（6.10 补）**：审计分类缺口——ticket 盘中触发走
`ticket_entry_trigger::TriggerHit::render`，首行是「⚡ 突破确认」，旧
`classify()` 只认「候选触发」，11-13 实发 12 条突破确认全部落在 `other`，
未被审计。同一批正文只有「区间」、没有 `非自动买入`；名称缺失回退成代码时
出现 `600853 600853` 这类重复 6 条。已改：

- `basis()` 各分支统一写「参考区间」；`render()` 对 Triggered 追加
  「未核验成交，非自动买入」，Invalidated 不加；
- 名称等于代码时只打印一次；
- 审计脚本新增「⚡ 突破确认」「⚠ 价格失效/候选失效」分类；
  用 11-13 存量日志验证：12 条突破确认全部识别，12/12 缺 `非自动买入`
  （旧二进制），下一交易日起应为 0。
- 未做：legacy `render_candidate_triggered` 模板未改；持仓/明日计划模板
  仍只做禁止词校验。
- 运行根 release 已重编（二进制 12:20），随 15:05 重启加载；11-16 09:35
  的自动复验会按新分类检查突破确认正文。

#### 6.10.1 现有模板内容审计矩阵（2026-10-27 补）

6.10 原来只覆盖竞价 `PriceLine` 和 P01 标题，**没有系统覆盖所有用户可见模板**。
这会出现证据包写“参考价（证据不足）”、正文仍写“买价/低吸/建议买入”的矛盾。
现有模板必须纳入同一套输出语义，至少覆盖：

| 模板/入口 | 当前内容特征 | 必须改/验收 |
|---|---|---|
| `push_templates::render_bound_preopen_news_hot`（09:00 P01） | “盘前热点 … 只样本观察”，带依据前一交易日、来源新闻 | 保持“样本观察”，不得出现“推荐/买入”；补证据来源/缺失标记 |
| `ticket_auction_price::PriceLine::render` + `AuctionPriceReport::render`（09:25） | “买价”“09:25 竞价买价”，末尾有 T+1 提示 | 改为“竞价参考价”；无原始行情/证据包写“参考价（证据不足）”；有底仓写“持仓加仓参考” |
| `push_templates::render_candidate_triggered` / `render_candidate_invalidated`（突破确认） | “低吸参考”“止损”“需人工确认”，已带证据质量行 | 把“低吸参考”改成“参考区间（未核验成交）”；输出证据包状态和失效原因，不把触发写成成交 |
| `push_templates::render_tomorrow_watch`（R-07 明日观察池） | “触发 / 低吸 lo~hi / 止损”，来源和理由 | 改为“参考区间 / 失效价”；标来源与证据等级；无证据不得写“低吸” |
| `push_templates::render_holding_plan` / `render_holding_event`（持仓） | “成本参考价位 / 止损线 / 可用股数”，已有“非下单指令” | 明确“参考价”，补持仓上下文和行情证据状态；无可用行情时不写确定价位 |
| `buy_zone_dispatch` 明日计划正文（非 `push_templates`） | “买点 / 止损 / 仓位建议”，持仓段只给加仓/止损 | 已改（2026-11-14）：reference 下 `买点→参考区间`、`加仓价→加仓参考`、`目标价→目标参考`，footer 加「未核验成交/非下单指令」；legacy 文案保留 |
| `push_templates::render_auction_volume`（盘中竞价热点） | “观察池今日… 辅助建议，非下单指令” | 不含个股买价；保留“非下单指令”，不得新增“买价”字样 |

**模板验收（不是只看 render 编译通过）：**

1. 每个模板至少四组正文断言：正常 / 无原始证据 / 有底仓 / 冲突或风险；
2. 禁止词表：证据不足时不得出现 `买价`、`建议买入`、`低吸`、`保证成交`；
3. 必现词表：`参考价`或`参考区间`、`证据不足`/`未核验成交`、`非下单指令`；
   09:25 竞价正文必须保留 `T+1 不可卖`；
4. 用 `data/push_log/` 或 `delivery_decisions` 的 `rendered_content` 与同一 ticket
   证据包逐字段对账；正文与证据包不一致时审计判 `FAIL`，不能只看日志“已推送”；
5. 新增模板或新增输出字段时，必须先补本矩阵和对应四态用例，否则不允许上线。

**2026-11-14 矩阵复查（脚本 `scripts/ticket_push_wording_audit.py`）**：
脚本已覆盖 P01 / 09:25 / 突破确认 / 价格失效 / 持仓 / 明日观察池 / 明日计划 /
竞价量能 / 定向监控 九类。11-14 实跑抓到明日计划仍用 `买点/加仓价/目标价`
且缺 `非下单指令`；已按 reference 语义改 `buy_zone_dispatch`。11-14 的旧消息
仍会 FAIL，属改动前存量；下一份 16:00 明日计划起按新文案验收。11-12 的
09:25/突破确认 FAIL 同样是 WP5 切换前存量，不作为当前模板结论。

### 11.5 交付顺序与验收门

| 阶段 | 内容 | 依赖 | 完成判据 |
|---|---|---|---|
| A（下一交易日开盘前，若批准部署） | 6.1 + 6.2 | 无 | 09:25 日志能解释 streak/phase 来源；原始字段探针有结果 |
| B（A 后 2~3 个交易日） | 6.3 + 6.4 + 6.7 + 6.10 | A | P01/09:25 证据包覆盖 100%；原始竞价可回放；有底仓显示正确 |
| C（数据源探通后） | 6.5 + 6.6 | 公告/财报网关可用 | 公告可回链；财务事实有报告期与来源；缺数据显式标注 |
| D（积累 2~4 周样本后） | 6.8 + 6.9 | B/C + 原始样本 | 预登记在前；报告含 n/CI/成本/对照；审计可独立复算 |

阶段 A/B 不依赖外部供应商，可先做；C 受 `MarketAnnouncements` 分页和
`FinancialStatements` 单源限制；D 不能提前宣称完成。

### 11.6 待拍板与外部依赖

**D4：streak/phase 未知时是否给价**

- A（建议，先采用）：继续给“参考价”，但在正文和证据包明确“高位状态未核实”；
- B：P01 情绪票在高位状态未知时不报价，安全性更高，但会减少可见机会；
- C：仅对 streak 已知≥4 且 phase 未知的票不报价，折中。

建议先 A，积累 2 周后按审计数据决定是否升级为 B/C。不能在未知时静默当作 0。

**D5：财报证据的角色**

- 建议保持现有决策：财报只做排雷/归因，不进选票打分；但必须把“财报未审”写进证据包，
  不能把“没有财报输入”包装成“财报没问题”。

**外部依赖**

1. 第二独立财务来源（Wind/Choice/券商导出或另一供应商）：当前 `FinancialStatements`
   只固定 Sina，单源不能自称交叉核对。
2. 竞价逐笔/盘口：op 61 只有终态报价，若要做成交概率和撤单分析，需要新数据源；
   没有之前只能验证“看到的价”，不能验证“一定买得到”。
3. 公告全文：`MarketAnnouncements` 是分页元数据，历史全文下载/解析另立任务；
   在此之前 L2 只能做到“公告标题/链接”，不能做全文抽取。
4. PIT 板块成员：`board_member_snapshot` 代码 2026-10-24 才加入，10/26 15:45 首次生成
   （3,457 行，trade_date=2026-10-26）；此前历史没有快照，仍不可回看。

### 11.7 本次证据边界（必须随结论一起写）

- 已核对：推送归档、ticket 台账、生产日志、运行根同版源码、已接纳行情、当前库表状态。
- 已推断但未完成原文核对：`streak=4` 的真实口径；华瓷“财报不大行”的具体项目与幅度。
- 未核对：华瓷三季报/年报原文、审计意见、公告全文、第二家财务数据源、逐笔竞价/盘口。
- 因此本次结论只能写到“26.60 是竞价规则产物，且高位门本次没有被证明生效”，
  不能写到“财报差所以该跌”或“规则长期无效”。

### 11.8 重写后的研究题目与可开发性边界（2026-10-27 回写）

> 目标是“更深”，不是“更大”：不新增阶段、不扩推送、不先做全市场平台，
> 先把一只票从原始证据到可执行性与可证伪结论做成一条可复核的纵向切片。

**题目：单票生命周期决策审计——从原始证据到可执行性与可证伪结论**

给定一只最近被系统推荐过买入价的 A 股（首选 001216），以推荐日 T 为基准，回答五个问题：

1. **为什么是这只票**：逐层还原“全市场候选 → 观察池 → ticket → 入场提案”，
   每个门槛的真实输入、阈值、默认值、失败语义；区分规则选择与数据恰好可得。
2. **为什么是这个价格**：价格由哪条代码路径生成、依赖哪些原始行情/竞价/日线；
   关键数据缺失时系统如何降级；它是参考价还是可成交价。
3. **这个价格能执行吗**：按 A 股规则重建集合竞价、涨跌停、T+1、整手、费用、
   滑点、流动性、排队/成交概率；给出参考价 vs 可成交价 vs 成交概率。
   没有校准数据时只能写 `UNKNOWN`，不得编概率。
4. **结果由什么解释**：把 T+1/T+3/T+5 拆成市场、板块、风格、个股 alpha，
   再拆成选股、择时、仓位、执行；给出 MFE/MAE、未触发机会成本、止损后走势。
5. **下次还会这样吗**：用同期条件相近但未被选中的票做对照组；给出样本量、
   置信区间、预注册证伪条件、样本外/前瞻验证或明确“样本不足”。

**交付物**（按顺序）：

- A. 一页决策 memo：结论、三条最强证据、三条反证、未知项。
- B. 单票原始证据包：原始行情/竞价、公告/财报原文、新闻原文、系统原始 payload、
  规则版本/构建哈希、投递回执、账户/成交记录；每项带 source、时间、hash。
- C. 时间轴：signal → candidate → ticket → price → push → human action →
  fill/no-fill → outcome → attribution，标“当时已知/事后已知”。
- D. 规则与门槛审计表：claim｜代码/参数｜输入｜默认值｜失败分支｜证据｜反证｜置信度。
- E. 可执行性报告：参考价、可成交价、成交概率（或 UNKNOWN）、成本、容量、不能成交原因。
- F. 归因报告：市场/板块/风格/alpha、选股/择时/仓位/执行、路径指标。
- G. 对照与证伪报告：对照组、样本量/功效、预注册条件、样本外结果、推翻条件。
- H. 独立复核记录：第二人/独立脚本复现、哈希、差异清单。

**硬约束**：

- 不新增功能/表/推送，不改选股规则、不调参、不自动交易。
- 不拿单票证明普遍性；不拿系统日志当原始证据；不拿 AI 摘要当财报原文。
- 数据拿不到就标 `UNKNOWN` 并说明阻断哪个结论；禁止补 0/补价格/补映射。
- 先做纵向证据链，不做横向功能扩张；先能证伪，再谈优化。

**验收门**：

- 每个结论可追到原始材料/代码行/时间戳；
- 独立复核能从证据包重算出同一结果；
- 必须同时列出支持证据与反证；
- 最后给出“保留/修改/停用”的明确建议；证据不足时写“不能判定”及所需样本量。

**当前判断：这是研究/验收题目，不是可直接开发的施工图。**

直接交给开发会缺四类东西：

1. **文件级落点**：未定模块、函数、表、调度点、幂等键、失败重试和回滚。
2. **数据现实**：现有 `ticket_lifecycle` / `ticket_event` / `delivery_decisions` /
   `stock_daily` / `board_member` / `market_regime_daily` /
   `attribution_benchmark_daily` / `push_log` 可支撑 L1 证据包；
   但原始竞价委托/逐笔/盘口、公告与财报全文、第二独立财务源、真实成交/排队数据
   仍缺失，不能承诺“专家级原始素材”全部可得。
3. **对照组口径**：同期未选中票从哪张表、哪个时点、哪些字段匹配，样本量和检验
   方法尚未写成可执行查询；当前库主要保留最终入池票，淘汰/候选快照是否完整待证。
4. **执行概率校准**：涨跌停/T+1/整手/费用可规则化，成交概率需要原始竞价/成交数据；
   没有校准时只能输出“可执行性未知”，不能输出概率结论。

**要变成施工图，第一条纵向切片至少应补：**

- `src/monitor/ticket_evidence.rs`：证据包索引与缺口标注，只读现有库/原始归档；
- `src/bin/ticket_audit.rs`：`--code --as-of --out` 生成时间轴、门槛审计、hash manifest；
- `scripts/ticket_audit_eval.py`：MFE/MAE、T+N、市场/板块/风格分解；
- `scripts/ticket_control_group.py`：PIT 全市场候选、匹配对照组、样本量与置信区间；
- `scripts/ticket_evidence_audit.py`：独立重算 + hash 校验；
- `data/ticket_evidence/<code>/<date>/{raw/,timeline.jsonl,manifest.sha256}`；
- 盘后 15:45 后生成，文件 marker 判重；失败保留 partial 包，下一轮重试；不推送。

**可执行验收命令（目标形态，尚未实现）：**

```bash
cargo test --lib monitor::ticket_evidence::tests
cargo run --release --bin ticket_audit -- --code 001216 --as-of 2026-10-26 --out data/ticket_evidence/001216/2026-10-26
python3 scripts/ticket_audit_eval.py --pack data/ticket_evidence/001216/2026-10-26
python3 scripts/ticket_evidence_audit.py --pack data/ticket_evidence/001216/2026-10-26
```

以上命令、文件级工作项和数据缺口补齐前，不应把 11.8 标为“已完成”，
也不应对外宣称“可开发落地”。

### 11.9 支撑架构：DecisionContext + EntryPolicy + 状态投影 + 输出合同（2026-10-27 补）

本节回答“11.8 的审计题目用什么架构执行”，不是另起一个功能扩张方案。
架构只做四件事：把同一决策的输入收敛、把触发语义按模式分派、把提案状态投影成
可查询对象、把输出语义变成类型合同。目标不是更多模块，而是让 11.8 的每个结论
能被重放和证伪。

#### 11.9.1 定位

- 11.8 是研究/审计题目：问为什么、能否执行、如何证伪。
- 11.9 是审计仪器：提供可复现的输入、状态、规则分派和输出。
- 本阶段不新增选股规则、不新增推送渠道、不自动交易；新结构先 shadow，只写
  审计包，不改变现有用户可见推送。

#### 11.9.2 目标数据流

```text
原始证据归档（raw + hash）
  -> PIT 视图 / 数据合同（source_at、observed_at、source_health）
  -> 候选与 ticket（现有 P01、观察池、持仓）
  -> 提案（DecisionContext：entry_mode、price_window、valid_until）
  -> EntryPolicy（pullback / breakout / auction）-> Decision
  -> 提案状态投影（open / triggered / invalidated / expired）
  -> OutputContract（ReferencePrice / ExecutablePrice / NoPrice）
  -> 现有 push / delivery audit
  -> ticket_evidence 包 + audit 脚本
```

#### 11.9.3 DecisionContext

同一张票的提案、触发、渲染、审计必须消费同一个上下文对象。最小字段：

| 组 | 字段 |
|---|---|
| 身份 | `decision_id`、`ticket_id`、`code`、`proposal_id`、`supersedes` |
| 时间 | `as_of`、`valid_from`、`valid_until`、`source_at`、`observed_at` |
| 选择 | `source`、`regime`、`entry_mode`、`candidate_rank` |
| 价格 | `price_low`、`price_high`、`abandon`、`prev_high`、`auction_ref` |
| 确认 | `confirmation`（量比/报价/突破条件） |
| 数据 | `source_health`、`data_mode`、`evidence_grade`、`missing_fields` |
| 仓位 | `held_qty`、`cost`、`available`、`risk_budget` |
| 规则 | `rule_version`、`commit`、`config_hash` |
| 证据 | `evidence_refs`（原始文件/表/行/哈希） |

`entry_mode` 必须是枚举，不能继续使用 `zone.trigger` 自由文本：

- `Pullback`：回踩型；
- `Breakout`：突破型；
- `AuctionReference`：竞价参考型；
- `Unknown`：无法判定，只能输出参考或 `NoDecision`。

#### 11.9.4 EntryPolicy

`ticket_entry_trigger::judge` 改为纯函数：

```text
evaluate(context, quote) -> Triggered | Invalidated | Expired | NoDecision
```

按 `entry_mode` 分派：

- `Pullback`：价格进入 `price_low..price_high` 且确认条件成立；跌破 `abandon`
  失效；不再要求 `price >= prev_high`。
- `Breakout`：`price >= prev_high` 且涨幅未超过上限；跌破 `abandon` 失效。
- `AuctionReference`：竞价参考价加盘中确认；没有原始竞价或成交证据时输出
  `NoDecision`/`ReferenceOnly`，不能伪造触发。
- `Unknown`：不触发，只记录缺口。

现有 `TriggerTarget` 已带 `entry_low`/`entry_high`，但 `judge` 尚未消费；
这是当前 77 条提案、0 条触发、20 条趋势型到期的直接结构原因之一。

#### 11.9.5 提案状态投影

ticket stage 与 proposal state 分开：

```text
ticket:   observing -> entry_proposed -> holding -> closed
proposal: open -> triggered | invalidated | expired
```

- `entry_invalidated` 关闭当前 proposal，不改变 ticket stage；
- 需要重新提案时写 `supersedes`，不能复用旧 proposal；
- 所有消费方只读投影，不各自解释 `ticket_event` 文本；
- 短期内若不能改 schema，可从 `ticket_event` 投影到内存/JSON 缓存；长期应有
  一个显式投影表/视图，否则消费者会再次漂移。

#### 11.9.6 OutputContract

输出必须分类型，模板不能自由拼“买价”：

- `ReferencePrice`：参考价/参考区间，必须带证据状态；
- `ExecutablePrice`：有行情/成交证据的可执行价，必须带执行条件；
- `NoPrice`：证据不足，不给价格。

禁止词与必现词按 6.10.1 执行；四态正文断言、`push_log` /
`delivery_decisions.rendered_content` 与同一 ticket 证据包对账，缺失即 FAIL。

#### 11.9.7 文件级落点（目标形态，尚未实现）

- `src/monitor/ticket_entry_proposal.rs`：产生 `DecisionContext` 和 `entry_mode`；
- `src/monitor/ticket_entry_trigger.rs`：按 `EntryPolicy` 分派，消费价格窗口；
- 新增 `src/monitor/ticket_decision.rs`：上下文类型、枚举、校验；
- 新增 `src/monitor/ticket_proposal_state.rs`：提案状态投影/查询；
- `src/monitor/ticket_auction_price.rs`、`src/bin/monitor/push_templates.rs`：
  按 `OutputKind` 渲染，禁止硬编码“买价/低吸”；
- `src/monitor/ticket_evidence.rs`、`src/bin/ticket_audit.rs`：证据包与审计入口；
- `scripts/ticket_audit_eval.py`、`scripts/ticket_control_group.py`、
  `scripts/ticket_evidence_audit.py`：评估、对照、独立复核；
- `data/ticket_evidence/<code>/<date>/{raw/,timeline.jsonl,manifest.sha256}`。

#### 11.9.8 不变量

1. 提案、触发、渲染、审计只消费同一份 context；禁止各自查库重算。
2. `Unknown` 不得降级成 0；缺失数据必须显式进入 `missing_fields`。
3. proposal 失效只关闭 proposal，不把 ticket 留在 `entry_proposed`。
4. 参考价不得渲染成可执行价；模板测试必须覆盖禁止词。
5. 每个 decision 必须带 `evidence_refs`、`rule_version` 和可复算哈希。
6. `EntryPolicy` 必须是纯函数，便于单测、回放和 shadow 对比。
7. 先 shadow、再切换；任何阶段不得自动下单。

#### 11.9.9 落地顺序与验收

1. **Shadow**：新 context/policy 与旧逻辑并行，只写审计日志，不改变推送；
   对比触发率、失效原因、漏触发和模板文案差异。
2. **提案状态**：上线只读投影，清理重复活跃票和僵尸提案；先做数据迁移，
   再让消费方切换。
3. **输出合同**：先改模板和四态测试，再切换用户可见文案；不允许“文案先上、
   证据后补”。
4. **证据包**：盘后生成 001216 的纵向切片，跑
   `ticket_audit`、`ticket_audit_eval.py`、`ticket_control_group.py`、
   `ticket_evidence_audit.py`；数据缺失项必须出现在报告里。

验收指标至少包括：提案→触发转化率、失效/到期原因分布、来源覆盖率、模板
禁止词命中数、证据包重算哈希一致率；不以“有事件行”代替“决策成立”。

#### 11.9.10 非目标

- 不做全量 CQRS/事件溯源；
- 不做通用规则引擎；
- 不让 LLM 决定价格或触发；
- 不新增推送渠道、选股规则或自动交易；
- 不把“架构更完整”当作继续扩功能的理由。

本节是 11.8 的执行层。若 11.8 的审计题目没有先跑通，11.9 不应被标为“已落地”。

### 11.10 更深入版架构题目：单票决策内核的最小可证伪架构（2026-10-27 回写）

#### 11.10.1 为什么在 11.9 之后再写一版

11.9 是组件视图：DecisionContext、EntryPolicy、状态投影、OutputContract。
它回答了“东西放哪里”，但没有回答“凭什么说这个架构是对的”。如果只按 11.9
继续加模块，最后会得到一个更大的系统，而不是一个更可信的决策内核。

本节把架构题目改成“证明义务视图”，判断标准不再是组件数量，而是：

- 关键不变量是否被类型、属性测试或模型检查证明；
- 同一份原始输入能否重放出同一个 `DecisionRecord`；
- proposal、trigger、render、audit 四个消费者是否对同一 context 解释一致；
- 数据缺失时是否只能降级为 `NoDecision`/`ReferenceOnly`，不会补 0、补价、补映射；
- 独立复核者能否不依赖生产库、只看证据包重算出同一结论。

当前数据说明这不是抽象问题：截至 2026-10-27 15:09，77 条 `entry_proposed`、
0 条 `entry_triggered`、20 条趋势型到期；62 张活跃提案停在 `entry_proposed`；新闻和资金流入口
`news_candidates=0`、`mf_candidates=0`；P6 的 `board_pct` 仍为 0。它们分别对应
触发语义、提案生命周期、来源健康和归因边界四类架构缺陷。

#### 11.10.2 顶尖架构专家会做、但通常没被要求的事

1. 先定义质量属性，而不是先画组件
   对这套系统，优先级应是可审计性、确定性、失效安全、可演化；不是吞吐、
   低延迟或“功能齐全”。每个组件必须说明它保护哪个质量属性，否则就是多余复杂度。

2. 把业务语义写成不变量
   例如“未知不能变成 0”“参考价不能渲染成可执行价”“一个提案只能有一个当前
   状态”“同一决策的所有消费者必须读同一份上下文”。不变量要能被测试或模型检查
   证明，不能只写在文档里。

3. 显式建模三种时间
   `source_at`（数据源时间）、`observed_at`（系统看到的时间）、
   `valid_from/valid_until`（决策有效时间）。还要处理迟到数据、修订、重述、
   停牌、除权。很多“当时看起来正确”的结论，都是时间建模错了。

4. 把缺失、冲突、过期当作一等公民
   不是 `Option::None -> 0`，而是 `Unknown / Partial / Conflict / Stale` 四种
   状态，并规定每种状态下允许输出什么。数据不可用时应该降级为 `NoDecision`
   或 `ReferenceOnly`，不是继续算。

5. 把决策内核和 I/O、UI、LLM 彻底分开
   内核是纯函数：`decide(context, quote, rules) -> Decision`。不查库、不发推送、
   不写日志、不调模型。这样才可以重放、单测、形式化验证和独立实现。

6. 为失败而设计
   数据源超时、返回空、字段缺失、批次部分失败、重复 code、乱序、旧进程日志
   混入——这些不是异常，是常态。架构必须规定每种失败的降级路径和用户可见结果，
   不能靠“正常情况下没问题”。

7. 设计可重放和可独立实现
   每次决策记录完整输入、规则版本、构建哈希、随机种子、数据快照哈希。另一个人
   用另一套实现，能从同一份原始包算出同一个 `DecisionRecord`。这比“代码看起来
   对”强得多。

8. 给每个组件写证明义务
   例如：状态机必须证明“invalidated 的提案不会再触发”；context 必须证明
   “缺失字段不会变成 0”；renderer 必须证明“没有执行证据时不会出现买价”。
   没有证明义务的组件，应该删掉，而不是保留。

9. 设计契约测试和模式演化
   提案、触发、渲染、审计是四个消费者；它们必须通过同一组 contract tests。
   字段新增/改名/语义变化要有版本和迁移，不然今天修好的语义，下一次改动又漂移。

10. 设计运营闭环
    shadow、canary、feature flag、回滚、漏斗指标、来源覆盖率、模板禁词命中、
    重放一致率。架构不是上线即结束，而是能观察自己是否在退化。

11. 记录“没有决策”和人的决策
    不触发、不成交、主动放弃、用户不执行，都是决策样本。只记录成功交易，架构
    就会系统性高估自己。

12. 写 ADR 和非目标
    明确为什么不做全量 CQRS、不做通用规则引擎、不让 LLM 定价。非目标和目标
    一样重要，否则架构会不断被“顺便加一个功能”撑大。

#### 11.10.3 他们会从哪些最原始的素材入手

不是先看 `ticket_event`、`attribution_benchmark_daily` 或看板，而是回到产生这些
数据的输入。

1. 代码与数据的真实结构
   实际 schema、索引、查询计划、迁移历史、字段 null 分布、重复 key、行数变化；
   不是文档里“应该有”的表。

2. 原始 provider 交互
   gRPC/HTTP 请求和响应、request_id、batch_id、重试、超时、空响应、错误码、
   `source_at/observed_at`。失败响应和“没有数据”本身也是证据。

3. 系统运行痕迹
   原始日志（带进程 ID、启动时间、构建版本）、事件流、投递回执、
   `delivery_decisions`、`push_log`、配置快照、activation 文件、feature flag、
   git commit、构建哈希。

4. 决策链的完整候选集
   全市场候选、评分、排名、淘汰原因、未入池票、观察池但未提案、提案但未触发、
   触发但未成交。不能只留最终入池的票。

5. 人的动作
   券商对账单、订单/成交回报、改价/撤单、用户笔记、执行/不执行的原因。系统
   建议和实际动作的差异是架构最重要的反馈。

6. 异常与事故
   失败批次、重复票、旧进程残留、日志爆炸、数据源断供、误报/漏报、回滚记录、
   事故复盘。这些比“正常样本”更能暴露架构缺陷。

7. 市场与公司原始层
   集合竞价、逐笔/盘口、未复权日线、涨跌停/停牌/除权、板块成分历史；
   公告/财报 PDF/XBRL、新闻原文及发布时间。用于验证决策的外部真实性，不用
   派生指标替代。

8. 测试与证明材料
   属性测试、模型检查、回放结果、shadow 差异、独立复算报告。架构的“原始素材”
   也包括证明本身。

当前项目的现实边界：`ticket_lifecycle`、`ticket_event`、`delivery_decisions`、
`stock_daily`、`market_regime_daily` 可以支撑 L1 审计；但 `data/auction_raw/`
不存在，原始竞价委托/逐笔/盘口缺失；公告/财报全文、第二独立财务源、真实成交/
排队数据仍缺失；`board_member_snapshot` 到 2026-10-26 才首次生成 3,457 行。
缺失就写 `UNKNOWN`，不能用派生表补。

#### 11.10.4 他们会使用的具体方法和工具

1. 类型驱动设计
   用 newtype 区分 `Code`、`Price`、`Quantity`、`AsOf`、`Confidence`、
   `ReferencePrice`、`ExecutablePrice`；让非法状态在类型上不可表达。Rust 的
   enum/newtype 适合这一层。

2. 状态机 + 属性测试 + 模型检查
   状态机定义 ticket/proposal/decision 的合法转移；用 `proptest` 做属性测试；
   关键生命周期用 TLA+/Alloy 检查“失效后不能再触发”“triggered 不能回到 open”
   等不变量。

3. Functional core / imperative shell
   决策内核纯函数；数据库、行情、推送、日志都放在 adapter 层。这样内核可以脱离
   生产环境重放。

4. 确定性回放
   录制原始输入 + 规则版本 + 构建哈希；同一输入必须产生 byte-identical 的
   `DecisionRecord`。这是比“单元测试通过”更强的证明。

5. 数据合同与契约测试
   JSON Schema/Protobuf 定义 context、quote、decision、output；producer/consumer
   双方跑 contract tests；schema 变更有版本和迁移。

6. 双时态 / PIT 数据层
   `source_at`、`observed_at`、`valid_time` 分离；as-of join；原始层不可变 +
   hash manifest；curated 层可重建。

7. Shadow / 差分测试
   新旧决策内核并行，只记录不推送；比较触发率、失效原因、漏触发、文案差异。
   差分测试比“我觉得这样对”可靠。

8. 失效模式分析
   FMEA/red team：列出 stale、missing、conflict、duplicate、partial、
   out-of-order 六类故障，逐项规定检测、降级、告警和回滚。

9. 可观测性与漏斗
   proposal→trigger→fill 转化率、来源覆盖率、unknown 比例、模板禁词命中、
   重放一致率、shadow 差异率；不以事件行数验收。

10. 外部因果/统计方法
    PIT 对照、匹配/DiD/合成控制/RD、bootstrap、FDR、功效分析、样本外。
    用于验证决策结果，不用于替代架构证明。

**核心证明义务表**

| 不变量 | 证明方式 | 当前状态 |
|---|---|---|
| 未知不得变成 0 | 属性测试 + 缺失字段用例 | 未实现 |
| 一个决策只有一份 context | 类型系统 + contract tests | 未实现 |
| invalidated 提案不能再触发 | 状态机 + 模型检查 | 未实现 |
| 参考价不得渲染成可执行价 | renderer 四态测试 + 禁词检查 | 未实现 |
| 同一输入重放出同一结果 | 确定性回放 + hash 对比 | 未实现 |
| 来源不可用时不得继续产出可执行价 | adapter health gate + 契约测试 | 未实现 |
| 四个消费者解释一致 | producer/consumer contract tests | 未实现 |
| 独立复核不依赖生产库 | 证据包 + 独立脚本 | 未实现 |

#### 11.10.5 除了你我，还有什么能证明结果是正确的

1. 模型检查器/属性测试
   证明状态机不变量在所有合法输入下成立；不是“跑过几个例子”。

2. 独立实现/独立复算
   另一个人或另一套代码从同一份原始包重放出同一个 `DecisionRecord`；哈希一致。

3. 契约测试
   proposal、trigger、render、audit 四个消费者对同一 context 的输出一致；
   没有“提案说回踩、触发看突破”。

4. 外部原始数据
   交易所/公告/财报/独立数据商交叉核对；券商成交回报验证执行价格和成交概率。

5. Shadow / Canary / 生产审计
   新旧内核并行差异、线上灰度和回滚记录；证明它在真实数据分布下没有退化。

6. 红队/独立架构评审
   专门找“未知变 0”“参考价变买价”“失效提案仍触发”的反例；ADR 评审记录取舍。

7. 签名证据链
   原始包、决策记录、规则版本、构建哈希、投递回执可追溯、不可篡改；审计者
   不需要相信我们的日志。

8. 市场本身
   只能证明“这套决策在样本外是否有经济价值”，不能单独证明架构正确；架构
   正确性和策略盈利能力是两条证明线。

#### 11.10.6 重写后的题目

**题目：单票决策内核的最小可证伪架构**
**副题：在信息不完整、规则多模式、提案会失效的条件下，保证同一个决策可重放、
可解释、可执行、可证伪**

定位：不是“再做一个平台”，而是把现有 ticket 链路收敛成一个**纯决策内核 +
三个边界**；以 001216（2026-10-26）为唯一纵向切片，先证明架构，不扩功能。

核心问题：

1. **一个决策的最小规范对象是什么？**
   哪些字段是身份、时间、价格、证据、状态、规则版本？哪些状态在类型上必须
   不可表达？

2. **时间与缺失如何建模？**
   `source_at / observed_at / valid_time` 如何进入 context？
   `Unknown / Partial / Conflict / Stale` 分别允许什么输出？

3. **触发语义如何唯一？**
   Pullback、Breakout、AuctionReference 如何分派？为什么同一份 context 不会在
   proposal 和 trigger 里得到两种解释？

4. **提案生命周期如何与 ticket 分离？**
   open / triggered / invalidated / expired 如何转移？失效后为什么不会再触发？
   重新提案如何 `supersedes`？

5. **输出如何不越权？**
   ReferencePrice / ExecutablePrice / NoPrice 的边界是什么？没有成交证据时，
   模板为什么不可能输出“买价”？

6. **架构如何被证明？**
   哪些不变量用属性测试/模型检查证明？哪些用独立复算、shadow、外部数据证明？
   哪些只能标 `UNKNOWN`？

交付物：

A. `DecisionModel.md`：领域模型、类型、状态机、不变量、时序图、ADR。
B. 纯决策内核参考实现：`decide(context, quote, rules) -> Decision`，无 I/O。
C. 三个边界：Evidence/PIT adapter、DecisionRecord/投影、OutputContract renderer。
D. `DecisionRecord` 追加日志与当前状态投影；支持 `supersedes`。
E. 001216 证据包：raw、timeline、manifest、缺口清单。
F. 回放/属性测试/模型检查/差分测试报告。
G. Shadow 对比报告：旧逻辑 vs 新内核，差异分类。
H. 独立复核记录与最终裁决：保留/修改/停用架构。

硬约束：

- 只做一个票、一个决策类型、一条价格路径；
- 不新增选股规则、推送渠道、自动交易；
- 不把 LLM 放进决策内核；
- 不追求全量 CQRS/事件溯源/通用规则引擎；
- 每个组件必须有证明义务，没有就删掉；
- 数据缺失标 `UNKNOWN`，不得补 0/补价格/补映射；
- 不以“组件数量/代码行数”衡量深度，以不变量覆盖率和重放一致率衡量。

验收门：

- 非法状态在类型上不可表达；
- 关键不变量通过属性测试/模型检查；
- 同一原始输入重放出 byte-identical 的 `DecisionRecord`；
- proposal/trigger/render/audit 四个消费者对同一 context 解释一致；
- 未知/缺失场景只能输出 `NoDecision`/`ReferenceOnly`；
- shadow 差异逐条分类，不能只报总数；
- 独立复核者能从证据包复算，不依赖我们的数据库；
- 最终给出“保留/修改/停用”的明确结论；证据不足写“不能判定”。

**架构深度度量**

| 维度 | 度量 | 通过标准 |
|---|---|---|
| 不变量覆盖 | 已证明的关键不变量 / 全部关键不变量 | 100% 有测试或模型检查 |
| 重放确定性 | 同一输入的 `DecisionRecord` 哈希 | 100% 一致 |
| 消费者一致性 | proposal/trigger/render/audit 的契约测试 | 无分歧 |
| 未知处理 | 缺失字段产生可执行价的比例 | 0 |
| 来源健康 | 不可用来源仍产出可执行价的比例 | 0 |
| 模板语义 | 禁止词命中数 | 0 |
| Shadow 差异 | 差异条数及分类 | 全部解释/归因 |
| 独立复核 | 不依赖生产库可复算的比例 | 100% |

#### 11.10.7 与 11.9、11.8 的关系

- 11.8 是研究/审计题目：问“这只票的决策链是否成立”。
- 11.9 是目标组件：DecisionContext、EntryPolicy、状态投影、OutputContract。
- 11.10 是架构题目与证明标准：规定 11.9 的每个组件必须证明什么。

三者不是互相替代：

1. 先按 11.10 写 DecisionModel、ADR 和证明义务；
2. 再按 11.9 落组件；
3. 最后用 11.8 的证据包和审计脚本验证。

如果 11.9 的某个组件无法对应 11.10 的证明义务，应删除该组件，而不是为它
补一个理由。若 11.9 与 11.10 冲突，以 11.10 的题目和验收门为准。

#### 11.10.8 架构图（目标形态）

以下图只表达“一个决策内核 + 三个边界 + 证明闭环”，不增加新模块。所有节点均为
目标形态，当前尚未实现。

##### 11.10.8.1 组件与边界

```mermaid
flowchart LR
  subgraph EV["Evidence boundary"]
    RAW["raw provider payloads<br/>exchange / filings / news / logs"]
    PIT["PIT adapters<br/>source_at / observed_at / valid_time"]
    SNAP["snapshot + hash manifest"]
    HEALTH["SourceHealth<br/>available / partial / stale / conflict"]
  end

  subgraph KERNEL["Decision kernel (pure, no I/O)"]
    RULES["RuleSet<br/>version · commit · config hash"]
    POS["Position and capacity context"]
    CTX["DecisionContext<br/>identity · time · mode · price · evidence"]
    POLICY["EntryPolicy<br/>Pullback / Breakout / AuctionReference"]
    DEC["Decision<br/>Triggered / Invalidated / Expired / NoDecision"]
  end

  subgraph STATE["State boundary"]
    LOG["DecisionRecord log<br/>append-only + hash"]
    PROJ["Proposal projection<br/>open / triggered / invalidated / expired"]
  end

  subgraph OUT["Output boundary"]
    OC["OutputContract<br/>ReferencePrice / ExecutablePrice / NoPrice"]
    PUSH["existing push + delivery audit"]
  end

  RAW --> PIT --> CTX
  SNAP --> CTX
  HEALTH --> CTX
  RULES --> CTX
  POS --> CTX
  CTX --> POLICY --> DEC
  DEC --> LOG --> PROJ
  DEC --> OC --> PUSH
  PROJ -. "current proposal / supersedes" .-> CTX
  LOG -. "evidence refs" .-> SNAP
```

读法：

- 实线是运行期数据流；虚线是回读/证据引用，不参与决策计算。
- 决策内核不能直接读数据库、发推送、写日志或调用 LLM；这些都在边界层完成。
- `SourceHealth` 是 context 的必需输入；`stale/conflict` 必须导致降级，不是跳过。
- `Decision` 是唯一写入口；`DecisionRecord` 是唯一事实来源，`Proposal projection`
  只是读模型。

##### 11.10.8.2 ticket 与 proposal 的双状态

```mermaid
flowchart LR
  subgraph T["ticket stage"]
    OBS["observing"] --> EP["entry_proposed"] --> HOLD["holding"] --> CLOSED["closed"]
  end

  subgraph P["proposal state (separate)"]
    OPEN["open"] --> TRIG["triggered"]
    OPEN --> INV["invalidated"]
    OPEN --> EXP["expired"]
    TRIG --> FILL["filled / not_filled"]
  end

  EP -. "opens" .-> OPEN
  INV -. "closes proposal; ticket unchanged" .-> EP
  EXP -. "re-propose with supersedes" .-> OPEN
  TRIG -. "fill evidence" .-> HOLD
  FILL -. "close" .-> CLOSED
```

关键点：`entry_invalidated` 只关闭当前 proposal，不允许 ticket 长期停在
`entry_proposed`；重新提案必须通过 `supersedes` 建立新的 proposal，不能复用旧窗口。

##### 11.10.8.3 单票决策时序

```mermaid
sequenceDiagram
  autonumber
  participant E as Evidence/PIT
  participant P as Proposal
  participant K as Decision kernel
  participant S as Proposal projection
  participant O as OutputContract
  participant D as Delivery/Audit

  E->>P: candidate + source health + as_of
  P->>K: DecisionContext(mode, window, valid_until)
  K->>K: pure evaluate
  alt evidence sufficient
    K-->>S: Triggered / Invalidated / Expired
    K-->>O: Decision
    O-->>D: ReferencePrice / ExecutablePrice
  else missing / stale / conflict
    K-->>S: NoDecision
    K-->>O: NoDecision
    O-->>D: 参考信息，无价格
  end
  D-->>E: receipt + evidence refs + hash
```

时序图强调：缺失/过期/冲突不是异常分支，而是正常分支；`NoDecision` 必须能被
投递、审计和统计，不能静默消失。

##### 11.10.8.4 证明闭环

```mermaid
flowchart TB
  RAW["raw evidence + manifest.sha256"] --> REPLAY["deterministic replay"]
  RULES["DecisionRecord + rule version + build hash"] --> REPLAY
  REPLAY --> HASH{"same hash?"}
  HASH -- no --> FAIL["FAIL: stop / investigate"]
  HASH -- yes --> SHADOW["shadow diff old vs new"]
  SHADOW --> AUDIT["independent audit / red team"]
  AUDIT --> VERDICT["keep / change / retire"]
  FAIL --> VERDICT
```

这张图是 11.10 的核心：架构是否正确，不由“组件画得全不全”证明，而由
`原始证据 -> 重放 -> 哈希一致 -> shadow/独立审计 -> 裁决` 证明。

**当前状态：11.10 是架构研究/验收题目，不是施工图；所有组件、图和证明义务均未实现，
不得标为“已完成”或“已落地”。**

### 11.11 整改实施计划：从现有 ticket 链路到最小决策内核（2026-10-27 制定）

#### 11.11.1 交付物与边界

完成后你会收到：

1. 一个可重放的 `DecisionContext` / `DecisionRecord` 链路；
2. 001216（2026-10-26）的原始证据包、时间轴和缺口清单；
3. 旧触发逻辑 vs 新 `EntryPolicy` 的 shadow 对比报告；
4. 一份“保留 / 修改 / 停用”的架构裁决；
5. 明确的未验证项和所需数据。

你用它决定：是否切换触发策略、是否继续投入、以及下一条数据/功能是否值得做。

本计划只实现 11.10 的最小闭环，不做：

- 不新增选股规则、不新增推送渠道、不自动交易；
- 不做全量 CQRS/事件溯源、不做通用规则引擎、不让 LLM 定价；
- 不重写全部 7 个模板，只先统一与 P2/P3 直接相关的输出；
- 不补造原始竞价、公告全文、第二财务源和成交概率。

#### 11.11.2 当前基线（2026-10-27 实测）

| 项 | 当前值 | 含义 |
|---|---|---|
| 活跃 ticket | `entry_proposed=62`、`holding=6`、`observing=5` | 62 张提案没有触发确认 |
| `entry_proposed` 事件 | 77 | 提案产出存在（10/27 14:50 又新增 15 条） |
| `entry_triggered` 事件 | 0 | 触发链路没有成功样本 |
| `entry_invalidated` 事件 | 23 | 失效/到期在写，但不改 stage |
| 重复活跃 code | `002696`、`002724`、`603278` 各 2 张 | 历史数据卫生问题 |
| 工作区 | 7 个源码/脚本文件 + 本文档未提交 | 没有可回滚的架构基线 |

这些数字只用于确定整改顺序；不代表策略有效或无效。

#### 11.11.3 实施原则

1. **先基线，后改行为**：未提交的修复先按业务线入库；没有干净基线不做 schema/行为切换。
2. **先 shadow，后切换**：新内核先只写审计日志，不改变推送；差异分类后再开。
3. **一个纵向切片**：先 001216 + 一条价格路径，不先做全市场。
4. **加表不加列**：优先新增 `ticket_decision`，不改 `ticket_lifecycle` / `ticket_event`
   既有列；所有 schema 变更在数据库副本上先跑。
5. **每个组件有证明义务**：没有测试、没有验收指标、没有回滚点的组件不进入生产。
6. **未知不补 0**：数据缺失一律 `UNKNOWN`/`NoDecision`，不补价格、映射、成交概率。

#### 11.11.4 工作包与顺序

**WP0：基线、备份与开关**

- 目的：让后续改动可比较、可回滚。
- 动作：
  1. `git status --short`、`git diff --check`，把当前 7 个源码/脚本修复按业务线提交；
     本文档单独提交，不混入行为改动。
  2. 对主库和投递库做一致性备份：
     `sqlite3 <db> ".backup '<backup-path>'"`，再跑 `PRAGMA integrity_check;`。
  3. 固定本次基线：记录 `git rev-parse HEAD`、运行中 binary mtime、schema 表清单、
     当前验收输出。
- 落点：`data/backups/`、`data/ticket_evidence/_baseline/`（不入库）。
- 验收：备份可打开、`integrity_check=ok`、`cargo check --lib --bin monitor`、`git diff --check`。
- 不做：不在这一步改触发逻辑、不重启 monitor。

**WP1：DecisionContext、EntryPolicy、ticket_decision 表**

- 新文件 `src/monitor/ticket_decision.rs`：
  - `EntryMode { Pullback, Breakout, AuctionReference, Unknown }`
  - `ProposalStatus { Open, Triggered, Invalidated, Expired, Superseded }`
  - `Decision { Triggered, Invalidated, Expired, NoDecision }`
  - `OutputKind { ReferencePrice, ExecutablePrice, NoPrice }`
  - `SourceHealth { Available, Partial, Unavailable, Stale, Conflict }`
  - `EvidenceGrade { L0, L1, L2, L3, L4 }`
  - `DecisionContext { decision_id, ticket_id, code, as_of, source, regime,
    entry_mode, price_low/high, trigger_level, abandon, confirmation,
    valid_from/until, source_health, data_mode, evidence_grade,
    missing_fields, position, capacity, rule_version, evidence_refs }`
  - `EntryPolicy::evaluate(&DecisionContext, &QuoteView) -> Decision`，纯函数、无 I/O。
  - `decision_id = sha256(canonical_context_json)`，同一上下文幂等。
- 修改 `src/database/ticket_lifecycle.rs`：
  - 在 `create_schema` 新增 `ticket_decision` 表（不改既有列）：
    `decision_id TEXT PRIMARY KEY`、`ticket_id`、`code`、`as_of`、`proposal_id`、
    `supersedes`、`entry_mode`、`price_low/high`、`trigger_level`、`abandon`、
    `proposal_status`、`valid_from/until`、`source`、`source_health`、
    `evidence_grade`、`context_json`、`rule_version`、`created_at/updated_at`。
  - 索引：`(ticket_id, as_of)`、`(code, proposal_status)`。
  - API：`insert_decision`、`latest_open_proposal`、`update_proposal_status`；
    `ticket_event` 继续 append-only，`occurrence_identity=decision_id` 关联。
- 修改 `src/monitor/mod.rs`：注册 `ticket_decision`。
- 测试：纯函数覆盖 Pullback/Breakout/AuctionReference/Unknown；缺失行情返回
  `NoDecision`；同一 context 生成同一 `decision_id`；`serde_json` 往返一致。
- 验收命令：
  `cargo test --lib monitor::ticket_decision::tests`
  `cargo test --lib database::ticket_lifecycle`
- 风险：新增表在启动时创建；先在主库副本上验证 `CREATE TABLE IF NOT EXISTS` 与
  旧表共存，不在生产库直接试。

**WP2：提案写入 context（shadow）**

- 修改 `src/monitor/ticket_entry_proposal.rs`：
  - 在 `buy_zone::compute` 后生成 `DecisionContext`；`entry_mode` 映射：
    - `Trend::Bullish` → `Pullback`，使用 `entry_low..entry_high`；
    - `Trend::Bearish | Tangled` → `Breakout`，`trigger_level=ma5`；ma5 缺失 → `Unknown`；
    - `Regime::Emotion` 且 `source=p01_preopen` → `AuctionReference`：15:40 只建
      观察 context，`auction_ref=None`；09:25 由 `ticket_auction_price` 写入竞价
      参考价，输出 `ReferencePrice`，没有原始竞价/成交证据时不做可执行触发；
    - 无法判定 → `Unknown`，输出参考或 `NoDecision`，不得猜触发方式。
  - `confirmation` 明确写 `price_only`；实时行情没有量比字段，
    `missing_fields` 记录 `volume_ratio`，不得声称量能确认已执行。
  - `source_health` 由调用方传入的快照填充；首版至少区分
    `daily_bars / quotes / news / board` 四源，缺失写 `Unavailable`/`Partial`。
  - 新 context 以 `TICKET_DECISION_SHADOW=1` 写入 + 日志；旧 stage/事件行为不变。
- 修改 `src/bin/monitor/main.rs`：调用提案函数时传入 source health 快照；
  不改变推送。
- 测试：`entry_mode` 映射、`Unknown` 不触发、缺失字段进入 `missing_fields`；
  旧 `entry_proposed` 事件仍按原路径写入。
- 验收：shadow 日志出现 `decision_id`、`entry_mode`、`source_health`；
  用户可见推送内容零变化；`cargo test --lib monitor::ticket_entry_proposal::tests`。

**WP3：触发改为 EntryPolicy（双跑 + 灰度开关）**

- 修改 `src/monitor/ticket_entry_trigger.rs`：
  - `TriggerTarget` 增加 `decision_id`、`entry_mode`、`trigger_level`、`valid_until`、
    `source_health`、`evidence_grade`。
  - `warm` 优先读 `ticket_decision.latest_open_proposal`；旧 proposal 没有 context
    时标记 `legacy_context_missing`，不猜 mode，不参与新策略触发。
  - `judge` 改为 `EntryPolicy::evaluate`：
    - `Pullback`：`price` 进入 `price_low..price_high` → `Triggered`；
      跌破 `abandon` → `Invalidated`；其他 `NoDecision`。
    - `Breakout`：`price >= trigger_level` 且涨幅 `< 6%` → `Triggered`；
      跌破 `abandon` → `Invalidated`。
    - `AuctionReference`：没有原始竞价/成交证据 → `NoDecision`，只输出参考。
    - `Unknown`：不触发，只记录缺口。
  - `evaluate` 改用 `RealtimeQuoteCoverage`，保留 accepted/missing/rejected：
    部分缺失不静默跳过；整批不可用返回错误并记录 `SourceHealth::Unavailable`。
  - `record` 在同一事务内写 `ticket_decision` 状态 + `ticket_event`；
    失败回滚，不允许“事件写了、状态没写”。
  - 开关：`TICKET_ENTRY_POLICY=legacy|shadow|new`；默认 `legacy`，shadow 只记录
    差异，`new` 才改变用户可见触发。
- 修改测试：现有 `breaks_prev_high_triggers...` 拆成 `pullback_range...` 和
  `breakout_prev_high...`；新增 `pullback_does_not_wait_for_prev_high`、
  `unknown_mode_never_triggers`、`partial_quote_is_not_success`。
- 验收：
  `cargo test --lib monitor::ticket_entry_trigger::tests`
  shadow 对比：同一批票旧/新决策条数、漏触发、误触发、失效原因；
  在生产仍为 `legacy` 时，推送零变化。

**WP3.5：源健康与 P3.3（并行，不阻塞内核）**

- 修改 `src/monitor/watch_pool_monitor.rs` / `src/monitor/watch_pool_intraday.rs`：
  - 关联票和盘中报价改用 `RealtimeQuoteCoverage` 的 accepted/missing/rejected，
    记录 `attempt / success / failure / coverage`；不能再只数失败文本。
  - 批量请求前保持 trim、去空、去重；部分缺失不整批失败，整批不可用才报错。
- 修改 `src/monitor/ticket_watch_pool.rs` / `src/bin/monitor/main.rs`：
  - 新闻、资金流、板块三条入口分别写 `SourceHealth`；某源 `Unavailable` 时
    输出“该源不可用”，不要把它算成“今天没有候选”。
  - 观察池汇总日志增加 `news_health=... mf_health=... board_health=...`。
- 修改 `scripts/phase_acceptance.py`：P3.3 只有在 `success > 0` 或显式
  `source_unavailable` 时才允许非 FAIL；P1.1 分源报告，不允许板块单腿掩盖新闻/资金流。
- 验收：P3.3 的失败计数与成功计数同时出现；P1.1 每个来源都有健康状态；
  用户可见推送不因 shadow 改变。
- 边界：`board_member` 覆盖率不足和 `board_member_snapshot` 只有 2026-10-26
  起，不能用它做历史 PIT；这条仍标 `UNKNOWN`。

**WP4：proposal 状态投影与历史数据清理**

- 修改 `src/monitor/ticket_entry_trigger.rs`：
  - 到期写新事件 `entry_expired`，不再把到期伪装成 `entry_invalidated`；
  - 重新提案写 `entry_superseded`，建立新 `decision_id`；
  - 投影规则：最新 `entry_proposed` → Open；后续 `entry_triggered` → Triggered；
    `entry_invalidated` → Invalidated；`entry_expired` → Expired；
    新 proposal → 旧 proposal Superseded。
- 修改 `src/database/ticket_lifecycle.rs`：提供 `latest_proposal_status` /
  `list_active_proposals`；只读投影，不回写历史事件。
- 新增 `src/bin/ticket_dedupe.rs`：
  - `--dry-run` 列出重复活跃 code、ticket id、stage、最新事件；
  - `--apply` 只关闭较旧 ticket（`close_date` + `stage='exited'` + `duplicate_closed`
    事件），不删除行；
  - 先处理 `002696`/`002724`/`603278`，需 operator 明确批准后执行。
- 清理完成后再评估是否加“同 code 仅一张活跃 ticket”的部分唯一索引；
  现有重复未清理前不要加。
- 验收：重复查询返回 0；`ticket_decision` 当前状态与事件一致；
  `cargo test --lib monitor::ticket_entry_trigger::tests`。

**WP5：OutputContract 与模板**

- 修改 `src/monitor/ticket_auction_price.rs`：
  - `PriceLine` 增加 `OutputKind`；默认 `ReferencePrice`；
  - 文案 `买价` → `竞价参考价`；标题 `09:25 竞价买价` → `09:25 竞价参考价`；
  - 保留 `T+1 不可卖`，并增加“未核验成交/非下单指令”；
  - 09:25 把 `auction_price/auction_pct/tier` 写回对应的 `ticket_decision`
    （`AuctionReference`），作为参考价证据；没有原始竞价/成交数据时仍只写参考，
    不伪造可执行价或成交概率。
- 修改 `src/bin/monitor/push_templates.rs`：
  - `render_candidate_triggered`：`低吸参考` → `触发参考区间`；
  - `render_tomorrow_watch`：`低吸` → `参考区间`；
  - `render_holding_plan` / `render_holding_event`：保留风险阈值，但标明
    “风险参考线，不是成交承诺”；
  - 逐项按 6.10.1 的禁止词/必现词检查，不一次重写全部模板。
- 测试：
  - 每个模板四态：正常 / 无原始证据 / 有底仓 / 冲突或风险；
  - 证据不足时不得出现“买价、建议买入、低吸、保证成交”；
  - 必须出现“参考价/参考区间、证据不足/未核验成交、非下单指令”。
- 验收：`cargo test --bin monitor push_templates`；更新旧断言，不保留与新语义冲突的测试。

**WP6：单票证据包与审计 CLI**

- 新文件 `src/monitor/ticket_evidence.rs`：
  - 只读索引：`ticket_lifecycle`、`ticket_event`、`ticket_decision`、
    `delivery_decisions`、`push_log`、`stock_daily`、`market_regime_daily`、
    `attribution_benchmark_daily`、`advice_outcome_tracking`；
  - `EvidenceGap { field, source, blocked_conclusion }`；
  - 不做写入，不调用 `DatabaseManager` 的迁移路径。
- 新文件 `src/bin/ticket_audit.rs`：
  - `--db`、`--delivery-db`、`--code`、`--as-of`、`--out` 必填；
  - 使用 SQLite read-only（`mode=ro`）打开，避免污染生产；
  - 输出：`raw/`（SQL 查询结果 JSON + 源表/rowid/hash）、`timeline.jsonl`、
    `gaps.json`、`manifest.sha256`、`memo.md` 骨架；
  - 不把整库复制进证据包，不把派生表当原始证据。
- 新增脚本：
  - `scripts/ticket_audit_eval.py`：MFE/MAE、T+1/T+3/T+5、可成交/未成交、
    市场/板块/风格分解；缺数据写 `UNKNOWN`；
  - `scripts/ticket_control_group.py`：PIT 候选与匹配；当前候选全集不足时输出
    `BLOCKED`，不拿最终入池票冒充对照；
  - `scripts/ticket_evidence_audit.py`：只读证据包，重算哈希和关键字段，出
    PASS/PARTIAL/FAIL。
- 新增 `tests/fixtures/ticket_evidence/` 小样本；真实包写运行根
  `data/ticket_evidence/001216/2026-10-26/`，不入库。
- 验收：
  `cargo test --lib monitor::ticket_evidence::tests`
  `cargo run --release --bin ticket_audit -- --db <db> --delivery-db <delivery> \
   --code 001216 --as-of 2026-10-26 --out <out>`
  `python3 scripts/ticket_evidence_audit.py --pack <out>`
  `python3 -m py_compile scripts/ticket_audit_eval.py scripts/ticket_control_group.py scripts/ticket_evidence_audit.py`

**WP7：验收指标改造（与 WP6 同步）**

- 修改 `scripts/phase_acceptance.py`：
  - P2 从“有 entry_proposed”改为漏斗：
    `proposal / open / triggered / invalidated / expired / evaluated`，
    并单列 `trigger_rate`；0 触发在有评估的情况下不得直接判 OK；
  - P3.3 统计 `attempt / success / failure / coverage`，不再只数失败文本；
  - P1.1 分源：`news_candidates`、`mf_candidates`、`board_candidates` 各自报
    可用/不可用，单一来源不能掩盖另外两源断供；
  - P6 区分 `market_pct` 与 `board_pct`：`board_pct=0` 时标 `PARTIAL/UNKNOWN`，
    不把“市场等权超额”写成 alpha。
- 验收：`python3 scripts/phase_acceptance.py --days 5`，输出必须能解释每个 0。

**WP8：部署、shadow 与回滚**

- 顺序：
  1. 主仓 `cargo test` 限定目标 + `cargo check --lib --bin monitor`；
  2. `cargo build --release --bin monitor`；
  3. 同步改动源文件到运行根，`diff -rq` 确认无遗漏；
  4. 运行根 release 构建；
  5. `launchctl kickstart -k gui/$(id -u)/com.stockanalysis.monitor`；
  6. 验证 `bound root mode=production path=<运行根>`、migrations、shadow 日志；
     不把 PID/“启动成功”当行为验证。
- 灰度：
  - 第 1 阶段 `TICKET_DECISION_SHADOW=1` + `TICKET_ENTRY_POLICY=legacy`，只记录；
  - 第 2 阶段 `TICKET_ENTRY_POLICY=shadow`，比较差异；
  - 第 3 阶段只对 001216 或一个来源开 `new`；
  - 观察至少 5 个交易日、覆盖一次失效/到期，再讨论全量。
- 回滚：
  - `TICKET_ENTRY_POLICY=legacy` 立即回旧触发；
  - `TICKET_DECISION_SHADOW=0` 停止新表写入；
  - 保留旧 binary 和备份；新表可保留，不删历史。
- 上线后验收：
  - 用户可见推送在 shadow 阶段零变化；
  - `ticket_decision` 有 `decision_id`/`rule_version`/`context_json`；
  - `entry_triggered` 与 `entry_expired` 能区分；
  - 重放同一输入哈希一致；
  - 没有 `NoDecision` 被当成成功。

#### 11.11.5 文件级落点汇总

| 文件 | 动作 | 依赖 |
|---|---|---|
| `src/monitor/ticket_decision.rs` | 新增类型、纯 `EntryPolicy`、测试 | WP1 |
| `src/database/ticket_lifecycle.rs` | 新增 `ticket_decision` 表/API；不改旧列 | WP1 |
| `src/monitor/ticket_entry_proposal.rs` | 生成 context、entry_mode、source health | WP2 |
| `src/monitor/ticket_entry_trigger.rs` | 按策略分派、quote coverage、状态事务 | WP3/WP4 |
| `src/monitor/watch_pool_monitor.rs` | 关联票 coverage / 成功失败计数 | WP3.5 |
| `src/monitor/watch_pool_intraday.rs` | 盘中报价 coverage / source health | WP3.5 |
| `src/monitor/ticket_watch_pool.rs` | 新闻/资金流来源健康标记 | WP3.5 |
| `src/monitor/mod.rs` | 注册新模块 | WP1 |
| `src/monitor/ticket_auction_price.rs` | OutputKind、参考价文案 | WP5 |
| `src/bin/monitor/push_templates.rs` | 模板语义与四态测试 | WP5 |
| `src/bin/monitor/main.rs` | 调度、shadow 开关、source health 注入 | WP2/WP8 |
| `src/monitor/ticket_evidence.rs` | 只读证据索引/缺口 | WP6 |
| `src/bin/ticket_audit.rs` | 单票审计 CLI | WP6 |
| `src/bin/ticket_dedupe.rs` | 重复活跃票 dry-run/apply | WP4 |
| `scripts/ticket_audit_eval.py` | 路径/收益/成交评估 | WP6 |
| `scripts/ticket_control_group.py` | PIT 对照；不足则 BLOCKED | WP6 |
| `scripts/ticket_evidence_audit.py` | 独立重算/hash 校验 | WP6 |
| `scripts/phase_acceptance.py` | 漏斗/来源/归因验收 | WP7 |
| `tests/fixtures/ticket_evidence/` | 小样本回归 | WP6 |

#### 11.11.6 验收命令（目标形态）

```bash
cargo check --lib --bin monitor
cargo test --lib monitor::ticket_decision::tests
cargo test --lib monitor::ticket_entry_trigger::tests
cargo test --lib monitor::ticket_entry_proposal::tests
cargo test --bin monitor push_templates
cargo run --release --bin ticket_audit -- \
  --db /Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db \
  --delivery-db /Users/zhangzhen/.local/share/stock-analysis-runtime/data/durable_delivery.sqlite3 \
  --code 001216 --as-of 2026-10-26 \
  --out data/ticket_evidence/001216/2026-10-26
python3 scripts/ticket_audit_eval.py --pack data/ticket_evidence/001216/2026-10-26
python3 scripts/ticket_control_group.py --pack data/ticket_evidence/001216/2026-10-26
python3 scripts/ticket_evidence_audit.py --pack data/ticket_evidence/001216/2026-10-26
python3 scripts/phase_acceptance.py --days 5
git diff --check
```

当前这些命令中的新文件和新表尚未实现，不能把命令写进文档就当成可执行验收。

#### 11.11.7 需要拍板的事项

1. **是否允许新增 `ticket_decision` 表**
   推荐：允许。只加表、不改旧表列；代价是一次 schema 变更和数据库副本验证。
   备选：纯 `ticket_event` + JSON 投影；不改 schema，但没有约束、查询复杂、
   容易出现消费者再次各自解释。

2. **是否允许清理 3 组重复活跃 ticket**
   推荐：先用 `ticket_dedupe --dry-run` 出清单，再关闭较旧票；不删除历史行。
   代价：改变 6 张票的 stage，必须在备份后执行，并记录 `duplicate_closed` 事件。

3. **EntryMode 的第一版口径**
   推荐按本计划：Bullish→Pullback、Bearish/Tangled→Breakout、Emotion+竞价→
   AuctionReference、其余 Unknown。Unknown 不给可执行价，不猜。
   代价：短期内可能有更多 `NoDecision`/参考输出，但不再出现“回踩提案等昨高”。

4. **第一期范围**
   推荐只做 001216 + 一条价格路径 + shadow；不做全市场、不做 PIT 回填。
   代价：不能马上得出策略结论，只能先证明决策链可重放。

#### 11.11.8 明确不做与仍在阻塞的

- 不做：全量 CQRS/事件溯源、通用规则引擎、LLM 定价、自动交易、新推送渠道。
- 仍阻塞：
  - 原始集合竞价委托/逐笔/盘口（`data/auction_raw/` 不存在）；
  - 公告/财报全文、第二独立财务源；
  - 真实成交/排队/滑点数据；
  - 全市场候选与淘汰快照（对照组口径未成立）；
  - `board_member_snapshot` 只有 2026-10-26 起，历史 PIT 不完整；
  - P3.3 关联票成功/失败仍需按新覆盖率口径复验。

这些缺口不阻止 WP1–WP6 的 shadow 和证据包，但会阻止：
- 成交概率结论；
- 财报因果结论；
- 板块 alpha 结论；
- 策略普遍性结论。

#### 11.11.9 实施状态（2026-10-27 回写）

- WP0–WP3 已实施并提交：
  - `fab398a98`：运行时缺陷基线；
  - `804af9fdf`：DecisionContext、EntryPolicy、`ticket_decision`、提案 shadow、触发双跑；
  - `1e06d10a4`：EntryMode 仅 P01 情绪票走 AuctionReference；
  - `a754f93c9`：本计划与架构文档。
- 2026-10-27 已部署 shadow：`TICKET_DECISION_SHADOW=1`、
  `TICKET_ENTRY_POLICY=shadow`；`ticket_decision` 表存在，部署后 0 行，
  说明还没有新的提案运行。
- WP3.5/WP4 已实施、测试并部署（`6c80b6e86`、`eb502877f`）：
  - 行情 coverage 与 `news/board/mf` 三源健康；
  - `entry_expired`、`entry_superseded`、提案状态投影、重复活跃票只读 dry-run。
  - 没有改推送模板，没有清理重复票，没有切 `new`。
- 2026-10-27 18:34 重启后 `ticket_decision` 仍为 0 行；这是部署后还没有新的提案，
  不是 shadow 失败。第一次真实校验看下一交易日 15:40。
- WP6 已落第一版只读证据包（2026-10-27）：
  - `scripts/ticket_audit.py`：按票/日期导出 ticket、事件、decision、日线、regime、
    基准、投递决策和命中的 `push_log`，生成 `gaps.json`/`timeline.jsonl`/`manifest.sha256`；
  - `scripts/ticket_audit_eval.py`：只按证据包内数据计算 T+1/T+3/T+5、MFE/MAE；
    无 DecisionContext 或成交证据时固定 `INCONCLUSIVE`；
  - `scripts/ticket_evidence_audit.py`：独立校验 manifest 与 JSON 可解析性；
  - `scripts/ticket_control_group.py`：按 as_of 日线和 `board_member` 生成 PIT 对照；
    001216 无板块成分映射，只能退回同交易所+同涨跌幅带，状态为 `WEAK`，不当作合格对照；
  - 001216/2026-10-26 实跑：1 张 ticket、8 条事件、0 条 decision、4 个证据缺口，
    T+1 已观测为 -9.996%，但入场参考价仍为 `UNKNOWN`；对照组 37 只但状态 `WEAK`；
  - 证据包路径：运行根 `data/ticket_evidence/001216/2026-10-26`。
- 2026-10-27 追加修复并部署（`a9f67db3a` 之后的运行根 release）：
  - 同板块关联票行情批次失败时二分隔离坏代码，避免一个陈旧成分让整组 P3.3 空转；
  - `phase_acceptance.py` 的 P2 改为漏斗口径，窗口内 0 触发时标 `PARTIAL`，不再只因历史
    `entry_proposed` 存在就判达标；
  - P3.3 的真实源错误仍需下一交易日观察；重启后当前无盘中轮次，不能提前宣称修复。
- WP5、WP7、WP8 仍未实施：模板文案/OutputContract、验收漏斗、`new` 切换未做；
  `data/auction_raw`、完整 PIT 对照和真实成交数据仍缺失，相关结论继续标 `UNKNOWN`。
- 2026-10-27 晚继续落地（`a9f67db3a` 之后）：
  - WP6 Rust 版 `src/monitor/ticket_evidence.rs` + `src/bin/ticket_audit.rs` 已实现，
    实跑 001216/2026-10-26：1 ticket、8 事件、0 decision、4 gaps；Rust 包
    `data/ticket_evidence/001216/2026-10-26-rust` 通过独立 manifest 校验；
  - WP5 代码已落地但默认不启用：`output_contract.rs` + `TICKET_OUTPUT_CONTRACT=1`
    才切换“竞价参考价/触发参考区间/风险参考线”语义；默认仍保持旧推送，
    避免在 shadow 样本不足时改变用户可见文案；
  - P2 验收增加 proposal/open/triggered/invalidated/expired/superseded/evaluated
    与 trigger_rate；P1.1 增加三源健康明细；
  - 新增只读巡检 `scripts/ticket_ops_check.py`，并创建本地 cron
    `ticket-ops-check`（工作日 09:35/15:45，输出运行根 `data/ops_check/`）。
- 仍未完成：
  - WP5 激活（等 5 日 shadow 或 operator 明确豁免）；
  - WP6 fixture 回归、原始竞价/逐笔证据、完整 PIT 对照；
  - WP7 P1.1 news/mf 仍 0；P3.3 已在 2026-10-28 验证（见下）；
  - WP8 `TICKET_ENTRY_POLICY=new` 未切换，`ticket_decision` 仍 0 行。
- 2026-10-28 09:30 盘中验证：
  - P3.3 关联票 coverage 已恢复：45 轮 requested=2250 accepted=2242 rejected=8，
    `unavailable=0`，验收从“未达标”升为“达标”；
  - 主观察池 83 只 09:49:46 已恢复：`watch_main_isolated` requested=83
    accepted=83 / 3 次请求；原先整批 `no_verified_batch` 失败已消失；
  - 2026-10-27 全市场日线已补到 5,217 行（`tdx_day`），六只持仓收盘与券商价一致。
- 2026-10-28 P6 `board_pct` 落地：
  - 口径改为**同交易日板块成分股的收盘等权涨幅**，成员数 < 5 的板块不参与；
    不再用盘中 `board_ranking_daily.change_pct` 冒充收盘；
  - 2026-10-26 2,204 只、2026-10-27 2,280 只有值；最近 5 日合计
    board_pct 非空 4,484/14,166（31.7%），其余为成分快照缺失，保持 NULL；
  - 整日写入改为单事务，避免 5k+ 行 autocommit 拖慢；
  - `phase_acceptance.py --days 5` 当前为 **达标 10 / 部分 4 / 未达标 0**。
- 2026-10-28 资金流路修正：
  - `board_ranking_daily` 的 f62 只到 2026-10-21/10-23，已陈旧；
    观察池不再把 10-23 榜当 10-28 资金流使用，改为显式报
    `mf_health=unavailable`，避免用旧榜造候选；
  - f62 没有备用源（新浪无主力净流入），未补造数据。
- 2026-10-28 WP6 回归：
  - `ticket_evidence` 新增 fixture 端到端测试：临时主库/投递库/推文目录
    → 证据包文件、manifest、gaps 全部生成，5 个测试通过；
  - 001216/2026-10-26 重新导出证据包 `2026-10-26-board` 通过 manifest 校验；
    该票没有板块成分，`board_pct` 仍为 NULL，未补造。
- 2026-10-28 自检：
  - `ticket_ops_check.py` 只解析当前 monitor 进程启动后的 coverage；
    11:57 结果为 available=8 / partial=2 / unavailable=0，仍因
    `ticket_decision` 无样本标 PARTIAL。
- 2026-10-28 盘中行情隔离补齐：
  - `ticket_entry_trigger` 与 `watch_pool_intraday` 也改为任意整批失败先二分隔离，
    不再只处理 `no_last_traded_price`；否则 `no_verified_batch` 会让触发确认/
    盘中选票整组停跑；
  - 运行根 release 已重启，等待 13:00 后盘中轮次验证。
- 2026-10-28 触发区间回退：
  - 13:27 重启后 `[触发确认] 预热日=2026-10-28 标的=45 跳过=27`，
    此前为 `标的=0 跳过=72`；
  - `buy_zone` 当日无区间时回退到最近一次 `entry_proposed` 事件里的
    `low-high` 原文区间，不补价；解析失败仍跳过，不猜。
- 2026-10-28 触发记账修复：
  - shadow 临时 context 不再带伪 `decision_id`；
  - `entry_triggered` 事务成功后才写 `candidate_trigger_selection`，
    事务失败不会留下孤儿候选；
  - `ticket_entry_trigger` 12 个测试通过；运行根 release 构建 8m11s，
    PID 89930，14:06:39 `startup_health_check status=ok`；尚无 14:05
    之后的真实触发命中，P2 仍待观察。
- 2026-10-28 触发实测（14:13）：
  - `001331`、`601598`、`601808` 三条 `entry_triggered` 成功记账；
  - `data/push_log/2026-10-28/141358...` 等文件包含三条「⚡ 突破确认」正文，
    说明事件不仅落库，也进入了推送日志；
  - P2 按票日去重后为 `triggered=3`、`trigger_rate=5.6%`；原始事件 9 条
    （旧二进制重复记账），batch1.4 已达标；
  - P2 仍标 PARTIAL，因为 `evaluated=0`，尚无 T+1 结果，不能算闭环。
  - `phase_acceptance.py --days 5` 当前为 **达标 11 / 部分 3 / 未达标 0**。
- 2026-10-28 触发去重修正（14:31）：
  - 14:13-14:29 旧二进制按变化的 `basis`（含现价）做幂等，导致
    `001331` 4 条、`601598` 3 条、`601808` 2 条重复 `entry_triggered`；
  - 已改为按 `ticket_id + 当日 + event_kind` 去重（`fbdc981e2`），
    不再把现价放进幂等键；
  - 已产生的重复事件保留未删，等待人工确认后再做数据清理；
    P2 的当前 `triggered` 计数含这些重复，不能当作独立样本数。
  - `ticket_entry_trigger` 测试补到 13 个（含去重回归）。
- 2026-10-28 15:40 观察池未生成：
  - 15:25 重启后 `startup_health_check status=degraded`；
  - 到 16:40 `data/watch_pool/2026-10-28` 仍不存在，`ticket_decision`
    仍 0 行，`stock_daily` 的 2026-10-28 也仍没有全市场行；
  - 期间 monitor 长时间 100% CPU，`sample` 显示热点在
    `database::news_ai::global_critical::validate_rows`：每条新闻候选都重扫
    26,992 行不可变链；
  - 已提交 `e204d40d5`，按链头 `MAX(seq)+record_hash` 缓存校验结果，
    append 后主动失效；`database::news_ai::global_critical::tests` 1/1 通过；
    运行根 release 已编译，但未重启，当前 PID 4955 仍是旧二进制；
  - 后续实测发现缓存键查询的 `seq` 别名触发 SQLite “no such column: seq”，
    且 append 后全量失效会让每个新候选重扫；已用 `b703e0ae9` 改标量查询、
    `efed2e4da` 改 append 后增量更新缓存，BR-172 恢复 `failed=0`；
    19:41 重启后 PID 41844，等待 21:30 日线。
  - 因此 WP8 shadow 样本仍只有 0 个 `ticket_decision`，不能推进切 `new`。
- 2026-10-28 18:09 观察池补跑结果：
  - 观察池生成 16 个候选、`opened=15 appended=1`，但
    `[入场参考] scanned=20 proposed=0 overheated=2 no_data=16 emotion_phase=2`；
  - 根因是 15:40 的提案轮次早于当日日线落库，`buy_zone` 没有当日 bar，
    16 只票被判 `no_data`，此前的实现不会在 21:30 日线后重试；
  - 已提交 `200a008ff`：`full_universe_bars_loop` 在日线成功/已有 marker
    两条路径都调用 `retry_entry_proposals_after_daily`，按原有同日幂等重跑；
  - 运行根 release 已重编译并重启，PID 28542；等待 21:30 日线落地后验证
    是否产生第一批真实 `ticket_decision`。
- 2026-10-28 21:55 首批 shadow 决策落库：
  - `stock_daily` 2026-10-28 由 TDX 导入 5,217 行，但 `ma5/ma10/ma20`
    全为 NULL；`[入场参考]` 仍是 `no_data=14`；
  - 已提交 `aff7c3e31`：`daily_bars_indicators::recompute_ma_for_date`
    用 stock_daily 自身历史收盘补算 MA/量比，并接到日线后/已有 marker 两条路径；
  - 21:55 日志 `[日线均线] 重算完成 rows=5217`，随后
    `scanned=20 proposed=10 overheated=8 no_data=0 emotion_phase=2`；
  - `ticket_decision` 首次 10 行，`entry_proposed` 今日 10 条，active
    `entry_proposed` 77；样例 source_health 为 daily_bars=available、
    news=stale（10-14）、board=available、quotes=partial，
    `confirmation=price_only`、`missing_fields=["volume_ratio"]`；
  - `ticket_new_gate` 仍 `BLOCKED`：只有 2026-10-28 一个 decision 日期，
    至少还需 4 个交易日样本。
- 2026-10-28 新闻源陈旧检测：
  - `news_ai_assessment` 最新只到 2026-10-14，观察池不再把它当成
    “窗口内 0 条催化”，而是显式报新闻来源不可用；
  - 这会让 15:40 的 P1.1 从“静默 0”变成 PARTIAL，属于预期。
- 2026-10-28 P6 时序修正：
  - `refresh_attribution_benchmark_if_needed` 在 `with_board=0` 时不写完成
    marker；15:40 板块成分建好后补跑一次 P6，避免 15:30 先写空 `board_pct`
    后永久不再重算。
- 当前仍不能算完成：P1.1 news/mf 仍 0；P2 仍 0 触发；
  WP5/WP8 激活门槛未过；P6 只覆盖有成分快照的两天。

- 2026-10-29 选股时点上下文（shadow，不改变触发）：
  - 新增 `src/monitor/selection_context.rs`：从 `stock_daily` 的
    `date <= as_of` 日线计算 `pre5/pre10/pre20`、`dist_hi60`、
    `position_60d`、`limit_up_streak`；窗口不足写 `None`，不补 0；
  - `DecisionContext` 增加 `selection` 与 `extension`（serde 默认值），
    `extension` 带 `selection_v1` 观察口径版本；现有旧 context 反序列化为
    `Unknown`，不会被当成 Normal；
  - `ExtensionPolicy` 只派生观察状态：
    `pre20>20%`、`dist_hi60>-5%`、`pos60>70%`、连续涨停≥2；
    这些阈值只写入 context/日志，不参与 `EntryPolicy` 触发，也不改变推送；
  - `ticket_entry_proposal` 在每个提案生成时写
    `[入场参考][selection]` 日志，并把字段写入 `ticket_decision.context_json`；
    `selection_context` 读取失败时记录 `missing_fields=["selection_context"]`，
    提案本身继续，不伪造位置数据；
  - 验收：`monitor::selection_context::tests` 4/4、
    `monitor::ticket_decision::tests` 14/14、
    `monitor::ticket_entry_trigger::tests` 13/13；
    `cargo check --lib --bin monitor` 通过。
  - 边界：2026-10-28 已落库的 17 条 `ticket_decision` 没有 `selection` 字段，
    只能显示 `Unknown`；需要在运行根部署后产生的新提案才会写入
    `pre20/dist_hi60/pos60`。不回溯修改历史 context。
  - 后续：至少观察 4~6 周，对比 `Extended` 与 `Normal` 的 T+1/T+3/T+5、
    MFE/MAE 和相对板块超额，再讨论是否把它变成闸门；当前不改
    `TICKET_ENTRY_POLICY=shadow`，也不切 `new`。
  - 2026-10-29 10:59 部署：运行根 release 构建 8m28s；PID 42012；
    10:59:26 `bound root mode=production`；11:01:58 `core_database_bind=ok`
    （147s）；11:01:59 `startup_health_check=degraded`，同段日志有
    `opening_static_ready=false ... failed_routes=BoardConstituents`，
    属于既有诊断路由问题，未在本次改动中处理；
    重启后 `ticket_decision` 仍为 17 行（均为 2026-10-28 旧 context），
    没有回填 `selection`；新提案会在下一次 15:40/日线后轮次写入。
  - 持续巡检：新增本地 cron `selection-shadow-check`（job `db7ed9d00ba5`），
    交易日 15:55 与 21:55 运行 `ticket_ops_check_cron.sh`；报告写到
    运行根 `data/ops_check/latest.json`，包含
    `ticket_decision.dates/selection`、`entry_events`、`selection_log`、
    `warnings/critical`。该任务只读，不推送、不修改生产数据。

## 11.12 2026-10-29 15:50 验收状态

- P2 `evaluated=0` 不是“没有回填”，而是窗口内 87 条建议还在 T+5
  观察期；`phase_acceptance.py` 现在同时显示 `pending`，避免把
  “未到期”误报成“闭环失败”。2026-10-22 及更早的已回填记录不计入
  最近 5 个事件日的窗口。
- `ticket_new_gate.py` 仍为 BLOCKED：17 条 decision 只有
  `2026-10-28` 一个日期，要求 5 个 decision 日期；24 条触发事件、
  36 条终态事件。gate 输出现在另附 `selection_known=0` /
  `extension_states={"missing":17}`，明确这是旧 context，而不是
  “SelectionContext 没有采集”。不能因为“有触发”就切
  `TICKET_ENTRY_POLICY=new`。
- 15:49 运行根仍没有 `data/watch_pool/2026-10-29` marker，17 条
  `ticket_decision` 仍全是 10-28。15:30 的盘后复核尚在跑；15:40
  观察池代码条件是 `now >= 15:40` 且带持久 marker，正常情况下会在
  当前主循环轮次结束后补跑，不是“当天没有提案”的结论。等本轮结束
  或 21:30 日线后补跑再验收。
- WP5 OutputContract 仍只处于 shadow，尚未切用户可见输出；WP8 的
  5 日门槛没有变化。P1.1 news/MoneyFlow 仍是外部数据可用性问题，
  未用旧数据填充。

## 11.13 2026-11-03 21:50 P2 验收口径与部分回填

- `phase_acceptance.py` 的 P2 不再用最近 5 个事件日当胜率窗口：改用最近
  10 个**完整日线日**（>=800 行）作为成熟样本窗，只统计
  `push_kind='EntryProposal'`；`trigger_rate` 按提案票去重，不再出现 >100%。
- `advice_outcome_backfill` 先写 T+1/T+3，`outcome_filled_at` 保持 NULL，
  避免 10-28 之后的数据被 T+5 观察期整体挡住；T+5 到齐后再覆盖为完整结果。
- 21:46 手工跑 `advice_backfill --date 2026-11-03`：
  `scanned=117 filled=0 partial=98 not_mature=117`。10-28/29/30/11-02 已写入
  T+1（部分含 T+3）；10-27 的 T+5 仍只有 4/5 个交易日有数据，不能算完成。
- 21:46 P2：`evaluated=165 complete=87 partial=78 pending=74`
  `entry_t1=51/165 (30.9%, avg=-1.08%)`、`entry_t3=38/124 (30.6%, avg=-2.89%)`、
  `trigger_rate=62.2%`。P2 显示“达标”只代表已有可用 T+1/T+3 样本，
  **不代表 T+5 已闭环**；`partial` 行仍需等 T+5。

## 十二、下一批计划（2026-10-31，基于 10-21~10-30 一周数据）

### 12.1 本期数据基线

- 提案 130 只（10-21~10-30，7 个提案日），触发 38 只（29.2%）；
  剔除 10-21/22 两批「触发引擎上线前」的 37 只后，转化率 40.9%（38/93），10-28 批 64.7%。
- 死票 67 只：超时 45（67.2%）、价格跌破 22（32.8%）、涨停 0。
  超时语义被拆成 `entry_invalidated`(23) 与 `entry_expired`(22) 两个 kind，按 kind 统计只剩 51.1%。
- 触发后 D+1 只有 18 个样本，全部落在 10-29(-2.59%) 与 10-30(-3.03%) 两个普跌日；
  原始胜率 22.2%，同日超额胜率 50.0%、均值 +0.19%，与未成交组无差异 —— **本期不能用来判定选股优劣**。
- 触发判据 `judge_legacy` 只判 `price >= 昨高 && 当日涨幅 < 6%`（`ticket_entry_trigger.rs:490-503`，
  默认 legacy 在 `:52`；生产 `.env` 为 `TICKET_ENTRY_POLICY=shadow`，`ticket_decision.entry_mode` 全为 legacy）。
  12 笔「回踩 ma10」提案 12/12 在区间上方成交，中位贵 5.7%、最高 18.9%；23/38 的展示触发位与触发日实际昨高不一致。
- `board_rotation_pm`（14:50 盘中通道）19 次触发，但 `watch_pool_perf.rs:164` 的 source 白名单不含它，
  周报 `ticket_weekly_report.rs:152` 归入「其它」——这条通道目前没有独立胜率。
- `ticket_decision` 现有 3 个决策日（10-28/29/30），`scripts/ticket_new_gate.py` 要求 5 个，
  **最早 2026-11-04 才满足 WP8 切换条件**。

### 12.2 批 6：数据可信 + 度量闭环（11-02，约 1.5 天）

状态（2026-10-31）：脚本侧已实施并由 cron 实跑验证；`watch_pool_perf` / 周报的 pm 映射已改，
单测通过（周报 7/7、`watch_pool_perf` 4/4），尚未 release 部署（不影响脚本巡检）。

1. ops check 增加「当日应到」断言：交易日 15:45 / 21:55 检查
   `stock_daily[今天]` 覆盖率、`paper closes[今天]` 是否存在、当日关键推送是否发出；
   缺任一 → `status=FAIL` 并推送飞书（现在 `deliver=local`，只落盘不通知）。
   依据：10-30 22:57 巡检 status=OK，但当天日线 0 行、paper 收盘失败。
2. `ticket_decision_not_updated_today` 改为 15:37 之后才告警（09:35 时当天决策尚未生成，属误报）。
3. `board_rotation_pm` 纳入 `watch_pool_perf` 与周报来源映射。

验收：10-30 这类「全绿但缺数」不再出现；pm 通道出独立 D+1/D+3 胜率。

#### 12.2.1 批 6 实施记录（2026-10-31）

| 项 | 落点 | 实际动作 |
|---|---|---|
| 1 当日应到 | `scripts/ticket_ops_check.py` | 新增 `expectations`：按当地时刻阈值判断到期（09:10 盘前推送、10:00 持仓计划、15:52 观察池 marker、16:10 明日计划、21:30 全市场日线、21:45 paper 收盘），未到期记 `not_due`；到期缺失进 `critical` → `status=FAIL`。项含 `stock_daily[基准日]>=800`、paper 收盘、观察池 marker、`PreopenNewsHot`、`HoldingPlan`、`TomorrowWatch`、明日计划归档。paper 收盘从 `paper_ledger_event.Marked.marks[].source` 的 `qualified_daily_close_v1.price_date` 取最新；缺失时从日志尾部抓 `[PaperLedger-account] paper close unavailable date=…: 原因`。 |
| 1 飞书 | 同上 + `ticket_ops_check_cron.sh` | `--notify fail`：只推 FAIL，按 `(基准日, 失败 key 集合)` 去重，落 `data/ops_check/alerted/<date>.json` 与 `notify.log`；经 magiclaw CLI（`FEISHU_TO`/`MAGICLAW_BIN` 从运行根 `.env` 读取）。手动巡检用 `--notify dry-run`。 |
| 1 cron 入口 | `~/.hermes/scripts/ticket_ops_check_cron.sh` | 改为 `exec` 仓库内脚本，避免两处实现漂移；两个既有 job（09:35/15:45、15:55/21:55）继续复用。 |
| 2 决策新鲜度 | 同上 | `ticket_decision_not_updated_today` 只在 15:37 之后且 `stock_daily[今日]>=800` 时告警；日线未落地时记 `ticket_decision_pending_daily_bars`，不再把 09:35 的正常空窗算成失败。 |
| 3 pm 通道 | `src/monitor/watch_pool_perf.rs`、`src/monitor/ticket_weekly_report.rs` | perf 来源白名单加入 `board_rotation_pm`；周报来源标签加「盘中轮动」，不再归入「其它」。 |

实测：

- `python3 scripts/ticket_ops_check.py --expect-date 2026-10-30 --notify dry-run` →
  `FAIL`，唯一 critical 是 `paper_close`：`最近收盘 2026-10-29，缺 2026-10-30；日志：… [002131] 2026-10-30 成交额无效: 0`。
  `TomorrowWatch` 因归档存在判 ok，但记 warning `tomorrow_plan_delivery_not_audited`（已知 B.5 直推路径）。
- 2026-10-31 19:31 经 Hermes cron 实跑一次：magiclaw `exit=0 send ok (feishu)`，
  `message_id=5db35b5e-…`，`alerted/2026-10-30.json` 写入 → 通知链路已闭环。
- `board_rotation_pm` 在库里有 **49 张票**（2026-10-26~10-30），此前 perf/周报完全没统计这条通道。
- `cargo test --lib monitor::ticket_weekly_report` → **7 passed / 0 failed**；
  `cargo test --lib monitor::watch_pool_perf` → **4 passed / 0 failed**（含 pm 标签回归）。

上线（2026-11-01 13:25，修正后）：

- 基线提交：`ab4972b13`（批6 巡检/审计 + pm 标签 + 文档）、`9ffd5a348`（paper 跨日补记 + 腾讯日线归一）。
- 第一次 13:00 部署踩坑：在主仓 `cargo build`（未设 build root）后把 binary 拷到运行根，
  二进制嵌入的是 `Desktop/Quant/stock_analysis`；launchd 启动卡在 `open`（Desktop TCC），
  无业务日志。已回滚到 `monitor.bak-20261101-1300`（旧 PID 19820），生产未受影响。
- 正确构建：只把 `watch_pool_perf.rs`、`ticket_weekly_report.rs` 复制到运行根（**不要 `cp -p`**，
  保留主仓 mtime 会让 cargo 直接跳过重编），在运行根 cwd `cargo build --release --bin monitor`
  （16m32s，54,531,400 bytes）；`strings` 校验只含运行根路径、`Desktop/Quant` 计数 0。
- 重启后 PID 24607，启动日志 `bound root mode=production path=/Users/.../stock-analysis-runtime`，
  13:28:53 `数据库初始化完成`、13:28:54 `startup_health_check status=ok`、13:28:56 `观测订阅已建立`；
  BuildIdentity 漂移 WARN、周末 `NewsFlashStale` 均为观测，不阻断。
- 新二进制已含 pm 标签；11-06 周报是首次可验证点。

#### 12.2.2 批1.3 竞价数据拿不到：根因与修复（2026-11-01）

`auction_watch::observe` 把**全部活跃票 + 持仓**塞进一个 op 61
`CurrentAuctionObservations` 请求。实测边界：

- 2026-10-27 活跃票 82、加持仓去重后 **83 只成功**（`[竞价观察] 标的=83`）；
- 2026-10-28 活跃票 101、10-29 118、10-30 116，`[竞价观察]` 全部
  `outcome=invalid_request`、`retryable=false`、`accepted=0 rejected=1`；
- 同一时段 P-02 的 op 61 请求 `accepted=39` 成功，说明 op 61 本身正常；
- 本地 `external_v1.rs` 对 op 61 没有长度校验，拒绝在对端；边界落在 83~101 之间，按 100 处理。

结论：不是网络抖动、不是 stage 错误，是**单请求标的数超过对端上限**；观察池涨到 101 后
每天 09:25 必然失败，20 秒重试不会成功。

修复：`MAX_AUCTION_INSTRUMENTS_PER_REQUEST = 50`，按 50 分片请求并合并记录；
2026-11-01 17:13 运行根重编上线，PID 56309，启动检查 ok。

2026-11-02 09:25 实测（修复后首个交易日）：`[竞价观察]` 正常输出全池，
`[竞价买价] emotion=46 quoted=42 skipped_high=4 errors=0`；`phase_acceptance --days 5`
从 9/4/1 变为 **10 达标 / 4 部分 / 0 未达标**，批1.3 由“未达标”转为“达标”。
分片修复已验证，不再列为待修项。

#### 12.2.3 2026-11-03 竞价再次失败：`auction_unmatched=null`

11-03 09:30 的日志：

```text
[竞价观察] 拉取失败, 下一轮重试: op 61 竞价观测获取失败 (chunk 1):
CurrentAuctionObservations data gateway failed reason_code=invalid_evidence
auction record fields invalid: invalid type: null, expected f64
(field=auction_volume_ratio expected=f64 actual=map raw={"unit":"Decimal","value":1.1459})
```

根因不是分片，也不是 `auction_volume_ratio` 的 map 形态：

- `auction_unmatched` 在同一批记录上返回了 `null`；
- `AuctionWire` 把它声明成必填 `f64`，serde 报 `invalid type: null, expected f64`；
- `locate_numeric_field_mismatch` 先跳过 null，再命中合法的
  `auction_volume_ratio` map，所以诊断文本把字段名误导成 `auction_volume_ratio`。

修复：`auction_unmatched` 改为 `Option<f64>`，null 保留为未知，不补 0；
`auction_volume_ratio` 的 `{value,unit}` 兼容解析保持不变。

验证：`data_gateway::current_auction_observations::tests` **4 passed**，
新增 `live_auction_accepts_null_unmatched_and_map_ratio`。
状态：代码已提交 `58e019e0e`；2026-11-03 16:31 运行根 release 已包含并重启（PID 71253），
当天 09:25 的终态已过窗口，本次修复只能保证下一个交易日 09:25-09:32 不再因该字段失败。

边界：交易日判定只用「工作日」近似，没有节假日表；2026 年 11-12 月无公休，之后遇到节假日需先补日历或临时停跑。
paper 收盘到期时间从方案里的 15:45 改到 21:45：实测 10-27/10-28/10-29 分别在 21:23/21:35/21:35 才确认（依赖当日合格日线），15:45 检查会每天误报。
`TomorrowWatch` 的投递审计缺口是已知 B.5，本批只提示不拦截。

新发现（未修）：paper close 只在「当天是交易日」时尝试一次失败后重试，跨日后不再补。
10-30 因 `stock_daily[002131].amount=0` 被 BR-092/BR-171 拒收，`paper_ledger_event` 的最后一个
收盘停在 10-29；10-31（周六）不会回头补。要修需要新增「最近 N 个交易日补齐」调度，
并先解决 002131 的 amount 来源（TDX 该行 amount=0，provider 同样报成交额无效）。

补充（2026-10-31 实测）：amount 可以从 Windows ExternalV1 取到，关键是使用**运行根**的
`client-bundle`，仓库里的 `client-bundle/connection.json` 是旧 bundle（会报「服务不可用」）：

```bash
GRPC_MARKET_CLIENT_BUNDLE=/Users/zhangzhen/.local/share/stock-analysis-runtime/client-bundle \
  target/release/external_bars_import --codes 000001,002131,600000 \
  --date 2026-10-30 --window-days 10 --dry-run
# 000001 amount=Some(2152393886.36) / 002131 amount=Some(1164520393.37) / 600000 amount=Some(647741482.86)
# provider=Tonghuashun（Hithink 臂，不是 TDX）
```

`external_bars_import` 只补缺、不覆盖已有行；修复 10-30 的零 amount 需要先导入 scratch DB 再回填，
或给该工具加 `--repair` 模式。paper close 不能简单回填：`settle_closing_valuation_on` 要求
`china_day(now) == price_date`，在 10-31 无法诚实地补 10-30（伪造 `observed_at` 会破坏账本语义），
需要单独的正式补记决策。

已回填（2026-11-01 00:24）：5 只 paper 持仓的 10-30 amount 用 ExternalV1（`hithink-web`）修正——
002131 1,164,520,393.37 / 002421 1,060,797,281.06 / 600396 462,707,533.58 /
600667 1,899,784,266.24 / 600703 810,089,481.77；改前已校验 OHLCV 与库内 Tencent 行一致。
全市场其余 **5,212 行仍为 0**；scratch 导入在 2026-11-01 00:27 跑到 200/5,231，
预计约 1 小时，完成后按 close/volume 容差回填，不动不匹配的行。

全市场修复结果（2026-11-01 01:10）：

- scratch 拉取 5,216/5,231，11 只失败（7 只数据连续性拒绝 + 4 只北交所不覆盖）；
  回填 5,211 行，5 只已手工修过跳过，最终 `stock_daily[2026-10-30]` 零 amount 只剩
  **002731 一只**（provider 返回连续性失败，未补造）。amount 合计 1.674 万亿元。
- 发现并修复第二个单位错误：腾讯 K 线对 **688/689（科创板）的 volume 返回股、其他板块返回手**。
  10-30 的 616 只科创板行 volume 被写成股，`volume_ratio` 放大 100 倍（688001 显示 4.82，
  实际 1.06）。已用 ExternalV1 的手口径 volume 覆盖这 616 行并重算 volume_ratio；
  `scripts/tencent_day_backfill.py` 已加 688/689 的 `/100` 归一化，避免下次兜底再犯。
- 数据来源标记：修复行统一写 `data_source='hithink-web'`，后续 TDX 盘后导入会用
  `ON CONFLICT` 覆盖；在那之前，10-30 的 OHLCV/amount 来自 Hithink，volume 已归一到手。

正式补记（2026-11-01 01:04，operator 批准）：

- 新增 `paper_ledger_runtime::repair_closing_valuation_from_stock_daily` + `bin paper_close_repair`：
  只读 `stock_daily`，要求 close>0 且 amount>0；写入的 `Mark` source 带 `repair=true` 和实际补记时刻，
  `as_of` 固定为历史收盘时间，保证 `closes` 的键仍是 10-30。
- 实跑：5 只持仓，`as_of=2026-10-30T15:00+08:00`，event `seq=24`、`version=24`、
  `event_hash=b5c19777…`；paper close 10-30 = **44,110.94**。再跑 dry-run 返回 `already_closed=true`。
  复核：`ticket_ops_check.py --expect-date 2026-10-30` → `status=OK`，paper_close latest=10-30、5 marks。
- **重要边界**：paper ledger 的库存与券商不同——002421 是 1000 股（券商 2000）、
  600396 是 2000 股（券商 1000），且没有 001216/601598。所以 44,110.94 是 paper 账本口径，
  不是券商的 41,235.36；要镜像真实账户需要另做库存重建，不能用这次补记代替。

库存重建状态（2026-11-01，operator 批准“两项都做”后核查）：

- 用户账户层已经镜像：`user_position_snapshot` id=58 与 `stock_position` 的 7 只
  （001216/002131/002421/600396/600667/600703/601598）与券商一致。
- paper ledger 仍是 5 只、且 002421/600396 数量与券商不同；**不能原地改库存**：
  `paper_snapshot_activation` 要求 `image_path`/`snapshot_evidence`/`import_receipt` 三份证据及其哈希，
  10-30 只有文本导入，`data/private_evidence` 没有对应目录，现有 proof 仍是 2026-10-09 的 5 只。
- 2026-11-01 又验证了“新建 epoch”这条路：临时写 `paper_ledger_reseed`，用文本快照构造
  `SeedManifest` 并 apply，返回 `InactiveEpoch`。原因在 `paper_ledger::apply` 第 493 行：
  Seed 也要先过 `require_v1_owner_on`，新 binding 不在已安装的 activation proof 里；
  而 `paper_snapshot_activation::prepare_on` 在 proof 已存在时只接受与旧 request 完全相同的请求，
  任何新账户/新种子都会 `IdentityConflict`。**当前 V1 合同是单例，没有原地重建/新 epoch 的入口。**
  该临时 bin 已删除，未写入任何账本事件。
- 要真正重建 paper 库存，需要新增 rebind 合同（新 proof generation 或显式 close→new owner，
  含迁移、测试、monitor 重启），不是补一条 Mark 或改 `.env` 能完成的。

002731：operator 2026-11-01 批准保持 `amount=0`（provider 连续性失败，不补造）；
金额型统计应把它排除，不能当 0 参与均值。

### 12.3 批 7：触发内核（11-03 ~ 11-06，约 3 天）

1. 先用现有 shadow 差异日志（`ticket_entry_trigger.rs:574-586`）统计「区间外触发」占比，不改逻辑先出数。
2. `judge` 增加 `price <= entry_high` 约束；摘要统一用触发日 `prev_high`，不再用提案时点的 trigger_level。
3. 11-04 gate 满足后切 `new`，A/B 对照 2 周；切 `new` 前确认 09:25 竞价链路是唯一触发入口
   （`AuctionReference|Unknown` 在 new 模式下会 `NoDecision`）。

验收：成交价落在提案区间内的比例 ≥ 90%。

#### 12.3.1 7.1 实测（2026-10-31，先出数未改逻辑）

新增只读脚本 `scripts/ticket_trigger_audit.py`（`--db --since --until [--json]`），
从 `ticket_event.entry_triggered.summary` 的「现价 / 区间」逐条判定；
同一票同日多事件按 `(ticket_id, date)` 去重（旧二进制重复记账）。

```bash
python3 scripts/ticket_trigger_audit.py \
  --db /Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db \
  --since 2026-10-20 --until 2026-10-31
```

基线（2026-10-20~10-31）：

```text
事件 49 → 票日 43 → 独立票 38（与 12.1 的「触发 38 只」一致）
区间内 2｜区间上方 39｜区间下方 2｜解析失败 0
区间上方占比 90.7%｜区间外占比 95.3%
上方偏离：中位 +4.66%｜P90 +14.70%｜最大 +19.63%
board_rotation    内 1 / 上 19 / 下 2
board_rotation_pm 内 1 / 上 20 / 下 0
```

含义与代价：

1. **90.7% 不能直接当成回踩提案失效率**。按 `ticket_decision.entry_mode` 回看
   （取触发日之前最近一条决策）拆分 43 个票日：

   ```text
   无 context（旧票） 23：上 20 / 下 2 / 内 1
   breakout          15：上 14 / 内 1
   pullback           5：上 5 / 下 0 / 内 0
   ```

   区间上方主要由「无 context 旧票 20 + breakout 14」构成；breakout 以昨高为触发位，
   落在 ma 区间上方是判据设计，不是回踩失效。真正与提案区间冲突的是 pullback 的 5 个
   （加上文档 12.1 的 12 笔回踩提案口径，二者不是同一分母）。
2. 若把 `price <= entry_high` 直接加到 legacy 判据，43 个票日只剩 **2 个**仍触发
   （4.7%），等于同时关掉回踩与突破通道；这不是「提高质量」，是改变产品行为。
3. `EntryPolicy` 的 `Pullback` 分支已经要求价格进入区间（`ticket_decision.rs:354-362`），
   `new` 模式下回踩型本来就不会在区间外触发；Breakout 分支只判 `price >= trigger_level`，
   没有上沿。7.2 的 `price <= entry_high` 对 Breakout 不成立——Breakout 的 `entry_high`
   是 ma5，而触发位是昨高，两者语义不同；先定 Breakout 的价格窗口，再谈加帽。
4. 建议顺序：先按 entry_mode 分模式统计触发率/区间外比例，再决定 Pullback 与 Breakout
   各自的价格窗口；在 `new` 切换前不改 legacy 的输出行为。切 `new` 的门槛仍是
   `ticket_new_gate.py` 的 5 个决策日（最早 11-04）。

脚本只读，可随时重跑；缺失区间/现价的样本计入 `unparsed`，不补值。

#### 12.3.2 7.2 第一版：Breakout 追高上限（2026-11-02）

不改原方案的 `price <= entry_high` 统一约束（已由 7.1 证明会把 43 个票日砍到 2 个）。
按 entry_mode 拆开后，第一版只补 Breakout 缺口：

- Pullback：`EntryPolicy` 已要求价格落在 `price_low..price_high`，本次不改；
- Breakout：在 `price >= trigger_level` 基础上增加
  `price <= trigger_level * (1 + 5%)`，超过记 `above_breakout_chase_cap`；
- 原 `当日涨幅 < 6%` 上限保留；
- 5% 只是 shadow 观察起点，不是最终阈值；`TICKET_ENTRY_POLICY=shadow`
  下只记录旧/新差异，不改变用户可见触发；
- legacy 路径完全不变，回滚不需要改数据。

实现：`src/monitor/ticket_decision.rs` 的 `MAX_BREAKOUT_CHASE_PCT=5.0`；
单测 `breakout_rejects_chase_above_the_cap`。
验证：`monitor::ticket_decision::tests` 15 passed；
`monitor::ticket_entry_trigger::tests` 13 passed。
状态：代码已提交 `4e85563e5`；2026-11-03 16:31 已同步到运行根并随 release 重启（PID 71253），
`TICKET_ENTRY_POLICY=shadow` 保持不变；次日按 shadow 差异统计，不改变用户可见触发。

#### 12.3.3 A 方案：回踩区间 + 突破确认双价（2026-11-07）

operator 选 A：保留回踩区间，另给突破确认参考价（昨高，Q5 口径）；两者都是参考价，不是成交承诺。

依据（本周 11-02~11-06 实测）：79 个提案按严格口径可成交 7、半触及 5、未触及 67；
次日开盘已在提案区间上方的 75/79；未触及者距区间上沿中位 +5.1%、P90 +14.3%。
即「选对但买不到」是当前主矛盾，双价是让执行方式可见，不是放宽价格。

实现：

- `DecisionContext` 新增 `prev_high`（`#[serde(default)]`，旧 context 反序列化为 None，不改表结构）。
- `ticket_entry_proposal`：取提案日 `stock_daily.high`（下一交易日即为昨高）写入 context 与正文
  `｜突破确认 X.XX（站上才追）`；无日线写「突破确认缺失（无日线）」并在 `missing_fields` 记 `prev_high`，不补 0。
  区间仍在正文最前（周报 `parse_zone` 取首个 `A-B｜`，口径不变）。
- `buy_zone_dispatch`：明日计划新买入候选在「买点」下增加一行「突破确认：站上 X.XX 才追」。

验证：`cargo check --lib` 通过；`monitor::ticket_entry_proposal` 2/2、
`monitor::buy_zone_dispatch` 3/3、`monitor::ticket_decision` 15/15。

边界：未改 `EntryPolicy` 触发位（`trigger_level` 仍是 ma5），未切 `TICKET_ENTRY_POLICY=new`。

部署（2026-11-07 凌晨，operator 批准「现在部署」）：

- 只同步 3 个源文件到运行根（同步前核对过运行根这三份 == `HEAD`，其余未提交改动未带入）；
- 运行根 `cargo build --release --bin monitor` 12m29s，二进制 54,654,448 bytes（02:26）；
- 02:27:37 kickstart，PID 24725；02:30:47 `core_database_bind=ok`（185s）、
  02:30:48 `startup_health_check=ok`、`观测订阅已建立`；
- `TICKET_ENTRY_POLICY=shadow` 不变；BuildIdentity 三项漂移 WARN 属预期（源码变了未更新 pin），观测不阻断；
- 行为验证要等下一个交易日 15:40 的新提案正文出现「突破确认」。

#### 12.3.4 Breakout 触发位改昨高 + 回踩文案修正（2026-11-07）

- `EntryPolicy::evaluate_with_trigger_level`：评估时点可显式传入突破位；
  `judge_policy` 用 `TriggerTarget.prev_high`（触发日昨高），不再用提案时点快照。
  跨日仍挂着的提案必须用当日昨高，否则「站上三天前的昨高」会被当成突破。
- 提案 context：`trigger_level = prev_high`（提案日最高价），与 `prev_high` 同步；
  缺失保持 None。
- `TriggerHit` 文案：Pullback 只有价格真在区间内才写「进入参考区间」，否则写
  「高于参考区间上沿 / 低于参考区间下沿」并把区间放在后面。本周 183 条触发中
  43 条「进入参考区间」实际价格在区间上方，就是这里造成的。
- 边界：判定仍走 legacy（`TICKET_ENTRY_POLICY=shadow`），只有 Pullback 触发事件
  的措辞按真实位置改写；Breakout 的「站上触发位」数值改为触发日昨高。
- 验证：`cargo check --lib --bin monitor` 通过；`monitor::ticket_decision` 16/16、
  `monitor::ticket_entry_trigger` 14/14（含新增 `breakout_level_can_be_overridden_by_evaluation_day_prev_high`、
  `pullback_label_reflects_actual_position_vs_range`）。
- 部署：2026-11-07 20:19 运行根 release 构建 14m40s；20:19:59 kickstart，PID 41232；
  20:22:43 `core_database_bind=ok`（158s）、`startup_health_check=ok`；二进制含
  「高于参考区间上沿 / 低于参考区间下沿」。`TICKET_ENTRY_POLICY=shadow` 不变。

### 12.4 批 8：状态闭环（11-05 ~ 11-06，约 2 天）

状态（2026-11-02，提前开发）：`render_plan` 已改为按每张票最新一次提案生命周期事件过滤，
只保留 `entry_proposed`；`entry_triggered` / `entry_invalidated` / `entry_expired` /
`entry_superseded` 不再以新买入候选出现在明日计划。生产库只读核对：过滤前 103 张
（observing 10 + entry_proposed 93），过滤后 **16 张**。新增内存库单测
`active_watch_rows_exclude_non_open_proposal_states`，2 passed。代码已提交 `16feaa48f`；
生产 binary（11-02 20:11）已包含 `latest_entry` 过滤（`strings` 可见），
但尚未完成“失效票次日出现次数=0”的交易日验收。

淘汰侧已提前落地：`ticket_watch_pool` 对最近 `evicted` 且仍在冷却窗内的票跳过并记
`skipped_cooldown` 日志，默认 5 天（`TICKET_EVICTION_COOLDOWN_DAYS` 可覆盖）；
淘汰调度从 15:38 移到 **21:35**，等 21:30 日线落库后再用当日收盘判跌幅。单测
`eviction_cooldown_blocks_only_recent_evicted_ticket` 通过；`cargo check --bin monitor`
通过。监控二进制尚未重编重启。

超时口径已按 A 方案只读合并：`phase_acceptance.py` 的 P2 现在同时输出
`timeout`、`price_invalidated`、`timeout_share`；`timeout` = `entry_expired` +
旧版误写为 `entry_invalidated` 且 summary 含“未触发”的记录，价格失效单独统计。
2026-11-02 `--days 5` 实测：`timeout=18`、`price_invalidated=23`、
`timeout_share=43.9%`。**没有改写任何历史事件**；22 条 10-26/27 旧超时记录仍在
`entry_invalidated`，只在统计口径中归入 timeout。回填（B）未执行，需单独批准。

1. 触发后写终态事件；`render_plan` 过滤已失效/到期的提案（现在失效只作废价格、不改 stage，
   次日仍以新区间回到买入候选）。
2. 淘汰冷却 N 日（可配并写日志）；淘汰判定移到 21:30 日线后，避免「用昨收判今天跌」。
3. `entry_expired` 合并进单一超时口径，并对 10-21/22 存量提案做一次回填/重置。

验收：已失效票次日出现次数 = 0；超时占比可用单一口径查询。

#### 12.4.1 淘汰补跑与 D1 情绪豁免（2026-11-07，已部署）

**淘汰补跑**（修 11-06 漏跑：17:11 停进程、22:27 才起，21:35 那班没执行）

- `ticket_eviction::latest_complete_daily_date`：取最新一个 ≥800 行的日线日。
- 文件 marker `data/ticket_eviction/<date>`（内容 `evicted=N`），成功才写；日常 21:35
  成功也写。market_loop 盘后段按「最近完整日线日」补一次，失败不置完成位、下一轮重试。
- **边界：`market_loop` 在非交易日直接 `continue`，补跑只在交易日盘后段执行。**
  2026-11-07 是周六，首次补跑落在 11-09 15:40 后。

**D1 情绪豁免**（批 9 第 2 项，提前落地）

- 原实现只在提案层跳过 `zone.overheated` 是无效的：`buy_zone` 命中超买门时会把
  `entry_low/entry_high` 清空，跳过门仍然拿不到价格。
- 新增 `buy_zone::compute_with_options(..., allow_overheat)`：情绪型保留区间，
  `trigger` 标注「情绪型豁免超买门，按区间给价」；`overheated` 仍为 true；
  非情绪型行为不变。
- 提案日志新增 `overheat_exempt=`，用于比较豁免前后的成交与收益。

**存量核对（2026-11-07，只读）**：34 张 open_date ≤10-27 的 `entry_proposed` 全部
趋势型；按 11-06 口径 17 张（10-26，age 11>10）到期，按 11-09 口径其余 17 张
（10-27）到期。补跑与 21:35 各关一批，最迟 11-09 21:35 清完；不绕过淘汰规则强关。

**验证**：`cargo check --lib --bin monitor` 通过；`monitor::ticket_entry_proposal` 2/2、
`monitor::buy_zone_dispatch` 3/3、`monitor::ticket_decision` 15/15；运行根 release
10m54s，PID 82166，11:04 启动检查 ok；二进制含「情绪型豁免超买门」「overheat_exempt」。

### 12.4.2 6.1 高位状态来源标注 + 6.4 持仓上下文（2026-11-07）

**问题**：`streak_on`/`phase_on` 只返回 `Option`，查不到时调用方按 0/None 继续，
正文看不出「高位状态未核实」；09:25 竞价推送只有价格，没有「已有底仓/成本/浮亏」，
华瓷股份那类「加仓被当成新买」的风险仍在。

**实现**：

- `market_regime.rs` 新增 `streak_with_source_on` / `phase_with_source_on`，返回
  `(值, 快照 trade_date)`；`streak_on`/`phase_on` 保留为薄包装，其它调用方不受影响。
- `ticket_auction_price.rs`：`PriceLine` 增 `high_state_unverified` 与 `position_note`；
  任一快照缺失时正文追加「｜高位状态未核实」，日志记来源日期
  （`streak_src=… phase_src=…`），报告汇总新增 `high_state_unknown=`。
- 持仓上下文在 `build()` 开头一次 `portfolio::load_positions()`；有底仓写
  「持仓：已有 N 股，成本 X，浮盈亏 ±Y%（加仓参考）」，无持仓写「持仓：无（新买入参考）」，
  读取失败写「持仓：读取失败（原因）」，不把失败降级成「无持仓」。

**验证**：`cargo check --lib --bin monitor` 通过；`monitor::ticket_auction_price` 7/7
（含 `unverified_high_state_is_visible_in_text`）、`monitor::market_regime` 5/5。

### 12.4.3 6.3 决策时证据包（2026-11-07）

**边界**：与 `ticket_evidence.rs`（事后只读审计包）分开，新建
`ticket_evidence_bundle.rs` 只写「当次决策看到了什么」，不重算、不补缺失。

**实现**：

- JSON：`data/ticket_evidence/<business_date>/<code>-01.json`，schema
  `ticket-evidence-v1`，字段按 6.3 最小集：`selection / pricing / portfolio /
  fundamentals / missing`；未知保留 `null`，不写 0。
- 索引：每次写文件后追加 `ticket_event(kind='evidence_bundle')`，
  summary 为 `path|sha256|level=L1|missing=...`，`occurrence_identity` 按
  `evidence:<date>:<code>:01` 幂等。
- 09:25 路径：`AuctionPriceReport` 增 `evidence_facts`（ticket_id、竞价价/涨幅、
  tier、streak/phase 及来源日期、持仓数量/成本、读取错误）；`main.rs` 在推送前
  先落包，`[证据包] 09:25 写入 N/M` 记录条数。写入失败只告警，不阻断推送。
- 盘中触发：`ticket_entry_trigger::record` 记完 `entry_triggered` 后写
  `source=intraday_trigger` 的包，`pricing` 带现价/涨幅/昨高/区间/触发位/decision_id，
  `selection` 只写来源；写失败 `[证据包] 盘中触发 …` 告警。
- `pricing` 新增 `prev_high/entry_low/entry_high/trigger_level/decision_id`；
  非盘中路径保持 `null`，不补值。
- 文件 occurrence 固定区分来源：P01=`01`、09:25=`02`、盘中触发=`03`，同日同票
  不会互相覆盖。
- P01 开盘路径：`record_p01_tickets` 开票成功后写同一 schema 的包；
  `selection` 带概念/连板/推荐价/新闻（不含 batch_id，缺项进 `missing`），
  `pricing` 全为 null 并标 `auction_price/raw_auction_depth` 缺失。
- 写入失败只告警（`[P-01][evidence]` / `[证据包]`），不阻断已完成的推送。

**验证**：`cargo check --lib --bin monitor` 通过；`monitor::ticket_evidence_bundle`
1/1（未知字段保持 `null`，持仓 500 股正确落盘）；`monitor::ticket_auction_price` 7/7、
`monitor::market_regime` 5/5、`monitor::ticket_entry_trigger` 14/14（触发/失效/过期/去重回归）。

**部署**：2026-11-07 21:34 运行根 release 构建 13m28s；21:48:49 kickstart，PID 56541；
21:50:55 `startup_health_check=ok`；二进制含「高位状态未核实」「持仓：读取失败」及
`ticket_evidence_bundle::write_bundle` 符号。说明：短字符串会被 rustc 拆进指令立即数，
`grep` 二进制找不到某条文案不等于代码缺失（`持仓：无（新买入参考）` 属此情况，
rlib 与单测均正常），最终以 09:25 实际输出为准。

盘中证据包增量：2026-11-08 00:18 release 构建 13m56s；00:19 kickstart，PID 77075；
00:21:02 `startup_health_check=ok`。

### 12.4.4 6.2 streak 语义探针（2026-11-07）

新增 `scripts/limit_pool_probe.py`（只读）与 `docs/data-dictionary-limit-pool.md`。

- 结论：`streak` = 连续涨停天数，不是「N 天 M 板」累计数。
- 证据：2026-10-26 ~ 11-06 共 10 个快照日，`streak>=2` 且连续段起点早于当日的
  109 个样本全部满足「起点 streak + 天数差」；同一批样本符合「最近 5 个快照
  出现次数」的只有约 72%。
- 边界：窗口自 10-26 左截断；`board_name` 全 NULL；桥接层只落映射字段、
  未存原始响应，provider 原始「几天几板」无法核对（需要桥接侧 raw 归档）。

### 12.4.5 6.9 决策证据包独立审计（2026-11-07）

新增 `scripts/ticket_decision_evidence_audit.py`（只读）。与 WP6 的
`ticket_evidence_audit.py`（校验 manifest）分开，审 6.3 的当次决策包：

- schema/目录/文件名/必填字段；`business_date` 必须等于目录；
- 竞价路径独立重算 tier 与应给价（不复用被测代码的常量），偏差 >0.011 判错；
- 未知不得伪造来源：`streak=null` 时 `streak_source_date` 必须为 null（phase 同）；
- 文件 sha256 与 `ticket_event(kind='evidence_bundle')` 的
  `path|sha256|level|missing` 摘要对账，缺事件/重复事件/路径不符都报错；
- 统计 `missing` 分布；PASS/PARTIAL/FAIL，FAIL 退出码 1。

**验证（fixture，scratch，非生产数据）**：2 个包（1 正常 + 1 tier 错）→ 正确报
`tier=light，按 -5.41% 应为 bargain`；补建 `ticket_event` 后哈希对账 1 个通过；
篡改文件 1 字节 → 报 `sha256 与事件摘要不符`。真实运行根当前无 6.3 包，
`data/ticket_evidence/001216/control_group-*.json` 为非 6.3 布局，脚本跳过不误判。

### 12.4.6 验收自检与首日实测（2026-11-09）

新增 `scripts/ticket_acceptance_check.py`（只读），一次检查：monitor 进程、
6.3 证据包按 occurrence 计数、09:25 推送 marker、上一交易日淘汰补跑 marker、
当日 evicted 事件、日线覆盖 ≥800、并自动调用 6.9 审计。退出码只在有 FAIL 时为 1，
PENDING 不算错。

定时（Hermes 一次性任务，`ticket_acceptance_check.sh` 包装）：09:30 / 15:55 / 21:50，
job 87eef2051782 / 4170c8e57d44 / 0798dc858fdb。

**09:00 首日实测**：P01 写入 3 个证据包（002086、600261、601599），
`ticket_event` 哈希对账 3/3；`selection` 带概念/连板/推荐价/新闻，
`pricing` 全 null、`missing` 含 auction_price 等 6 项；
持仓三者均不在 `stock_position`（与 11-06 用户快照的 6 只完全一致），
`portfolio` 为 null 且 `source=user_confirmed_snapshot` 正确。

审计修正：P01 写入的 summary 路径是运行根相对路径 `./data/...`，
审计改为相对 `--root` 解析后比较，3/3 通过。

**09:25 实测**：`emotion=61 quoted=60 skipped_high=1 high_state_unknown=0 errors=0`；
61/61 竞价证据包写入（`*-02.json`），连同 P01 共 64 包，审计 PASS。
推送正文样例（001216）：`竞价 16.81（+0.96%）→ 买价 16.89〔保成交〕`
下一行 `持仓：已有 500 股，成本 26.20，浮盈亏 -35.83%（加仓参考）`；
全篇 `持仓：已有` 4 处、`持仓：无` 57 处，与底仓 6 只中命中 4 只一致。
6.10 未启用，文案仍是「买价」（按约定）。

**补跑实测**：2026-11-09 09:26 首轮盘中 tick 执行补跑，关 17 张（11-06 口径），
写 `data/ticket_eviction/2026-11-06 = evicted=17`。此前「首次补跑要等 15:40」的判断
有误——补跑块在盘中每轮都检查，非交易日才整段跳过。

**当日异常（非本次改动）**：09:23~09:26 Sina `RealtimeQuotes` 连续 `internal`
（`no_verified_batch`/`internal`），DataMode 被压到 Unsafe；09:25 竞价批次仍成功。
之后 Quote 恢复（missing 只剩 Kline/MoneyFlow/OrderBook），但模式切换因
`BR-116 notification unconfirmed` 保留 Unsafe，需观察 09:45 持仓动作是否被闸门挡住。

### 12.4.7 统一状态投影 ticket_state_v1（2026-11-11，读路径）

**决策**：采用 A 方案——`ticket_event` 是追加事实，`ticket_decision` 是单次
决策上下文，`ticket_lifecycle.stage` 只是粗粒度展示；三者不再各自充当
“当前状态”的权威源。

**已实现**：

- `ticket_lifecycle::create_schema` 新增只读视图 `ticket_state_v1`，字段包含
  `stage`、`latest_event_kind/at`、由事件映射的 `proposal_status`、
  最新 decision 的 `decision_id/status/as_of`、`status_conflict`、`stale_days`。
- Rust API：`ticket_lifecycle::ticket_state`、`active_ticket_states`。
- `scripts/ticket_state_audit.py`：只读输出活跃票、stage/提案分布、
  事件与 decision 冲突、陈旧票；视图不存在时明确报“未部署”，不猜状态。
- 单测：构造“事件 `entry_invalidated` + decision 仍 `open`”，确认视图暴露
  `status_conflict=true`，且 stage 不被事件自动改写。

**边界**：

- 消费者进度（2026-11-14）：R-07 明日计划已切读 `ticket_state_v1`；触发侧
  读视图并用 `TICKET_STATE_FILTER` 过滤终态提案；`ticket_entry_proposal` /
  `ticket_eviction` 已切读视图（不再有双读日志）；`holding_plan` 只用
  `find_active_ticket` 取证据包上下文，不参与候选集合。切读口径与证据见下方
  “2026-11-14 读路径收口（第二轮）”。
- `stage` 不改语义、不加列；`ticket_event` 不改历史。视图只是把现状摊开，
  不做自动修复。
- `stale_days` 以最近一次提案事件或 `open_date` 起算，仅是巡检指标，不是
  淘汰规则。
- 触发侧新增开关 `TICKET_STATE_FILTER=on|shadow`（默认 shadow）：
  `on` 时 `stage=entry_proposed` 但有 `triggered/invalidated/expired/superseded`
  事件的票不进入触发缓存；`shadow` 只记录将过滤的代码和数量，不改变触发。
  2026-11-12 09:03 实测 shadow 下将过滤 31 张，均为终态事件提案；
  09:24 再实测 `skipped_stale=31`，00:06 无 `auction_unmatched`。
  2026-11-12 已在运行根 `.env` 设为 `on`，随 15:05 重启生效。
- 09:25 定价也读取 `ticket_state_v1`：终态提案在 shadow 下记
  `[竞价买价][state-v1] shadow 将跳过 …`，`on` 时不再当新提案给价；
  摘要行新增 `skipped_stale` 计数。11-12 09:24 实测 `skipped_stale=31`。
- 提案回收：`TICKET_PROPOSAL_REOPEN=on|shadow`（默认 shadow）。
  `on` 时价格失效/提案到期后把 stage 从 `entry_proposed` 放回 `observing`，
  并追加 `proposal_reopened` 事件；shadow 只记日志。2026-11-12 已在运行根
  `.env` 设为 `on`，随 15:05 重启生效。
- 存量 `scripts/ticket_reopen_stale.py` 默认 dry-run：当前识别 12 张
  `stage=entry_proposed` 且提案为 `expired/invalidated` 的票；未执行
  `--apply`，避免未经确认改 stage。
- 代码验证：触发模块 14/14；18:27 release 构建 14m59s，pid 7061 重启，
  `[票状态][state_v1] active=60 status_conflict=1 stale5=21 open=6 blocked=45`。
  2026-11-12 盘中公告接线后，`monitor::ticket_auction_price` 10/10 通过
  （含 fillability 与 T+1 警告用例），`cargo check --lib --bin monitor` 通过。
- 2026-11-12 09:03 执行 `ticket_reopen_stale.py --apply`：实际回收 4 张
  （199/001287、191/002727、242/688353、247/002246），stage 已回
  `observing`；其余 8 张在 11-11 21:35 已被淘汰，不再回收。
- 11-12 09:04 复核：活跃 47（`entry_proposed=33`、`holding=7`、
  `observing=7`），提案事件 `open=6`、`triggered=27`、`expired=3`、
  `invalidated=1`。
- 2026-11-12 15:05 重启完成：pid 38078，`startup_health_check=degraded`，
  唯一失败项 `perf_recent=false`（15:08 当日 performance snapshot 未生成，
  非代码失败）；`.env` 已设 `TICKET_STATE_FILTER=on`、
  `TICKET_PROPOSAL_REOPEN=on`、`TICKET_OUTPUT_CONTRACT=1`。
- 15:35 只读巡检 `status=OK`：`entry_proposed=33`、`holding=7`、
  `observing=7`；`proposal_reopened` 5 日 4 条；`ticket_decision` 最近
  `as_of=2026-11-11`，11-12 尚未形成新提案。
- 11-12 证据包审计 65 个 PASS；`official_filing=65` 是预期：09:25 运行时
  仍是 18:27 旧二进制，新公告事件要到下一交易日 09:00/09:25 才会生效。
- `ticket_signal_execution` 补 11-11 共 21 条（filled=15、
  unfillable_gap=5、missing_bar=1）；11-12 待 21:30 日线后由
  `ticket-signal-ledger-close` 任务补写。

**2026-11-13 09:25 开关实测**：

- `TICKET_OUTPUT_CONTRACT=1` 已生效：09:25 摘要行从「竞价买价」变为
  「竞价参考价」，正文使用 `竞价参考价`；文案审计 `--expect reference` 无失败。
- `TICKET_STATE_FILTER=on` 已生效：摘要 `skipped_stale=29`，
  `emotion=14 quoted=14 skipped_high=0 errors=0`；旧提案日志只记录
  「旧提案不重复定价」，没有再生成新参考价。
- `filing` 事件仍为 0：09:25 的 Cninfo 公告请求多次返回
  `reason_code=external_query_rejected`（09:27 后才 available，但实体关联
  `进100 → 出0`），没有形成 `filings=ok`。
  根因已定位：`ExternalQueryMethod` 没有 `Announcements` 变体，按票公告的
  ExternalV1 请求在本地路由前就被拒绝；已补 `OPERATION_ANNOUNCEMENTS`、
  `/MarketDataService/Announcements`、local/external operation 映射、
  response 解析和 client 调用，提交 `3d4bbca43`；路由单测
  `single_instrument_announcements_use_exact_rpc_path` 1/1 通过。
  待 15:05 重启后下一交易日 09:00/09:25 实测，当前仍不能算 6.5 完成。
- 当日 6.9 审计：19 个证据包 PASS；`official_filing=19` 仍缺失，
  与上面的公告源状态一致。

**2026-11-13 读路径收口（第一轮）**：

- 生产库只读对账：`ticket_state_v1` 活跃 66 = `entry_proposed` 59
  （`open` 18 / `triggered` 40 / `invalidated` 1）+ `holding` 6 + `observing` 2；
  `status_conflict=1`（ticket 173 / 600158：最新事件 `entry_invalidated`，
  decision 仍 `triggered`）。
- R-07 明日计划候选查询由内联 `latest_entry` CTE 切到视图
  （`ACTIVE_WATCH_ROWS_SQL`）：旧 CTE 与新视图在生产库同为 20 行，
  代码/来源/入池日逐行一致；单测改用真实 schema（含视图），保留
  A/B/G 保留、C/D/E/F 剔除、已关闭 I 剔除的原断言。
- 双读日志：`ticket_entry_proposal`（`observing`）与 `ticket_eviction`
  （`observing`+`entry_proposed`）新增
  `[票状态][dual] consumer=… rows/open/terminal/none/stale5/sample_open`，
  只计数、不改变候选集合；视图缺失降级为 warn。
- 运行根 release 已重编（二进制 12:20），随 15:05 重启加载；今天 15:40
  提案轮次与 21:35 淘汰轮次起产生 `[票状态][dual]` 样本。

**2026-11-14 读路径收口（第二轮）**：

- 生产库只读比对（11-14）：proposal 旧 `stage='observing'` 集合 9 只；新视图
  `stage='observing' AND COALESCE(proposal_status,'') <> 'open'` 也是 9 只，
  双向 EXCEPT 为空。5 只 `entry_expired` 的票仍在 observing，属于正常
  “提案收尾、票留在池里等下一次提案”，不能当成阶段冲突过滤掉。
- `ticket_entry_proposal`：候选查询改读 `ticket_state_v1`，只排除 `open`；
  终态提案（triggered/expired/invalidated/superseded）仍可生成新提案。
- `ticket_eviction`：候选查询改读 `ticket_state_v1`，不做提案状态过滤；
  与旧 stage 查询双向 EXCEPT 为空。
- 两处 `[票状态][dual]` 日志移除；`consumer_state_dual_read` 保留为只读审计 API。
- 单测：`monitor::ticket_entry_proposal::tests::proposal_candidates_skip_open_but_keep_terminal_and_no_event`。
- 顺带修复 `src/bin/watch_pool_build.rs` 调用 `build_watch_pool` 少传 `live` 参数
  （`2026-11-03-agentrunner-vs-multiagent.md` 记录的 `cargo check --all-targets` 阻断项）；
  CLI 走 `live=None` 纯离线重放。
- 边界：本次只切候选读取；`stage` 仍由原流程维护，不做自动修复。

**2026-11-11 账户快照与成交补录（影响 T+1/持仓上下文）**：

- 快照 `ups_v1_a2db69fa...f02e`，`effective_at=2026-11-11T15:32:33+08:00`，
  7 条；按「库存数量」入库：001216 500、002131 500、002421 500、
  600396 1000、600667 600、600703 500、600715 500。
- 600396 页面 `证券数量=500/库存=1000`，600715 `证券数量=0/库存=500`；
  按库存入库，后者为新建仓。
- 账户汇总 `id=68`：总资产 43,329.13、市值 37,063.00、可用 6,266.03、
  仓位 85.538%；使用券商页面口径（`--broker-assets`），与
  11-10 收盘重算口径（市值 36,389.00/资产 42,655.03）不同。
- `trades` 补录 3 笔（快照差分先推断、后按券商成交明细改为真实价/时间）：
  001216 买 400 @17.35 09:34:01、600396 买 500 @10.00 09:51:57、
  600715 买 500 @3.10 09:56:26；`stock_position` open 7 只与快照一致。
- 这笔数据是 11-11 的 T+1 锁定来源；不计入 `ticket_signal_execution`
  的历史胜率样本。

**2026-11-12 账户快照与卖出补录**：

- 快照 `ups_v1_c5ae903f...3140`，`effective_at=2026-11-12T16:18:51+08:00`，
  6 条；600715 页面 `证券数量=500/库存=0`，按库存口径排除，快照不含 600715。
- 账户汇总 `id=69`：总资产 42,726.28、市值 34,816.00、可用 7,910.18、
  仓位 81.486%；券商口径与 `市值+可用` 差 +0.10。
- 600715 卖出 500 @3.30，成交时间 `2026-11-12 13:15:43`，委托号 1132179，
  成交金额 1,650.00；`trades.id=73`，`source=manual_broker`，费用未提供，
  `realized_pnl` 保持 0；`stock_position.id=121` 已置 `closed`，
  `sell_date=2026-11-12`、`sell_price=3.30`、毛利率 6.109325%。
- 当前 open 持仓 6 只：001216 500、002131 500、002421 500、600396 1000、
  600667 600、600703 500。
- 票 263（600715）已同步收口：stage `exited`、close_date 2026-11-12，
  事件 `exited`「持仓快照已无该票（600715 卖出 500 @3.30）」；活跃 holding
  从 7 降为 6，与新快照一致。

**2026-11-11 只读基线（CTE 兜底，视图未部署）**：

- 活跃票 59：`entry_proposed=49`、`holding=6`、`observing=4`；
- 提案事件口径：`triggered=33`、`expired=8`、`open=7`、`invalidated=1`、
  无提案事件 10；
- 事件与 decision 冲突 1 张：ticket 191（002727），事件
  `entry_invalidated`、decision `triggered`；
- 陈旧 ≥5 天 23 张：6 张持仓（open_date 6~10 月）+ 17 张提案/观察票；
- 这不是“33 张触发都该买”：`entry_triggered` 只表示价格触及，是否持仓由
  `stage`/持仓快照决定；但 `stage=entry_proposed` 与 `expired` 并存说明
  状态投影尚未收口，不能直接拿 312 个触发事件当胜率分母。

**paper 执行边界（2026-11-11 复核）**：

- 当前 V2 账本 17 条事件：`Seeded` + `Marked` + `DerivedSnapshot`，仍为
  0 条 `Executed`；`paper_trades` 2,589 条停在 2026-09-24。
- `paper_ledger_runtime::execute` 会修改当前 `PAPER_LEDGER_ACCOUNT_BINDING`
  的镜像账户；若直接把 ticket 建议执行进这个账户，会与真实持仓快照分叉。
  因此 ticket 的 paper 执行必须先建独立 epoch/account，或明确只做“信号
  结果账本”，不能复用当前镜像账户。
- 这是 #2“paper execution ledger 纳入”的第一步决策，未拍板前不写成交。

**2026-11-11 信号结果账本 v1（旁路，未写生产）**：

- 新增 `scripts/ticket_signal_execution.py`：只读回放
  `entry_triggered` + 最近一份 `ticket_decision` + `stock_daily`，
  写独立表 `ticket_signal_execution`；默认 dry-run，`--apply` 才建表/写库。
- 不触碰 `paper_ledger_*`、不改 `PAPER_LEDGER_ACCOUNT_BINDING`。
- 成交口径：一字向上/竞价高于区间上沿 3%/当日最低未触及区间 → 不成交；
  区间内按开盘价、回落按上沿、回升按下沿；breakout 按触发位或跳空开盘；
  无决策/无日线分别记 `no_decision` / `missing_bar`，不补值。
- 2026-11-11 dry-run（全历史 308 个触发）：可成交 200；
  `no_decision=48`、`unfillable_gap=30`、`missing_bar=25`、`no_touch=3`、
  `no_trigger=2`。D+1 n=172 净胜率 65.1%、均值 +1.16%、盈亏比 2.10；
  D+3 n=125 净胜率 72.0%、均值 +2.35%。`breakout` 196/218 可成交，
  D+1 胜率 64.3%；`pullback` 只有 4 个可成交样本。
- 这些数字还不能当“策略胜率”：48 个触发无 decision 上下文、25 个缺日线，
  且 breakout 按触发位成交、区间按日线近似，未模拟盘口队列。先作为分母
  和口径验证，不据此切 `new`。

**2026-11-11 15:09 生产落地（signal 表 + state 视图）**：

- 运行根 release 构建 14m26s，二进制 15:09；重启 pid 72027。
- `ticket_signal_execution` 已建表并写入 287 条 attempt（截至 11-10）：
  `filled=200`、`no_decision=48`、`unfillable_gap=30`、`missing_bar=4`、
  `no_touch=3`、`no_trigger=2`。
- `ticket_state_v1` 已由新二进制启动时创建，视图行数 246（含已关闭票）；
  只读巡检：活跃 59、事件/decision 冲突 1（002727）、陈旧 ≥5 天 23。
- 启动健康检查为 `degraded`，失败项仅 `perf_recent=false`；db_writable、
  bus_alive、strategy_registered、quote_provider 均为 true。该时点在收盘后，
  暂按启动期观测处理，不据此判定新状态投影失败。
- 15:13 后尚未到下一次 `ticket_stage_sync`/09:30 触发窗口，双读日志
  `[票状态][state_v1]` / `[触发确认][state-v1]` 还没有新样本。
- 已成交样本按前 3 日涨幅分组（D+1，扣 0.2%）：`<=3%` n=71、胜率 63.4%、
  均值 +0.98%；`3~10%` n=63、69.8%、+1.83%；`>10%` n=38、60.5%、
  +0.40%。高 pre3 组在剔除不可成交后不再为负，但样本仍小，不能据此把
  “连板”当负面或正面结论。
- `perf_recent=false` 的时点解释：健康检查在 15:13 要求当日 performance
  snapshot，而快照尚未生成；这是收盘后启动时序，不是状态投影代码失败。

**2026-11-12 信号账本 v1.1（结果持久化）**：

- `ticket_signal_execution` 新增 `d1_trade_date/d1_close/d1_net_pct`、
  `d3_trade_date/d3_close/d3_net_pct`、`outcome_updated_at`；
  旧表由脚本 `ALTER TABLE` 幂等补齐，不改 attempt 主键/唯一键。
- 全历史回填：320 个触发、可成交 215；D+1 n=200 净胜率 65.5%、
  均值 +1.41%、盈亏比 2.45；D+3 n=149 净胜率 71.1%、均值 +2.47%、
  盈亏比 3.41。收益均为日线近似、双边扣 0.2%，不是盘口成交。
- 11-11 已入账 21 条（filled=15、unfillable_gap=5、missing_bar=1）；
  11-12 已回填 12 条（filled=9、unfillable_gap=2、missing_bar=1），
  由 22:05 的 `ticket-signal-ledger-close` 在日线同步后重算；
  D+1 结果要等下一交易日日线。
- 回归验证：在临时库给 600238 补 11-12 日线后重跑，已有行由
  `missing_bar` 修正为 `filled`（3.74），证明晚到日线不会留下永久错误状态。
- 新指标用于扩大样本和 6.8 分母；仍不能当 confirmatory 胜率
  （`no_decision=48`、近似成交、样本窗口未满 20 日）。
- 17:38 二次 restart（pid 95115，release 13m58s）加载 09:25 状态过滤；
  17:42 健康检查仍为 `degraded`，失败项同样是 `perf_recent=false`，
  db_writable/bus_alive/strategy_registered/quote_provider 全 true。

### 12.5 批 9：预注册实验（11-09 起，只观察不改代码）

1. 「前 3 日涨幅 >10% 不触发」：10 月 24 个触发样本中，前 3 日 >+10% 的 0/6 胜（均值 -2.92%），
   前 3 日 +3~10% 的 6/9 胜（+0.52%）。样本太小，先 shadow 观察 10 个交易日。
2. 情绪型超买豁免（D1）与高开帽同批上线（现在 `ticket_entry_proposal.rs:297-300` 对所有来源都套 `zone.overheated`）。

验收：样本外 ≥30 笔再评估，观察期内不调参。

**2026-11-10 描述性统计**（`scripts/ticket_pre3_gain_audit.py`，2026-10-28 起）：
`entry_triggered` 258 条，可用 231 条（缺前 3 日/次日数据跳过 27）。

| 分组 | n | D+1 胜率 | D+1 均值 | D+1 中位 | D+3 n | D+3 均值 | D+3 中位 |
|---|---|---|---|---|---|---|---|
| <=3% | 95 | 54.3% | +0.53% | +0.44% | 76 | +1.76% | +1.50% |
| 3~10% | 90 | 54.4% | +0.24% | +0.58% | 52 | +0.64% | +0.54% |
| >10% | 46 | 34.8% | -2.27% | -2.03% | 19 | -5.17% | -2.80% |

方向与「前 3 日 >10% 不触发」一致，但仍是描述性统计、未做显著性检验；
D+3 样本（19）不足，观察窗结束前不据此改规则。

**2026-11-11 601188 复盘（连板强度 ≠ 趋势负面）**

事实：

- 11-10 09:00 P01 把 601188 龙江交通列为「样本观察」，提案回踩区
  `3.48~3.55`、突破确认 `4.19`、放弃 `3.31`；触发前 3 日涨幅
  `4.19/3.55-1=+18.0%`（P01 记录连板 4，涨停池口径）。
- 11-10 日线：开盘/最高/收盘 `4.61`，最低 `4.24`。回踩区上沿 3.55 低于
  当日最低 19.4%，全天未触及；4.19 的突破确认在跳空涨停开盘时不可执行；
  没有产生 `entry_triggered`。
- 11-10 09:25 证据包 `tier=skip_high`、`quoted_price=null`，正文写
  「不给价〔高开过多不追〕」。
- 11-10 盘中「定向监控」仍推了 8 条（+3.34%~+10.02%），只报涨幅，
  没有「不可成交」语义。
- 11-11 09:25 给了 `4.30（-6.72%）→ 买价〔低开博弈区〕`；09:37 现价
  `4.43（-3.90%）`。相对昨收是跌，相对 09:25 的 4.30 是 `+3.0%`；
  两个口径不能混成「按系统价买入亏损」。

结论：

1. **连板、封单、板块地位是强度证据，不是趋势负面**；不得用
   `streak`/`pre3_gain` 推导「趋势转弱」或直接禁选。
2. 这次真正的缺陷是**可成交性**：提案价与次日涨停开盘结构性脱节，
   且旧提案继续跨日挂着；盘中播报也没有区分「强度确认」与「当前可买」。
3. `pre3_gain` 已作为中性事实写入
   `ticket_evidence_bundle.pricing.pre3_gain`（`EvidenceFact` 同源），
   只用于 6.8 统计，不改变给价/触发，不加「仅观察」文案。

后续动作（按本方案）：

- 6.3/6.9：已实现 `pricing.fillability` /
  `fillability_note`：按当日竞价价与提案区间分为 `in_zone` /
  `above_zone` / `below_zone` / `unfillable_gap`（竞价高于区间上沿
  3% 以上）；审计把「`unfillable_gap` 却给参考价」判 FAIL。
  尚未实现「未成交提案次日自动失效」，旧提案仍可能跨日挂着。
- 6.10：盘中「定向监控」涨停时改为「强度确认，当前不可成交」；
  不把涨停播报成买入机会（未实现）。
- 6.8：`pre3>10%` 仍只做 shadow/确认性评估；确认前不写成生产硬门，
  避免误伤强势连板。


### 12.6 时间线（按交易日历）

- 11-02（周一）：批 6 上线
- 11-03 ~ 11-04：批 7.1/7.2，gate 满足后切 new
- 11-05 ~ 11-06：批 8
- 11-09 ~ 11-20：批 9 观察窗（10 个交易日），11-23 出样本外结论

实际：批 6 已于 11-01 提前上线（脚本 + monitor 二进制）；11-02 起进入批 1.3 定性、
第 4 个决策日与盘后巡检。

### 12.7 本期明确不做

- 不整代移植桥的 `data_gateway`（与 ticket 无关；桥的移植问题单独记录在
  `docs/bridge-port-20261031.md`）。
- 不给 `ticket_lifecycle` 加列（状态一律写 `ticket_event`）。
- 不按周调整已预注册的阈值（情绪五档、财报建议比例）。

### 12.8 相关但不在本方案范围

- **paper 账本虚拟买卖执行缺口**：当前 V2 账本只有 `Seeded`/`Marked`/
  `DerivedSnapshot`，没有 `Executed`；`paper_trades` 只到 2026-09-24。
  这部分属于 paper 执行合同，不属于 ticket 生命周期；证据、影响与 A/B/C/D 方案见
  `docs/paper-ledger-execution-gap.md`。本方案只做 ticket 建议与 paper 收盘巡检，
  不改变 paper 账本的买卖执行合同。
- **与 P6 的边界**：P6 的 `paper_attribution_daily` 是按 signal_family 的 paper
  PnL/胜率，停在 2026-08-28；它不能从当前 V2（0 `Executed`）刷新。新二层归因
  （`attribution_benchmark_daily`）不依赖它；若要让 paper 归因恢复，需先做
  `paper-ledger-execution-gap.md` 的 A/B。
- **与 12.2.1 的边界**：库存重建（5→7）只改 seed 库存，不产生买卖流水；
  虚拟买卖执行是另一件事，不能把 rebind 当成“补上买入/卖出”。

### 12.9 数据缺口专项计划

DataMode（Kline/MoneyFlow/OrderBook）与 P1.1（news/mf）的根因、首选/备选修法、
两天验证计划、恢复/仍 unavailable 清单，见
`docs/ticket-data-gap-plan.md`。该计划不改变本方案的 ticket 批次顺序，也不把
“数据源修好”当成“胜率提高”；胜率仍按 11-23 样本外结论单独判断。
2026-11-13 更新：A2（`OrderBook + T0Advice 为 0`）已下钻到 TDX 公共主站
不可达/空 quote，不是桥接服务端 bug；做T恢复需先拍板换源或放宽证据口径，
详见该文件 A2 的 11-13 记录。

### 12.10 推送缺口（2026-11-02）

- **观察池入选推送**：15:40 `build_watch_pool` 后若 `opened>0`，新增一条飞书摘要
  （代码/来源/理由），归档 `data/watch_pool_selection/<date>.txt`；无新票不推空消息。
  实现 `4ce8471f9`，`cargo check --bin monitor` 通过。未部署。
- **虚拟盘买入/卖出推送**：走 A（快照差额转虚拟成交）。2026-11-02 已完成期初
  rebind：旧 epoch 归档，新账本以 snapshot 59 建 6 只持仓、可交易现金 2,007.82，
  明确排除不可交易残差 7,205.10，seed equity 35,119.82；详见
  `docs/paper-ledger-execution-gap.md`。当前 monitor 已停止，等待独立终端 bootstrap
  后验证新 binding。下一段才是逐日快照差额执行器，不能把基线差当买卖流水。
- 同时 `paper_risk_context` 在收盘后因 `today_pnl=None` 每 30 秒失败
  （`BR-134 complete account metrics are unavailable`），paper_sell 不会运行；
  A 的执行器需要用自己的快照价格口径，不能依赖这条收盘后失效的上下文。

### 12.11 6.5 公告接线（2026-11-10）

**归属纠正**：此前两次探针打在 Mac 本地桥 `127.0.0.1:18082`，结论作废。
operator 在 Windows `ExternalV1 50051` 实测：`Announcements` 支持按票 +
日期范围（001216 返回 8 条，`canonical_url/pdf_url` 8/8），`MarketAnnouncements`
有 `limit<=300` 上限、无 page/offset。Mac 侧从 `127.0.0.1:50052`（Parallels
转发）用 runtime `client-bundle` 复核通过，schema 为
`magic.market.announcements.request`，请求体 `{instrument,start,end,limit}`。

**实现（monitor 侧直连 ExternalV1，不经过本地全市场 feed）**：

- `src/grpc_client/external_v1.rs`：新增 `Operation::Announcements` 合同分支，
  只接受 `instrument/start/end/limit`，limit 1..=300。
- `src/data_gateway/grpc_source.rs::announcements_for_instrument_async`：
  未配置 `GRPC_MARKET_CLIENT_BUNDLE` 时显式失败，不回落全市场。
- `src/data_gateway/event_calendar.rs::instrument_announcements`：同一审计链。
- `src/monitor/ticket_evidence_bundle.rs`：证据包新增
  `filings{status,items,reason}`，窗口=业务日前 5 个自然日、limit 50、
  单票 3s 超时；`ok/empty/unavailable/timeout` 四态，成功才从 `missing`
  移除 `official_filing`。
- 09:25 竞价路径逐票取公告；P01 与盘中触发路径暂记
  `not_fetched`（同步路径，未接线），不伪造条数。

**已验证**：`cargo check --lib --bin monitor` 通过；ExternalV1 直连实测
001216 8 条（含 2026-10-26 三季报、11-09 违规减持致歉）、002421 在
2026-10-01..11-10 有 3 条（更窄窗口为空属合法 0 命中）。

**已接线**：P01 证据包公告（`p01.rs:1707`）、09:25（`main.rs:15548`）、
盘中触发（`main.rs:15783`）；公告逐条写 `ticket_event(kind='filing')`。
**未做**：全市场分页（Gate A，非 ticket 主线）；财报 6.6 的盘后调度见 12.13。

### 12.12 P4 D1：09:25 持仓票动作（2026-11-10）

**口径**：只在 09:25 竞价正文里给**有底仓**的票加动作，无底仓保持原样；
复用 I-04 HoldingPlan 的阈值，不新增风控规则：

- `price <= cost*0.92` → 止损核查
- 浮盈 > +5% → 减仓观察（整仓 T+1 锁定时降级为持有）
- 浮亏 < -3% → 加仓观察
- 其余 → 持有观望

**实现**：
- `src/decision/holding_plan.rs` 新增 `PositionIntent` / `position_intent()`，
  I-04 与 09:25 共用同一函数，避免两套阈值漂移；
- `src/monitor/ticket_auction_price.rs` 的持仓行由
  「浮盈亏 x%（加仓参考）」改为「浮盈亏 x%｜动作：持有观望/加仓观察/减仓观察/止损核查」；
  成本缺失时写「动作无法判定」，不猜。

**验证**：`cargo check --lib --bin monitor` 通过；
`position_intent_tests` 1/1、`ticket_auction_price` 7/7；
`cargo test --bin monitor holding_plan` 34/35，唯一失败
`t03_exact_owner_bin_alias...` 单跑通过，属既有共享状态 flake，与本次改动无关。

**未做**：动作只出现在 09:25 竞价正文，不额外推一条；盘中动作仍由 I-04 负责。

### 12.13 6.6 财务外部合同已探明（2026-11-10，未接线）

用 runtime `client-bundle` 直连 `127.0.0.1:50052` 实测，ExternalV1
`FinancialStatements` 合同为：

```json
{
  "schema": "magic.market.financial_statements.request",
  "data": {
    "instruments": [{"exchange":"Shenzhen","code":"001216","asset_class":"Equity"}],
    "kind": "Balance"            // Balance | Income | CashFlow，必填
  }
}
```

单票单 kind 返回 8 期；记录字段：`instrument / kind / report_period /
announced_on / currency / lines[] / evidence{provider,source_at,observed_at,batch_id}`；
`lines[]` 为 `{key, source_label, value, unit}`，缺失值是 null，不补 0。
001216 样例：Balance 2026-09-30（公告 2026-10-26）总资产 3,195,370,255.21，
归母净利 141,860,704.57，经营现金流净额 148,984,095.30，`currency=CNY`。

**已落**：`grpc_source::financial_statements_external_*`
（`grpc_source.rs:4498-4537`）+ CLI `ticket_fundamentals --codes ...` 可预取
（`ticket_fundamentals.rs:294`）。
**未做**：`fiscal_period` 仍 null；第二来源未做。monitor 侧盘后预取调度已于
2026-11-14 落（交易日 16:30 后按活跃票缺缓存补跑 `ticket_fundamentals`），
09:25 读缓存在 `main.rs` 已接；单票 3 个 kind、约 1.2 秒。

**2026-11-10 根因与修复（已实测通过）**：先前把 `Unimplemented` 归因为
“proto 快照缺 RPC”是错的，proto 里有 `FinancialStatements`。真实缺口在
客户端三处白名单：

1. `ExternalQueryMethod` 未收录 FinancialStatements（`from_local_operation`
   返回 None → 本地 `Unimplemented`，请求根本没发出）；
2. `parse_external_query_response` 只映射 4 个 op，财报响应被判
   `OperationMismatch`（表现为 `code=envelope`）；
3. 请求 schemaVersion 用了 1，`bundle-metadata.json` 要求 2；
   另外财报响应的 `complete=false` 是有界批次，转换器不能按
   “partial batch 一律拒绝”处理。

修复：补路由表/方法分派/响应 op 映射，schemaVersion=2，新增
`external_financial_statements` 接纳有界记录；`external_v1` 只接受
`instruments+kind`、≤10 只。

**实测**：`ticket_fundamentals --codes 001216,002131,600396,002421,600667,600703`
6/6 成功，每只 3 个 kind、`missing=[]`，文件 44KB/只；001216 为
Balance 135 行 / Income 77 行 / CashFlow 61 行，报告期 2026-09-30、
公告日 2026-10-26、CNY，批次 `sina-web:...:financial:*`。
09:25 证据包改为读 `data/fundamentals/<date>/<code>.json`，缺失写
`cache_missing`，不在盘中现场拉取。

**调度**：新增 cron `ticket-fundamentals-prefetch`（交易日 08:50，job
`5b4d5da276ae`），脚本 `~/.hermes/scripts/ticket_fundamentals_prefetch.sh`
读取最新 `user_position_snapshot` 的持仓代码，调用
`ticket_fundamentals --codes ... --date <当天>`；08:50 早于 09:00 P01，
P01 与 09:25 证据包都只读当天缓存。

**6.6 预取口径与 6.9 审计（2026-11-10 补）**：预取范围不是只有持仓，
而是 `ticket_lifecycle` 未关闭票（entry_proposed/observing/holding）∪ 最新
持仓快照，按 10 只一批调用。2026-11-10 实测 66 只全部成功：每只
Balance/Income/CashFlow 各 1 期，报告期均为 2026-09-30，
`missing=[]`，无空字段。审计脚本新增：
`filings` 状态/items 一致性；`fundamentals.status=ok` 时校验
`kinds/report_period/announced_on≤业务日/batch_id`，且 `missing` 不得再列
`financial_statements`；2026-11-11 起缺 `filings` 直接判 FAIL。
正负例已用合成证据包验证（晚于业务日 → FAIL）。

**6.9 审计补强（2026-11-12）**：`ticket_decision_evidence_audit.py` 新增：

- `single_source_fundamentals`：`fundamentals.status=ok` 但当前只有单源，
  输出 `SINGLE_SOURCE` 计数，不把它伪装成第二来源已验证；
- `same_day_action_conflicts`：同一票同一天出现「加仓」与
  「减仓/止损核查/risk_note」即列出冲突，不计入 FAIL，先作为审计记录；
- 默认写 `data/audit/ticket_evidence/<date>.json`（`--no-report` 可关闭），
  内含 errors、冲突、fillability、missing、单源计数，供独立复查。
- 2026-11-11 实测 64 个包 PASS，`SINGLE_SOURCE=40`；
  6.10 风险披露 10 个、其中仍给参考价的冲突 9 个；同日动作冲突 0。
- 仍未合并两套审计脚本（WP6 事后包 + 6.9 决策包），也还没有真实
  同日「加仓 vs 回避/卖出」样本。

**6.8 评估脚本（2026-11-10）**：新增 `scripts/ticket_expert_eval.py`，
读取运行根已签字的预注册文件（`status=signed_frozen`），按
exploratory/confirmatory 窗口运行；样本为 `entry_triggered`，按
(code, trade_date) 去重，触发价取事件 summary 的「现价」；排除 ST/停牌/
缺 D-4·D-1·D+1；Q1 前 3 日涨幅、Q2 竞价涨幅（收益分母用
`quoted_price||auction_price`）、Q3 证据包 `portfolio.position_quantity`；
每组报 n/均值/中位/胜率/95% bootstrap CI（10000 次）与 0.1%/0.2%/0.3%
成本敏感性。确认性窗口 2026-11-10 起，当前 35 条触发但当日日线未入库
（no_trade_date），入样 0；20 个交易日后才会输出可判定结论。

**6.3/6.9 HoldingPlan 证据包（2026-11-10）**：`prepare_fresh_subset` 在
生成持仓动作正文时，对有活跃 ticket 的持仓写
`data/ticket_evidence/<date>/<code>-NN.json`（`selection.source=holding_plan`，
`holding={action,reason,pnl_pct,t1_locked,fully_locked}`，`pricing.quoted_price`
为当次行情，`portfolio` 取已确认快照，`fundamentals` 读当天缓存）。
occurrence 按 30 分钟槽映射到 10~19，避免与 P01=01、09:25=02、盘中=03 冲突。
无活跃 ticket 的持仓跳过并写 debug 日志；写入失败只告警，不阻断推送。
审计脚本已接受该 source，并校验 `holding.action/reason` 与 `quoted_price`；
正负例已用合成证据包验证。真实 09:45 输出待下一交易日验收。

**6.5 P01 公告接线（2026-11-10）**：P01 在 durable `Delivered` 之后、
开票记账之前，对本次入选票逐只调用 `fetch_filings`（窗口=业务日前 5 自然日，
limit 50，单票 3s 超时）；只有运行时已初始化数据库且配置
`GRPC_MARKET_CLIENT_BUNDLE` 才发起，测试与无 bundle 环境直接跳过。
`filings.status=ok` 时从 `missing` 移除 `official_filing`，否则保留；
失败只影响证据包状态，不影响已完成的推送与开票。
仍未接线：盘中触发证据包（`intraday_sync_path`）与
`ticket_event(kind='filing')` 逐条事件；P01 真实公告命中最快下一交易日 09:00 验收。

**6.5 P01 公告事件（2026-11-12）**：P01 开票后除 `catalyst` 外，对
`prefetch_p01_filings` 返回的每条公告写 `ticket_event(kind='filing')`，
`occurrence_identity=announcement_id`，summary 为「标题｜发布时间｜URL」；
同一票同一天同公告幂等，失败只告警。09:25 证据包路径也已写同一事件；
盘中触发证据包在 `record()` 前按票取公告，`filings=ok` 时从 missing 移除
`official_filing`，并逐条写 `ticket_event(kind='filing')`。盘中取公告失败
只影响证据包，不阻断触发记账与推送。

**6.6 指标层（2026-11-10）**：`ticket_fundamentals` 现在为每只票输出
顶层 `metrics`、`metric_reasons`、`metric_notes`，并在每个 kind 下保留
`missing_lines` 与 `prior_year_period`。指标口径：
`revenue_yoy`/`net_profit_yoy` = 最新报告期 / 上年同期 - 1；
`ocf_to_net_profit` = 经营现金流净额 / 净利润（净利润<=0 时 null）；
`receivables_to_revenue` = 期末应收账款 / 营业收入；
`inventory_turnover` = 营业成本 / 期末存货（期间值，不年化）；
`debt_ratio` = 负债合计 / 资产总计；`gross_margin` = (营业收入-营业成本)/营业收入。
任一输入缺失写 null + reason，不插值、不补 0。
2026-11-11 缓存实测 59/59 只有 metrics；7 项中 6 项 59/59 可用，
`ocf_to_net_profit` 38/59（21 只净利润<=0，reason 已写）。
仍未做：第二独立来源与指标差异披露。

## 十三、操作价值补强（2026-11-13，用户反馈驱动）

**问题（operator 原话拆解）**：

1. 每天早盘推荐了热点，但热点涨停进不去；
2. 盘中走势和 MACD/SKDJ/RSI 等技术指标感知不到；
3. 量能/量比、什么时候什么价格进和出没有；
4. 结论：推荐了，但操作价值不大。

**现状核对（代码/数据，不含推测）**：

| 能力 | 现状 | 证据 |
|---|---|---|
| 盘前热点 | P01 正文只有“新闻 + 概念 + 样本观察”，无价格/买点；选股来源是昨日涨停池 | `push_templates::render_bound_preopen_news_hot`（仅 name/code/concept/news）；P01 输入取 `LimitPools` |
| 技术指标 | 计算模块齐全：MACD/KDJ/SKDJ/RSI/背离/多周期；但只进 pipeline 评分与 offline sell_reminder，**未进任何 ticket/盘中推送** | `src/indicators/{macd,kdj,skdj,rsi,cross,divergence}.rs`、`src/strategy/boll_macd.rs`；`grep ticket_card` 之前为 0 |
| 量能/量比 | 日线 `stock_daily.volume_ratio` 有值；实时 `TopStock.volume_ratio`（f10）有值；但没有把量比与进出场放在同一张卡上 | `stock_daily` 11-12 每票有 volume_ratio；`market_data::TopStock` |
| 进出场 | 提案有回踩区间/突破确认/放弃价；持仓有止损参考线与动作倾向；但三处分散，没有“进/出/状态”统一视图 | `ticket_decision::DecisionContext`、`buy_zone`、`holding_plan::position_intent` |
| 分钟级指标 | 无分钟 K 表；ExternalV1 合同有 `MinuteData`，2026-11-14 `GetCapabilities` 实测 `ADMITTED/runtimeAvailable=true`（Tencent/Sina/Tdx）；端到端实测 Sina 可返回 complete=true，Tencent 网络 reset，Tdx 仅交易时段；主仓 `MarketCapabilitiesGateway::minute_data` 仍只走本地桥 `MinuteData`（`market_capabilities.rs:160`），ticket 路径未接 ExternalV1 | `market.proto:322`；`src/data_gateway/market_capabilities.rs:146-168`；端到端 16:29 后端点 dial timeout，稳定性待查 |

**P7 实施项**：

- **7.1 决策卡（第一版已落）**：`src/monitor/ticket_card.rs` + `src/bin/ticket_card.rs`。
  每票输出：日线 MACD/KDJ/SKDJ/RSI、量比、进（回踩区间/突破确认/放弃价）、
  出（持仓止损参考线/减仓区/动作倾向）、状态（进入区间/高于区间/低于区间/
  已触发/已跌破放弃）、缺失项。指标一律日线口径并标注 `as_of`；
  没有分钟数据就不冒充盘中指标。
- **7.2 P01 可执行化（第一版已落 2026-11-13）**：P01 正文逐票追加价格事实
  （昨收/连板/封单/炸板）与“昨日涨停·不追高，等回踩/突破”，并用
  `evidence_date` 当天的 `ticket_decision` 追加“计划: 区间 lo~hi｜突破 x｜放弃 y
  （MM-DD 提案）”；没有提案写“计划: 无（等 15:40 生成）”。
  已落：逐票“指标: 日线(MM-DD) …”行（09:00 只读 `business_date` 前已收盘日线）；
  无正式提案时用 `buy_zone` 生成“临时参考”区间，并标“无正式提案，非自动买入”。
- **7.3 盘中感知（已落 2026-11-14）**：09:25 有完整日线指标/量比/区间状态；
  定向监控有量价/提案区间/state_key；突破确认触发附一行日线指标
  （`TriggerHit::render_with`，只读不参与触发）；R-07 有日线指标行。
  盘中仍保留现价/涨跌幅，指标一律标日线日期，不冒充盘中。
- **7.4 分钟级指标（2026-11-14 已接 ExternalV1 路由，待盘中验收）**：ExternalV1 合同已有
  `MinuteData`（`market.proto:322`），2026-11-14 `GetCapabilities` 实测
  `ADMITTED/runtimeAvailable=true`（Tencent/Sina/Tdx）；同日 16:29 用 mTLS
  grpcurl 端到端实测：Sina 返回 `complete=true`、`sourceAt=2026-11-13T15:00+08:00`；
  Tencent 报 `Network Error ... os error 10054`；Tdx 报非交易时段不可用。
  但主仓 `MarketCapabilitiesGateway::minute_data` 只走本地桥 `MinuteData`
  （`market_capabilities.rs:160`），本地桥分钟源是 TDX。下一步评估给 minute
  增加 ExternalV1 路由（复用 quotes/books 的 `DATA_GATEWAY_QUOTE_BOOK_ROUTE` 模式），
  并在路由里保留健康检查/失败显式降级——16:31 起同一端点 dial timeout（TCP
  50052 仍 open、Windows VM 在运行），说明对端 gRPC 服务会挂起，不能假设常驻；
  **20:35 复测已恢复**：`GetHealth live=true ready=true`，可以开始接 minute 路由。
  没有可用源就不做盘中 MACD，不用日线值冒充。T0Evidence 恢复另见 A2。
  **2026-11-14 已落**：`build_external_native_query_request` 增加 `MinuteData`
  （`magic.market.minute_data.request` v1，preferred_provider=Sina，date 可选）；
  `GrpcSource::minute_data_external_async` 逐 record 解析 `minute_point`
  （`minute_at` 支持 `YYYY-MM-DD HH:MM` 与 RFC3339，票号/status 校验）；
  `MarketCapabilitiesGateway::minute_data` 默认走 ExternalV1，
  `DATA_GATEWAY_MINUTE_ROUTE=local` 可回退本地桥。单测：request 2/2、
  `minute_at` 1/1；e2e grpcurl 600703 返回 238 条、`complete=true`。
  **边界**：路由已落到 `MarketCapabilitiesGateway`；2026-11-14 又接了 monitor
  只读消费者：交易日 10:30/14:00 各一次，对活跃票（最多 10）拉 60min/15min
  评估，只推“命中数/信号/风险/是否共振”，不推建议入场价、不参与触发；
  每槽位写 `data/minute_review/<date>-<slot>.done`，重启不重复。
  仍待盘中验收数据完整性/耗时，不能把本条当 7.4 全量验收。
- **7.5 验收（部分已落）**：决策卡 CLI 实跑（600703）已能回答“现在什么状态、
  进价在哪、放弃/止损在哪、指标和量能什么状态”，缺数据进 `missing`；09:25 已带
  竞价量比/日线指标/提案状态；P01 已带价格事实＋上一交易日计划价位＋日线指标摘要。
  未覆盖：量比未参与触发（只显示）、无分钟级指标、成交回执仍缺。

**7.2 P01 可执行化（已落价格计划行＋日线指标；量比未做）**：

- 已落：`P01BoundHead` 的 `recommend_price/streak/sealed_amount/turnover/break_count`
  渲染为「价格: 昨收 x｜连板 n｜封单 x亿/万｜炸板 n」；昨日涨停写
  「昨日涨停（不追高），等回踩/突破；情绪型竞价参考价见 09:25」。
- 已落：`enrich_p01_plans` 按 `code + evidence_date` 读 `ticket_decision.context_json`，
  渲染「计划: 区间 lo~hi｜突破 x｜放弃 y（MM-DD 提案）」；无提案写
  「计划: 无（等 15:40 生成）」。价位只展示，不参与给价；计划字段不在
  `P01CanonicalSourceBinding` 结构里，但会改变 `rendered_content_sha256`。
- 已落：`ticket_card::daily_note_before` 读 `business_date` 前已收盘日线，输出
  “指标: 日线(MM-DD)：MACD …｜KDJ …｜SKDJ …｜RSI …｜形态 …｜5日量比 …”；
  没有日线就不输出该行，不补 0。
- 已落：无正式提案且 `buy_zone` 给出区间时，P01 写
  “临时参考 …（MM-DD 无正式提案，非自动买入）”；不写成 ticket 决策，也不参与给价。
- 数据边界：`buy_zone` 无区间/超买时仍写“计划: 无”，不补价位。
- 兼容：不新增 source binding；`P01BoundHead` 新字段只用于渲染。

**7.3 09:25/盘中感知（设计，未实现）**：

- 09:25 `PriceLine` 增加逐票 `volume_ratio`（`auction_volume_ratio`，缺失写 N/A）
  与 `tech`（日线指标摘要）；状态用**竞价现价**判区间：进入/高于/低于/跌破放弃。
- 定向监控正文追加 `区间 lo-hi｜状态 …｜量比 …`，只在状态变化时推
  （现在每天 100+ 条纯价格提醒，信息密度低）。
- 突破确认已补参考语义，再补一行量比/指标（日线，标日期）。
- 边界：盘中指标仍是日线口径，不伪装分钟级；量比若只有日线值，必须标
  “日线量比”，不能写成实时量比。

**7.6 第二轮缺口审计（2026-11-13，代码/数据实证）**：

| 优先级 | 缺口 | 证据 | 影响 | 处理 |
|---|---|---|---|---|
| P0 | 量比不参与决策 | `EntryPolicy::evaluate_with_trigger_level` 只判价位；`confirmation=price_only`、`missing_fields` 含 `volume_ratio`（`ticket_decision.rs:11-12,348-403`）；`buy_zone.volume_ratio` 只展示（`buy_zone.rs:421,467`） | 提案文案写“量比>1.2 才算有效”，系统实际不校验；用户看到的是未兑现的条件 | 文案已改“量比未校验（自行确认）”（2026-11-14）；首版台账无优势，A 门未做 |
| P0 | P01 有价不显示 | `P01BoundHead` 已有 `recommend_price/streak/sealed_amount/turnover/break_count`（`p01.rs:220-242`），`render_bound_preopen_news_hot` 只用 name/code/concept/news（`push_templates.rs:18353-18373`） | 盘前热点只有故事，没有价格/买点 | 已落：价格行＋计划价位＋日线指标（2026-11-13） |
| P0 | 09:25/定向监控/R-07 无量比/指标 | `PriceLine` 无 volume 字段（`ticket_auction_price.rs:128-149`）；定向监控只 render code/name/price/change（`watch_pool_monitor.rs:63-68`）；R-07 只有 trigger/lo/hi/stop/reason（`push_templates.rs:2849-2878`） | 用户“感知不到走势/量能/指标” | 09:25/定向监控已落；R-07 已落并部署（2026-11-14 14:55）；突破确认已加日线指标行（2026-11-14） |
| P0 | 持仓只有成本止损 | `holding_plan::position_intent` 只用 `cost*0.92` 与浮盈阈值（`holding_plan.rs:36-60`），无 MA20/ATR/结构位 | 深度浮亏时“止损线”远高于现价，不可执行 | 卡已标“已跌破”；技术止损单列规则，先不擅自加 |
| P1 | 无分钟 K | `sqlite_master` 无 minute/kline 表；TDX 5min 源不可用（A2） | 盘中 MACD/KDJ 做不了 | 7.4，先评估 ExternalV1/腾讯分钟线 |
| P1 | `is_limit_up` 死字段 | `stock_daily` 11-10..11-12 `SUM(is_limit_up)=0`；无 `SELECT ... FROM stock_daily` 消费者；现用 `pct_chg >= limit_up_pct` 计算 | 任何依赖该列的判断都会误判 | 不使用该列；后续清理或回填 |
| P1 | 零宽区间 | 23 个 open 提案中 4 个 `low=high`（002419/300757/002436/301366，均 breakout） | 卡片显示“4.83-4.83”，像坏数据 | 已落：改渲染“触发位 X”；不伪造区间 |
| P1 | P01 当天无入场计划 | P01 09:00 开票 `observing`，提案要等 15:40；早上只有新闻 | 热点票当天没有可执行价位 | 已落：正式提案优先；无提案用 `buy_zone` 临时参考并标注 |
| P1 | 成交回执缺失 | `ticket_signal_execution` 只是信号结果账本，不是用户成交；paper 账本 0 条 `Executed`（12.8）；用户当天真实买入要等下一份快照才进持仓 | 触发了也不知道你买没买，“什么时候出”只能等快照 | 先明确“信号≠持仓”；成交回执另立（paper/券商导入） |
| P2 | 定向监控无每日上限 | 状态机已有：`state_key` + 同状态 30 分钟窗（`main.rs:15738-15760`），量价/提案区间已附（`watch_pool_monitor.rs:63-100`）；每日上限 4 条/票/日 + 计数落 `data/directional_daily_count.json`（2026-11-16） | 11-13 单票最多 8 条；11-16 实测仍是 8 条（002425），根因是 11:31 重启把内存计数清零，不是上限逻辑本身 | 已落持久化计数并在部署时按当日 push_log 反填；11-16 的超发是历史样本，11-17 起验「重启后不再超发」 |
| P1 | OrderBook 能力只由 T0Evidence 标记 | 已落：ExternalV1 腾讯五档精确响应通过后标 OrderBook；monitor 09:25 也实际调用一次 `order_books` 验证（`[盘口] 09:25 验证 provider=...`，2026-11-15）。T0 严格批次保留 | 腾讯五档可用也不被 DataMode 承认；09:25 只能写“不含承接判断” | 已接 monitor 消费者；周一确认 provider 是否 Tencent、DataMode 是否转 Complete；若 provider 非 Tencent，仍不会标 |
| P1 | 09:25 只覆盖情绪型 | 已落：`ticket_auction_price` 对趋势型输出只读复核（`TrendReviewLine`，不给价/不进 evidence_facts，2026-11-14）；情绪型给价逻辑不变 | 趋势型早上只有前晚 R-07 | 已落只读复核，待 11-16 盘中验收；趋势型仍按明日计划 ma 回踩 |
| P1 | 指标参数口径未确认 | MACD 6/13/5、SKDJ 40/5、KDJ 9/3/3、RSI 6/12/24（`indicators/mod.rs`） | 与你软件里的默认参数可能不同，数值会不一致 | 确认是否改用标准 MACD 12/26/9；确认后写进卡和文档 |
| P1 | 实时账户未接入 | 09:25/持仓正文写「实时账户未接入」；成本/数量来自最新快照，盘中可用数量未知 | 盘中减仓/止损动作可能撞 T+1；浮盈亏是快照口径 | 6.4/12.10 已记录；需券商实时可用量或明确“按快照” |
| P1 | P01 可成交性已实测为 0/3 | 0.15 实测（`9d87c0603`）：P01 alpha +5.18%，但可成交 0/3 | 与“热点涨停进不去”完全一致，不是感觉 | 已改为“不追涨停 + 上一交易日计划价位” |
| P2 | 09:25 持仓动作未判 T+1 | 决策卡 `build_card` 已读 `bought_quantities_on` 算 `fully_locked`（`ticket_card.rs:216-238`）；09:25 仍传 `false`（`ticket_auction_price.rs:817-823`） | 09:25 时点通常没有当日买入，实际影响小；口径不一致 | 低优先：09:25 改同口径，避免重跑/竞价成交场景误发“减仓” |
| P2 | 无跟踪止盈/技术止损 | 只有 `cost*0.92` 与浮盈阈值；无移动止盈、MA20/ATR/结构位 | 盈利回撤与趋势破坏没有退出规则 | 单独立规则，先在文档评审，不擅自加 |
| P2 | ST 5% 涨停未识别 | `ticket_regime::limit_up_pct` 只分 20cm/10cm；BSE 30% 已补（2026-11-14，43/83/87/88/920→29.5），ST 5% 仍不会被标涨停 | 卡对 ST 票的“昨日涨停”判断可能漏；BSE +10% 不再误判为涨停 | ST 需要名称/`is_st` 输入后再补，不能靠 code 猜 |
| P2 | P-02 竞价量能价位（只读展示已落 2026-11-15） | `render_auction_volume` 逐票高开%/量比；观察池票现在追加 `└ 观察池参考区间 …（未核验成交，非自动买入）`，来源 `ticket_card::watch_pool_plan_line` | 只覆盖 `proposal_status='open'` 且 `valid_until` 未过的最新提案；不在观察池/已触发/已失效的票仍只有量比 | 若 09:25 竞价异动票不在观察池，量能榜仍无价位（按口径如此，不硬塞） |
| P2 | 文档未完成项 | 6.10 逐模板矩阵、6.8 时间门、WP8 | 见下方清单 | 6.9/6.5/12.4.7 已完成；6.6 调度已落；7.3/7.4 部分；按剩余清单推进 |
| P0 | 盘后 16:00 明日计划偶发不出 | 原块在 `market_loop` 内层循环的盘后段（`main.rs:13411`）；`data/buy_zone_pushed/` 只有 11-09~11-13 五天且时间都在重启时刻，11-14/11-16 缺失、日志 `[可买价]` 0 次 | 周五与前一日都没有明日计划；盘后其他块（排雷/观察池存档/日线均线）同日也无日志 | 已落：`post_close_plan_scheduler` 独立调度（`8b237a4a5`，2026-11-16 17:36 部署，18:12 再随文案同批）；17:40 补推成功 3516 字，重启不重推已实测。盘后分支为何没被走到仍未定位 |

**7.7 量价形态识别（2026-11-13 补）**

补之前的能力边界：

- `trend_analyzer::volume_status` 只有四类：放量上涨/放量下跌/缩量上涨/缩量回调，
  按 `volume_ratio_5d` 以 1.8/0.8 分档；只在旧 pipeline 的技术报告里用，
  ticket/盘中推送都没有。
- `indicators::divergence` 是价格 vs MACD/KDJ 背离，不是量价背离。
- BR-070 是板块级“量价反向”找新闻归因；`opportunity::discover` 的
  “低位放量卡位”是候选打分，不是逐票形态识别。
- 结论：放量滞涨、缩量涨停、放量涨停、量价背离此前都没有专门实现。

已落（仅 `ticket_card` CLI，未接推送）：

- 新增 `VolumePriceView`：5 日量比（当日量 / 前 5 日均量）、振幅、形态 tags。
- 判定顺序：涨停优先（缩量涨停 ≤0.8 / 放量涨停 ≥1.8 / 涨停量能中性），
  再放量滞涨（量比 ≥1.8、|涨跌幅| ≤1%、振幅 ≥3%），再放量上涨/下跌、
  缩量回调/上涨，最后量价正常。
- 阈值 1.8/0.8/1%/3% 与 `trend_analyzer` 同量级，是观察口径，不是买卖信号。
- 实跑（2026-11-12，65 张卡）：放量涨停 5（002205/600467/600558/600327/603366）、
  涨停量能中性 4、缩量回调 6、放量上涨 5、缩量上涨 2、放量下跌 2；本批没有
  缩量涨停/放量滞涨样本（是这批票没出现，不是没实现；单测覆盖两种形态）。
- 接线状态（2026-11-14）：09:25（量价 tag）、定向监控（量价+5日量比）、P01（日线摘要）、
  R-07（日线摘要）均已带这些 tag；盘中仍只有 f10 量比，没有累计量序列，
  不能做严格盘中形态。

仍缺：

- 量价背离（价格创新高但量能低于前高）未实现；需要先定“前高日成交量”口径。
- 缩量涨停的两种含义（锁筹 vs 流动性差）没有上下文区分；需结合流通市值/
  换手/连板高度。
- 阈值未用触发后收益校准，先积累样本。
- 卡里的“5日量比”是自算值，和 `stock_daily.volume_ratio` 可能不同；
  两者都显示时必须标口径，不能混用。

**7.8 下一步开发顺序（2026-11-13 排定）**

原则：先改每天必看的推送（09:25、P01），再改盘中提醒，最后补数据和规则；
每项都要有下一交易日实盘验收，不先做大重构。

第一批（11-16 周一可验收）：

1. **09:25 逐票可执行化（7.3a）**
   - `ticket_auction_price.rs`：`PriceLine` 加 `volume_ratio/tech/status`；正文加
     “量比 / 日线指标 / 区间状态”。
   - 验收：11-16 09:25 每条含三项；抽 3 票与 `ticket_card` 对齐；缺数据写 N/A。
   - 风险：日线指标滞后，必须标“日线（MM-DD）”，不能冒充盘中。
2. **P01 价格计划（7.2）**
   - `push_templates.rs` + `buy_zone`：每 head 加 进/突破/放弃/量比/指标；
     没有正式提案时标 `provisional`。
   - 验收：每票有价格；涨停票只写“不追高/等回踩”，不得出现“可买”。
3. **券商导入防呆（2026-11-13 暴露）**——已落并已用真实委托验证（2026-11-16）：
   脚本已有“已报且成交 0”/冻结资金检查，默认不写库，`--allow-pending` 才放行。
   7475 差额已解释：11-13 600667 太极实业 证券买入 12.45×600 状态“已报”未成交，
   冻结本金 7470.00 + 佣金 5.00 = **7475.00**，属冻结资金而非数据错误。
   同日真实成交只有 600703 三安光电 9.39×500（4695 元）；11-13 快照 600703
   500→1000 股、成本 17.443→13.422，与 (500×17.443 + 4695 + 5.05)/1000 = 13.4216
   吻合，说明快照已正确吸收该笔成交；001216 16.00×200 已撤、600703 9.90×500
   卖出“已报”未成，均未进快照，正确。
   同时修复一个真实缺陷：委托表原先用固定列数整行正则，券商导出少一列时 4 条真实
   委托解析为 0 条，防呆静默失效；已改为按空白分列并在“无持仓行”时也输出未终结委托。
   新增 `scripts/import_broker_fills.py`：把委托表里的**真实成交**幂等写入 `trades`
   （source=manual_broker），已报/已撤/废单跳过，按 (code,direction,price,shares,traded_at)
   去重，费用按东财默认估算（佣金 max(5,0.025%)＋过户 0.001%，卖出加印花税 0.05%）。
   现状：`trades` 与最新快照只对得上 001216（500=500）；002131/002421/600396/600667
   为负、600703 只有 11-13 那 500 股——台账从 2026-10-21 才开始，之前建仓成交未入库，
   补齐需要券商历史成交明细，不靠推断补写。

第二批（1–2 周，需拍板）：

4. **量比进触发（先 B 后 A）**：展示并标“未参与触发”已落；首版台账
   （`scripts/ticket_volume_ratio_audit.py`，2026-10-28~11-13，326 次触发）显示
   前一日量比 >1.2 组 T+1 -0.36% / T+5 +1.70%（n=94），≤1.2 组 +0.38% / +2.03%（n=232）；
   低量比组（≤0.8）反而更好：T+1 +0.78% / T+5 +2.04%、T+5 胜率 63.6%（n=69）。
   触发日全日量比分组同向。**暂不把量比做成硬门**，继续观察；入场价用触发日收盘，
   不是真实成交，结论只作方向性证据。
5. **定向监控降噪 + 量价 tag（7.3b）**：状态机（state_key + 同状态 30 分钟窗）
   与量价/提案区间已落；每票每日上限 4 条已落（2026-11-14），60 分钟窗未单独加，
   沿用同状态 30 分钟窗。
6. **决策卡 T+1**：`build_card` 已接 `bought_quantities_on` 算 `fully_locked`；
   09:25 仍传 `false`，但 09:25 时点通常无当日买入，影响小，列为低优先口径统一。
7. **持仓技术退出**：先展示 MA20/ATR/结构位参考，不做硬拦；硬规则单独评审。

第三批（方案债/数据）：

8. 12.4.7 切读（proposal/eviction）——已完成（2026-11-14）。
9. **方案债状态（2026-11-14 校正）**：
   - 6.9：统一入口已落（`ticket_audit_all.py`，11-12 65 PASS），剩连续 3 日验收（时间门）。
   - 6.5：P01/09:25/盘中公告事件与证据包已接线（`p01.rs:1707`、`main.rs:15548/15783`），
     剩全市场分页 Gate A（非 ticket 主线）。
   - 6.6：data_gateway/CLI external prefetch 已落（`grpc_source.rs:4498`、
     `ticket_fundamentals.rs:294`）；monitor 盘后调度已落（16:30 后补缺缓存），
    09:25 读缓存已接；第二来源未做。
   - 6.10：candidate_triggered 参考语义已落（`81a4ee4be`）；逐模板矩阵未做。
   - 6.8：时间门；WP8：`TICKET_ENTRY_POLICY=shadow` 未切 `new`；WP5 已激活
     （runtime `TICKET_OUTPUT_CONTRACT=1`）。
10. OrderBook 口径：腾讯五档是否允许标 capability（需拍板）。
11. 分钟级指标：无源，评估 ExternalV1/腾讯分钟线。
12. T0Advice：等 B/C/D 决策；不选则挂起。

**2026-11-14 状态校正（按代码/日志复核，不改行为）**：
已完成：6.9 统一入口（11-12 65 PASS）、6.5 P01/09:25/盘中公告接线、12.4.7 读路径切读、
券商导入防呆（待 dry-run 确认 7475）、BSE 30% 涨停阈值。
部分完成：6.6（external 预取 + CLI + monitor 16:30 调度已落，09:25 读缓存已接；第二来源未做）、
6.10（candidate_triggered/明日计划已修，P01/R-07/持仓/竞价量能四态未补）。
已落：7.3（09:25/定向监控/突破确认/R-07 均带指标或量价状态）。
未做：持仓技术退出硬规则、ST 5%、OrderBook 口径、
MACD 参数确认、实时账户/成交回执、6.8 时间门、WP8 切 new、per-push 数据依赖。

决策点：量比（首版台账无优势，维持 B）、MACD 参数（6/13/5 vs 12/26/9）、技术退出是否硬规则、
OrderBook 口径、T0 选项。

**2026-11-13 第一批实施状态**（决策：量比 B、MACD 保持、技术退出先展示）：

- 09:25：`PriceLine` 已加 `auction_volume_ratio/tech_note/plan_note`；正文逐票追加
  “竞价量比（未参与触发）｜日线(MM-DD) MACD/KDJ/SKDJ/RSI｜量价 tag｜提案区间/突破/
  放弃/竞价位置”；终态提案标“仅复盘”。`cargo test --lib monitor::ticket_auction_price`
  11/11 通过。
- P01：每 head 追加“昨收/连板/封单/炸板｜昨日涨停（不追高），等回踩/突破；
  情绪型竞价参考价见 09:25”，只用绑定里已有字段；binding 结构不变，但渲染文本
  变化会改变 `rendered_content_sha256`。
- 导入防呆：`import_broker_snapshot.py` 解析委托表；`已报` 且未成交的买单计入冻结，
  dry-run 报警；存在未终结委托时 `--apply` 默认拒绝，需 `--allow-pending`。
  今天这份快照实跑会报 600667 冻结 7470、600703 卖单 500 未终结。
- 部署范围：runtime 只差 4 个文件——`ticket_auction_price.rs`（267 行/12 hunk，全是
  本次改动）、`ticket_card.rs`（新文件）、`monitor/mod.rs`（仅 `pub mod ticket_card`）、
  `push_templates.rs`（47 行/2 hunk，全是 P01 行）；没有夹带 11-07 以来的其他改动。
- 验收：11-16 09:25 每条含量比/日线指标/量价/提案；P01 每票有价格行；导入 dry-run
  先报警。
- **2026-11-13 16:21 已部署**：runtime release `monitor` 55,061,432 bytes；pid 39233；
  `startup_health_check=degraded`（`perf_recent=false`，按惯例，启动后指标累积再看）；
  旧二进制备份 `target/release/monitor.bak-20261113-1625`。二进制字节校验含
  “竞价量比 / 未参与触发 / 日线( / 提案：区间 / 昨日涨停（不追高） / 仅复盘”。

**2026-11-13 第二批（定向监控）实施状态**：

- `WatchAlert` 增加 `volume_price_note / plan_note / state_key`；每条异动第二行输出
  “量价 缩量回调｜5日量比 0.73｜提案 区间 10.25~10.85｜低于下沿”。
- `state_key` 取 `in_zone/above/below/abandon/no_plan/no_proposal/no_range`；
  调用方去重键改为 `(票, 级别, 状态)`：同状态仍 30 分钟一次，状态变化立即推。
- 单测 `monitor::watch_pool_monitor` 6/6 通过（含量价/提案渲染、状态分类）。
- 未部署；runtime 差异只有 `watch_pool_monitor.rs`（188 行/5 hunk）、`main.rs`
  （20 行/1 hunk）、`ticket_card.rs`（+10 行）三处，均是本次改动。
- **2026-11-13 17:24 已部署**：runtime release `monitor` 55,011,752 bytes；pid 48341；
  `startup_health_check=degraded`（`perf_recent`，按惯例）；旧二进制备份
  `target/release/monitor.bak-20261113-1700`。二进制校验含“量价 / 提案 / 跌破放弃 /
  高于上沿 / 低于下沿 / 在区间内 / state=”；实盘验收看 11-16 09:30 后的定向监控。
- 未做（2026-11-14 更新）：每票每日上限已定 4 条并落代码；60 分钟窗未单独加，
  沿用同状态 30 分钟窗。11-13 的 106 条/单票 8 条是改动前数据，待 11-16 验收。

**2026-11-13 第三批（决策卡 T+1 / 技术参考）已落（CLI）**：

- `TechView` 增加 `ma20/atr14`；持仓卡输出
  “技术参考: MA20 x（现价站上/低于）｜ATR14 x｜1×ATR 参考位 x｜2×ATR 参考位 x”。
  只展示，不做硬止损/硬减仓。
- 新增 `trade_ledger::bought_quantities_on(conn, date)`；`Card.locked_shares` 记录当日
  买入锁定股数，持仓动作按 `fully_locked` 判定，卡上输出“今日买入锁定 N 股（T+1）”。
- 验证：`monitor::ticket_card` 3/3 通过；生产库副本实跑 600703 输出
  “今日买入锁定 500 股（T+1）｜技术参考: MA20 9.49（现价低于）｜ATR14 0.40｜
  1×ATR 参考位 8.96｜2×ATR 参考位 8.55”。卡仍用 11-12 收盘（11-13 日线未入库）。
- 边界：只影响 `ticket_card` CLI，不改 09:25/monitor 的给价与触发；09:25 仍按未锁定
  处理（发生在开盘前，当日买入尚未形成）。monitor 无需重编。

**2026-11-13 第四批（P01 计划价位）已部署**：

- `enrich_p01_plans` 按 `code + evidence_date` 读 `ticket_decision.context_json`，
  P01 逐票追加“计划: 区间 lo~hi｜突破 x｜放弃 y（MM-DD 提案）”；无提案写
  “计划: 无（等 15:40 生成）”。价位只展示，不参与给价。
- 验证：`cargo test --bin monitor p01_` 41/41 通过（含新增计划行/零宽区间用例）。
- 部署：runtime release `monitor` 55,049,280 bytes；pid 57813；
  `startup_health_check=degraded`（`perf_recent=false`，按惯例）；旧二进制备份
  `target/release/monitor.bak-20261113-1830`。
- 边界：09:00 只读 `evidence_date` 的 15:40 提案；当天 15:40 之前没有新计划，
  无提案时明确写“无”，不生成临时 `buy_zone` 价位。

**2026-11-13 第五批（零宽区间 / 09:25 突破语义）已部署**：

- 零宽提案（`low==high`，23 个 open 里 7 个 breakout）不再渲染 `4.83~4.83`，
  卡片/P01/09:25/定向监控统一写“触发位 X”，并省略重复的“突破确认”。
- 09:25 对 `entry_mode=breakout` 改用 `trigger_level` 判位置：站上写
  “竞价站上触发位（价格已触及，非成交）”，低于写“竞价低于触发位（等待）”；
  不再把突破型误写成“高于上沿（不追）”。
- 验证：`monitor::watch_pool_monitor` 6/6、`p01_render` 3/3 通过；`cargo check --bin monitor`
  通过。
- 部署：runtime release `monitor` 55,077,360 bytes；pid 65037；
  `startup_health_check=degraded`（`perf_recent=false`，按惯例）；旧二进制备份
  `target/release/monitor.bak-20261113-1840`。为编译 `ticket_card` 的 T+1 依赖，
  同时同步了 `trade_ledger.rs` 的 `bought_quantities_on`（只新增函数）。

**2026-11-13 第六批（P01 日线指标行）已部署**：

- 新增 `ticket_card::daily_note_before(conn, code, before)`：读 `before` 之前已收盘
  日线，输出“日线(MM-DD)：MACD …｜KDJ …｜SKDJ …｜RSI …｜形态 …｜5日量比 …”；
  无日线返回 `None`，不补 0。
- P01 逐票在计划行后追加“指标: …”；09:00 用 `business_date` 作为不含上界，
  因而取到 `evidence_date` 当天的收盘指标；取不到就不输出该行。
- 验证：`monitor::ticket_card` 4/4（含新增格式化用例）、`p01_render` 3/3 通过；
  `cargo check --bin monitor` 通过。
- 部署：runtime release `monitor` 55,056,888 bytes；pid 94043；
  `startup_health_check=degraded`（`perf_recent=false`，按惯例）；旧二进制备份
  `target/release/monitor.bak-20261113-2240`。

**2026-11-14 第七批（R-07 明日观察池日线摘要）已落（源码，未部署）**：

- `WatchItem` 增加 `note`，渲染在“理由”后一行：`指标: 日线(MM-DD)：MACD …｜KDJ …｜SKDJ …｜RSI …｜形态 …｜5日量比 …`。
- `load_r07_daily_notes` 在 dedup 后按票调 `ticket_card::daily_note_before(code, trading_date+1)`
  （含当日；21:00 当日日线尚未入库时自然落到最近一根，行内自带日期，不用旧值冒充当日）。
  DB 未初始化/取连接失败/单票查询失败只跳过该行，不让 R-07 失败。
- 只读展示，不参与价位与 counted binding；正文多一行会改变 `rendered_content_sha256`。
- 验证：`cargo test --bin monitor r07_tomorrow_watch`（含新增 note 用例）。
- 边界：R-07 仍以 `closing_valuation` 同日收盘价定位，日线摘要只补指标/量价事实。

**2026-11-14 14:55 已部署（R-07 日线摘要 + 12.4.7 切读 + watch_pool_build 修复同批）**：

- runtime 源同步 5 个文件（`push_templates.rs` / `ticket_card.rs` /
  `ticket_entry_proposal.rs` / `ticket_eviction.rs` / `watch_pool_build.rs`），
  同步前逐一确认 runtime 版本 == `9177f17cd`，未夹带其他改动。
- release `monitor` 55,095,136 bytes；pid 38535；`startup_health_check=degraded`
  （`perf_recent=false`，按惯例）；旧二进制备份
  `target/release/monitor.bak-20261114-1455`；14:59:32 broker 启动完成。
- 二进制字节校验：`提案候选查询失败`=1、`淘汰候选查询失败`=1、`日线摘要跳过`=2。
- 验收：11-16 15:40 提案轮看候选数（基线 9）与无 `[dual]` 日志；
  11-16 21:00 R-07 每票多一行“指标: 日线(…)”；若 21:00 当日日线未入库，
  行内日期为上一交易日（11-13 实测日线行 21:34 CST 才写入）。

**2026-11-14 16:23 已部署（量比台账 + 诚实触发文案）**：

- 源码 `e4ca90ce2`；runtime 同步 `buy_zone.rs` / `ticket_entry_proposal.rs`，
  同步前 runtime 版本 == `e2f2524b2`（未夹带其他改动）。
- release `monitor` 55,068,656 bytes（build 20m10s）；pid 70864；
  旧二进制保留 `target/release/monitor.bak-20261114-1455`（55,095,136 bytes）。
- 16:27:02 `startup_health_check=degraded`（`perf_recent=false`，按惯例）；
  16:23:56 `selection-v2 capability=disabled reason_code=activation_not_effective`
  （与本次改动无关，见 data-gap B1）。
- 二进制字节校验：新 `量比未校验` 命中；`确认条件：量比` 为 -1；旧二进制
  `确认条件：量比` 命中、`量比未校验` 为 -1。
- 影响边界：只改提案触发说明文案，不改价位/选票/触发逻辑；已写入库的旧提案
  文本不变，重启后的新提案才用新文案。
- 验收：下一轮提案（11-16 15:40）正文应出现“量比未校验（自行确认）”，
  不再出现“确认条件：量比>1.2”。

**2026-11-14 18:12 已部署（北交所涨停阈值 30%）**：

- 源码 `175f77853`；runtime 同步 `ticket_regime.rs`，同步前 runtime 版本 ==
  `175f77853` 的父提交（未夹带其他改动）。
- release `monitor` 55,062,056 bytes（build 16m59s）；pid 13624；
  旧二进制保留 `monitor.bak-20261114-1623`（55,068,656 bytes）。
- 18:12:28 `startup_health_check=degraded`（`perf_recent=false`，按惯例）。
- 影响：`limit_up_pct` 对 43/83/87/88/920 从 9.85 改为 29.5；北交所 +10% 不再
  被误判涨停。近一月生产库只有 2 行落在 9.85~29.5 区间（920592 11-02 +13.79%、
  920576 10-29 +12.26%），影响面小但方向正确。
- 测试：`monitor::ticket_regime` 7/7；新增 `bse_ten_percent_gain_is_not_limit_up`。
- ST 5% 仍未识别，原因是没有名称/`is_st` 输入；已在 7.6 P2 行注明。

**2026-11-14 19:49 已部署（7.3 突破确认指标行 + 6.10 明日计划参考语义）**：

- 源码 `f2787bb8a`；runtime 同步 `buy_zone_dispatch.rs`（6.10，18:56 已上线）与
  `ticket_entry_trigger.rs` / `main.rs`（7.3）。
- release `monitor` 55,049,928 bytes（build 12m11s）；pid 29377；
  旧二进制保留 `monitor.bak-20261114-2000`（55,077,160 bytes）。
- 19:54:10 `startup_health_check=degraded`（`perf_recent=false`，按惯例）。
- 6.10：明日计划 reference 下 `买点→参考区间`、`加仓价→加仓参考`、
  `目标价→目标参考`，footer 加“未核验成交/非下单指令”；文案审计新增
  明日计划/明日观察池/P01/竞价量能分类。
- 7.3：盘中突破确认触发附一行 `指标: 日线(MM-DD)…`，只读展示、不参与触发；
  读不到就省略，不阻断推送。
- 测试：`monitor::buy_zone_dispatch` 3/3；`monitor::ticket_entry_trigger` 14/14；
  `cargo check --bin monitor` 无 error。
- 验收：下一份 16:00 明日计划应出现“参考区间/非下单指令”；下一次盘中突破
  确认应多一行指标。6.10 剩余 P01/R-07/持仓/竞价量能四态断言未补。

**2026-11-14 20:29 已部署（B1 新闻解耦 + 定向监控每日上限 4）**：

- 源码 `d5414823e`（含 `23a16997a`）；runtime 同步 `news_ai_shadow.rs`、`main.rs`。
- release `monitor` 55,026,792 bytes（增量 build 2m21s）；pid 35816；
  旧二进制保留 `monitor.bak-20261114-2027`（55,075,264 bytes）。
- 20:32:04 `startup_health_check=degraded`（`perf_recent=false`，按惯例）。
- B1 解耦两处都生效：启动不再走 uninitialized 0-feed 注册；20:30:09 日志
  `NewsAggregator 已初始化 (4 feeds registered; selection_v2_enabled=false)`，
  即 selection-v2 仍 disabled 但新闻源已注册。`live_news_ai_scope` 同步不再要求
  selection_enabled。
- 定向监控：每票每日 L1 推送上限 4 条，按日期重置；状态机/30 分钟窗不变。
- 验收边界：现在是周六收盘后，`live_news_ai_scope` 只在交易/竞价时段评估权益，
  所以**不能**用今天的 `news_ai_assessment` 判断恢复；以 11-16 盘中
  `target_code` 非空为准。定向监控上限以 11-16 盘中每票条数 ≤4 为准。

**2026-11-14 21:43 已部署（7.4 minute 路由 + 09:25 趋势只读复核）**：

- 源码 `3d5d8b43a`（含 `9071b95ab`）；runtime 同步 `ticket_auction_price.rs`，
  并重编译 7.4 的 gateway/convert 文件。
- release `monitor` 55,167,656 bytes；pid 48895；旧二进制保留
  `monitor.bak-20261114-2143`（55,461,216 bytes）。
- 21:47:19 `startup_health_check=degraded`（`perf_recent=false`，按惯例）。
- 7.4：request 2/2、`minute_at` 1/1、grpcurl 238 条；但 monitor 无 `minute_data`
  消费者，路由未在本进程内被调用，**不能宣称盘中 MACD 已可用**。
- 09:25：趋势型票输出“趋势复核（只读）”，不给参考价、不进 evidence_facts；
  情绪型给价不变。单测 12/12。
- 验收：11-16 09:25 若观察池有趋势型票，应出现只读段；情绪型段落不应被它替代。

**2026-11-14 22:05 二次重启（OrderBook 库侧改动）**：

- release `monitor` 55,166,448 bytes；pid 52159；备份 `monitor.bak-20261114-2205`
  （55,167,656 bytes）；22:08:41 `startup_health_check=degraded`（`perf_recent=false`）。
- 该二进制含 ExternalV1 腾讯五档标 OrderBook 的库侧代码，但 monitor 未调用
  `order_books`，**运行行为与 21:43 版本相同**；不把这次重启当 OrderBook 已解决。

**2026-11-15 11:20 已部署（6.6 盘后预取调度 + 7.4 盘中多周期只读）**：

- 源码 `0d31aa024`；release `monitor` 55,699,728 bytes；pid 29145；
  旧二进制保留 `monitor.bak-20261115-1120`（55,166,448 bytes）。
- 11:23:47 `startup_health_check=degraded`（`perf_recent=false`，按惯例）。
- 6.6：11:23:48 日志 `[财务预取] 启动 (30 min tick, 触发条件: 交易日 >= 16:30)`；
  CLI 实测（带 runtime `.env`）`600703 kinds=3 missing=0` 写入
  `data/fundamentals/2026-11-14/600703.json`。注意：直接裸跑 CLI 会报
  `external_bundle_unconfigured`，调度子进程继承 monitor 的 `.env` 才有 bundle。
- 7.4：10:30/14:00 各一次，活跃票最多 10；只推命中/信号/风险/共振，不给入场价；
  marker `data/minute_review/<date>-<slot>.done`，推送失败不写 marker。
- 验收边界：今天是周日，两个时间门都不会触发；以 11-16 10:30/14:00 是否出现
  `[多周期]` 日志和一条“多周期只读”推送为准，16:30 后看 `[财务预取]` 是否补齐
  当日活跃票缓存。

**2026-11-15 15:32 已部署（OrderBook 09:25 实际验证）**：

- 源码 `61086423e`；release `monitor` 55,418,616 bytes；pid 55088；
  回滚二进制保留 `monitor.bak-20261115-1530`（55,699,728 bytes，11:20 版本）。
- 15:38:42 `startup_health_check=degraded`（`perf_recent=false`）；15:38:43
  `[财务预取] 启动` 已在。
- 09:25 `auction_watch_loop` 现在会先对观察池 codes 调一次 `order_books`：
  成功日志 `[盘口] 09:25 验证 provider=... records=...`，失败只 warn，不阻塞
  竞价参考价/推送。
- 验收：11-16 09:25 看 provider 是否 Tencent；若 provider=Tencent 且响应完整，
  库侧会 mark OrderBook，DataMode 才可能转 Complete。provider 非 Tencent 则
  本条仍不成立。

**当前状态**：7.1 已实跑（2026-11-13，生产库副本只读，6 持仓 + 002205 共 7 张卡）：

```
【观察】国统股份(002205) entry_proposed｜日线 2026-11-12 收 11.75 量比 1.84 +10.02%｜昨日涨停（不追高）
  指标: MACD 无交叉 柱0.41｜KDJ 69/50/108｜SKDJ 34/25/53｜RSI 77/63/56
  进: 10.25-10.25｜突破确认 10.85｜放弃 9.21（旧渲染；零宽现已改为“触发位 10.85”）
  日线状态（2026-11-12 收盘）: 已触发（站上 10.85）
```

注意：卡上的状态是**日线口径**（最后收盘 vs 价位），不是盘中实时状态；
9:25/盘中推送接入时必须用现价替换，否则会把“昨收已站上”误读成“今天可买”。

7.2/7.3 已接线（2026-11-13），7.4 受分钟数据源阻塞。本节不改变 12.x 的 ticket
批次顺序，也不把“指标可算”当成“胜率提高”。

**文档内仍未完成的项（2026-11-14 复核）**：

- 6.9：两套证据审计脚本未合并；没有真实同日“加仓 vs 回避/卖出”样本。
- 6.10：模板矩阵未逐项验收；持仓/R-07/明日计划仍只做禁止词校验。
- 6.5/6.6：公告/财报已接线，11-16 实盘验证；第二独立财务来源仍缺。
- 6.8：确认性窗口是时间门（20 个交易日），不是代码未写。
- WP5/WP8：`TICKET_OUTPUT_CONTRACT=1` 已启用；`TICKET_ENTRY_POLICY=shadow`
  仍未切 `new`，`ticket_decision` 只作影子上下文。
- P4：09:25 持仓动作已完成；观察票的“进/出”统一卡本次补（7.1）。

**2026-11-15 17:14 已部署（持仓建议只读技术退出参考）**：

- 源码 `2019ca825`；release `monitor` 55,691,680 bytes；pid 66847；
  回滚二进制 `monitor.bak-20261115-2320`（55,418,616 bytes，即 15:32 版本）。
- 17:17:25 `startup_health_check=degraded`（`perf_recent=false`，惯例）；
  17:17:26 `[财务预取] 启动`；17:14:47 `NewsAggregator 已初始化 (4 feeds …
  selection_v2_enabled=false)`。
- 新行为：`ticket_card::holding_tech_note` 生成
  “技术退出参考（只读，日线MM-DD）：MA20 x（现价±x%，上方/下方）｜ATR14 x（1.5× x）”，
  由 `holding_plan::prepare_fresh_subset` 在每轮开始时复用一个连接、按
  `daily_tech_before(code, 业务日)` 读取并塞进 `HoldingPlanParams.tech_note`，
  模板渲染在“无效条件”之后、理由之前。读不到（无库/无连接/无日线）整轮省略，
  不影响推送。
- 边界：`tech_note` 不参与 `position_intent`、不改进场/止损线，也不进
  `HOLDING_PLAN_SOURCE_BINDING_V1` 的 canonical（只影响 `rendered_content_sha256`）。
  只是把 MA20 距离与 ATR14 1.5× 摆出来，**不是**止损/减仓规则；硬规则仍需单独评审。
- 证据支撑：最新持仓快照 6 只（001216/002131/002421/600396/600667/600703）
  在 `stock_daily` 各有 ≥1231 根日线、最后 2026-11-13，因此该行今天起必然出现。
- 验证：`cargo test --bin monitor t03_holding_plan` 3/3（含新增
  `t03_holding_plan_renders_tech_note_readonly`）；`holding_plan::tests` 29/29
  （首轮一条 `durable_delivery_runtime` 用例因残留临时命名空间 AlreadyExists 失败，
  复跑通过）。
- 未覆盖：真实推送文本要等 11-16 首次持仓建议（T-03）落地后才能核对，今天周日
  不产出 T-03。

**2026-11-15 17:51 已部署（P-02 观察池票价只读）**：

- 源码 `6a5cbe3e7`；release `monitor` 55,686,016 bytes；pid 73371；
  回滚二进制 `monitor.bak-20261115-1800`（55,691,680 bytes，17:14 版本）。
- 17:54:38 `startup_health_check=degraded`（`perf_recent=false`）；17:54:39
  `[财务预取] 启动`。
- 新行为：`ticket_card::watch_pool_plan_line` 为竞价量能榜里**在观察池**的票
  追加一行 `└ 观察池参考区间 low–high（触发 x／放弃 y；未核验成交，非自动买入）`；
  首位与其他条目都渲染，不在池/无可展示提案的票不出现该行。
- 取数口径（逐条过滤，缺一不出）：`close_date IS NULL`、`stage ∈ observing/entry_proposed`、
  `proposal_status='open'`、`valid_until IS NULL OR >= date('now','+8 hours')`，
  取 `as_of DESC, created_at DESC` 第一条。已触发/失效/过期的提案不再展示区间，
  防止把“已经走过的价位”当今天可买。
- 现库证据（`mode=ro`，2026-11-15 17:4x）：符合口径 25 条/25 只；其中 20 只
  `valid_until >= 2026-11-16`（如 600519 1406.55–1426.36、002124 1.97–2.01、
  002419 4.83–4.83），因此 11-16 若这些票进竞价 Top，会看到区间行。
- 边界：只读展示，不参与 P-02 排序/去重/`notified_codes`/counted binding；
  正文多一行只改 `rendered_content_sha256`，不改选票与推送条件。
- 验证：`cargo test --bin monitor auction_volume` 11/11（含新增
  `auction_volume_renders_watch_pool_plan_note_only_when_present`）；
  `cargo test --lib monitor::ticket_card` 4/4。

**2026-11-16 11:31 已部署（P-02 量比缺失按高开%降级出榜）**：

- 背景：当日 09:25 `[竞价][P-02] 本批次不发送: source_rows=37 valid_rows=0
  missing_volume_ratio_rows=36`，量能榜整条没推；09:27–09:29 兜底 6 次均 1 秒内
  “未投递”，即 Final 阶段量比仍为空，不是发送失败。op61 的
  `auction_volume_ratio` 在 09:25 基本为 null；实时行情量比在 09:25 又因时间戳停在
  09:25:00 被 5 秒新鲜度门判 `quote_stale`。
- 用户口径（2026-11-16）：量比只取源数据、不自算；量比缺失时**照推**，量比写 N/A，
  榜单按高开%排序（“只要 1”）。
- 实现：新增 `prepare_auction_volume_snapshot_with_gap_fallback`。严格选择成功时
  行为不变（按量比排序）；仅当严格路径返回 `NoEligibleUnnotifiedRows` 时降级：
  取价格/涨幅有效且未通知的行，按 `change_pct` 降序 Top10，量比写 `NaN`。
  三处 tick 构造（loader / 观测源 / 直接构造）都改走该入口；其它拒绝原因原样返回。
- 文案：量比渲染 `—`（`format_auction_ratio`）、情绪判读 `量比暂缺`、尾注
  `量比源数据未返回（n/N），按高开%排序`。标题仍是“竞价热点量能”，量比缺失时
  “Top10 量能”实为“高开 Top10”，尾注已注明，不伪装成量比排序。
- 源码 `77d66ad15`；release `monitor` 55,709,408 bytes；pid 89407（11:31:41 启动，
  选在午休窗口避开盘中推送）；回滚 `monitor.bak-20261116-1048`（55,686,016 bytes，
  11-15 17:51 版本）。11:31:45 `NewsAggregator 已初始化 (4 feeds)`；
  11:36:18 `startup_health_check=degraded`（`perf_recent=false`，惯例）；
  11:36:20 `[财务预取] 启动`。
- 二进制字节校验：含“量比源数据未返回”“按高开%排序”。
- 单测：`cargo test --bin monitor p02_` 17/17（新增
  `p02_gap_fallback_keeps_rows_without_volume_ratio_and_sorts_by_gap`；
  原 `p02_selection_loader_retains_typed_failure_raw_batch_and_provider_contract`
  按新口径改为断言降级快照，而非拒绝）。
- 边界：不改价位、不改 `notified_codes` 去重与 counted binding；只在“量比为唯一
  缺项”时生效。若某天量比齐全，排序仍是量比降序。
- 未验证：明早 09:25 真实推送（须出榜、量比显示 `—`、尾注齐全）；同批未做报价
  分片/坏票隔离（用户仅要 1），P-02 仍受“候选集合过大→批次被拒”的间接影响，
  但因为不再依赖实时行情批次，09:25 出榜不再受该路径阻塞。

**2026-11-16 15:15 已部署（上限持久化 / 合并推送 / WP8 切 new / 7.4 分钟线修复）**：

- 源码 `9bbe448ae`、`145ba6ea5`、`c07de4a20`、`8481439a2`、`d513fe86b` 同批；
  release `monitor` 55,675,616 bytes；pid 21693（15:15:40 启动）；
  回滚 `monitor.bak-20261116-1500`（55,686,016 bytes，11:31 版本）。
- 启动：15:15:47 `NewsAggregator 已初始化 (4 feeds)`；15:19:09
  `startup_health_check status=ok`（今日首次 ok，此前惯例 degraded/perf_recent）；
  15:19:11 `[财务预取] 启动`。
- 定向监控每日上限持久化：计数落 `data/directional_daily_count.json`。
  今日重启前实测 600467 在 09:32/10:03/10:35/11:08 已 4 条，11:31 重启后又推
  13:01/13:33/14:07/14:40 共 8 条——即“重启清零”是唯一原因；部署时用 push_log
  反填 55 只、最高 8 条，重启后不再超发。
- 定向监控同轮 L1 合并：一条消息头标条数，明细按涨跌幅绝对值排序；
  单票上限、同状态 30 分钟窗、日志不变。
- WP8：runtime `.env` `TICKET_ENTRY_POLICY=new`（备份 `.env.bak-20261116-1340`）。
  活跃票 74 只中仅 16 只有 open 提案 decision context（13 只未过期），原 new 逻辑
  会跳过其余 58 只；改为有 context 用 EntryPolicy、无 context 回退 judge_legacy，
  warm 末尾输出 `[触发确认][new-fallback] N 只…`，逐票 debug 留痕。
  单测 `monitor::ticket_entry_trigger` 14/14。`policy_mode=New` 需明早 09:26 预热
  才可见（收盘后不跑预热）。
- 7.4 分钟线：改为只取最近 5 个交易日并按日降级（单日失败 warn+跳过，全部失败才
  报错）；`evaluated=0 && failed>0` 时不写槽位 marker。今日两槽 10/10 失败却写了
  marker、零推送，旧验收脚本因此误判 PASS；脚本已改为以正文投递为准。
  单测 `pipeline::multi_timeframe` 7/7。
- 新闻候选构成：15:19:18 首次输出
  `candidates scope=PublicGlobalOnly batches=4 total=70 equity=0 global=70`——
  收盘后按设计只跑 global；权益候选是否存在必须在交易时段看同一行。
- 验收脚本同步修正：7.4 要求实际投递；B1 附带最近一次候选 scope/equity/global。
- 账户：今日两笔成交已入 `trades`（id 75 卖出 1000@8.62、id 76 买入 500@8.75，
  `source=manual_broker`，费用按东财口径）；券商快照已落库：`user_position_snapshot`
  id 70（effective_at 2026-11-16 15:20:03，6 只，600703 按库存取 500 股，券商
  “证券数量 1000 / 库存 500 / 可卖 0”三者中仅库存与市值 4,330、盈亏 -4,861 自洽）；
  `user_account_summary` id 72（总资产 45,681.69、市值 33,241.00、可用现金 12,440.69、
  仓位 72.77%）。注意可用 12,440.69 > 余额 8,210.23，差额是今日卖出 8,620 的 T+0
  可用未交收，取数口径仍按“可用”记现金。
- 未验证：明早 09:25 P-02 降级出榜、09:26 `policy_mode=New` 与回退只数、
  10:30 多周期是否真正出正文、交易时段权益候选数、合并推送的实际条数。

**2026-11-17 P-02 门禁修复（用户决策 1+2）**：

- 决策：把 `AuctionVolume` 移出 `is_live_trading_kind`（`v14_adapter.rs:1515`），
  `data_mode_min` 由 `Degraded` 回到 `Down` —— P-02 的证据是 op61 Final 竞价快照，
  不该被全局实时 Quote 的 DataMode 否决（对照 R-04 的 counted-source-only 先例）。
  同时给 ExternalV1 的 health/capability 复验加 30 秒有效期
  （`grpc_source.rs` `EXTERNAL_VERIFY_TTL`）：TTL 内复用上次复验结论，
  不再每次调用都占着 permit 做两个 RPC，消掉 VM 慢时的 permit 饥饿
  （11-17 09:25:32 `external initialization permit 等待超过 10s` 即此）。
  测试夹具把 TTL 设 0，保留原有逐次复验的调用计数断言；legacy 发布路径
  `verified_at=None`，下次仍强制复验。
- 源码 `c271f7923`；11:23 release 构建完成，11:29:01 重启：`monitor`
  55,771,896 bytes、pid 80250、备份 `monitor.bak-20261117-1130`（55,693,712，
  11-17 09:00 版本）；11:32:37 `startup_health_check status=ok`。
- 验证边界：`cargo check --lib` 通过；`auction_input_operational_profile_keeps_data_down_policy`
  1/1；`grpc_source` external_ 组 6/7，`external_cached_identity_failure_never_authorizes_a_query`
  在 HEAD `38676a2ac` 上同样 30 秒超时（stash 基线对照），属既有失败，与本次改动无关。
  验收判据（2026-11-17 审查后改写）：09:25–09:30 段 P-02 **实际投递 ≥1 条**
  （`push_log` + dispatcher 成功日志），且同段 `external initialization permit
  等待超过 10s` 为 **0 次**。只看「L5 deny=0」不成立——零产出时它也是 0，
  可能连续第 7 天零投递仍被误判通过。

**2026-11-17 代码审查后的最小修复（同批上线）**：

- banner 解耦：`AuctionVolume` 移出 `requires_banner()`（`notify.rs:371`）。`data_mode_min=Down`、
  `frozen_mode_respect=false`、无日限之后，banner 已无任何能改变决策的值，
  继续要求 banner 只是多一个失败面（重启/无 banner 时被拒）。
- TTL 检查前置：`cached_external_verification()` 在取 permit **之前**执行；
  此前 TTL 只在拿到 permit 后判断，复验慢时照样占满 10s，饥饿仍可达。
- 查询失败作废缓存：`query_external_op` / `query_external_native_op` 的 RPC 失败
  一律 `invalidate_external_verification()`，死连接/失格 service 不再在 TTL 内被复用。
- 时钟改用 `SystemTime`（墙钟）：Darwin 的 `Instant` 是 mach_absolute_time，
  macOS 睡眠期间不递增，30s 陈旧上界会静默失效。
- `grpc_source_macro_legacy` 的「Health/Capabilities 不可单独复用」不变量补注
  30 秒有界例外（legacy macro 路径仍逐次复验）。
- 三份逐字相同的回写块收成 `store_external_state()`。
- 新增回归测试 `external_verify_ttl_reuses_verification_without_extra_rpc`（TTL 内
  不重复 health/capability、不新建连接）。`grpc_source` external_ 组 8 项中 7 过，
  `external_cached_identity_failure_never_authorizes_a_query` 在 HEAD `38676a2ac`
  上同样 30 秒超时（已做 stash 基线对照），属既有失败。
- 审查遗留（未处理，记为排查项）：11:29 上线未重发 selection activation
  （运行根 `config/selection/selection_activation.v1.json` 仍 10-14，日志
  `activation_not_effective`）；本次及前次缺 `--test --push-dry-run` 留痕与
  dispatch 家族穷举核实。

**2026-11-17 早盘验收（09:25–10:10）与 R-07 修复**：

- PASS：09:25 竞价参考价（`emotion=12 trend=35 quoted=11 skipped_stale=20`）；
  趋势型只读复核；突破确认 8 条含参考区间/非自动买入；定向监控单票 1 条
  （`data/directional_daily_count.json` 跨重启计数生效，今日最高 2 条）；
  12.4.7 双读日志 0 次；6.9 证据审计 PASS；09:30:02 `[触发确认] policy_mode=New`
  （WP8 切 new 已生效）。
- **P-02 仍未投递**，根因不是量比：09:25–09:30 窗口内 Sina 行情批次不完整
  （`RealtimeMarketQuotes ... no_verified_batch`），DataMode 一直 Unsafe，
  L5 以 `data_quality` 拒 `PushKind=AuctionVolume`（今日 8 次 `L5 deny`）。
  09:34:11 Sina 恢复完整批次（source_at 09:34:09），09:34:55 DataMode→`Full`，
  但兜底窗口 09:30 已关。今日 op61 Final 67 行全部带 `auction_volume_ratio`
  （0.63 等），量比不是缺项。待决策：只对该 PushKind 放宽 data_quality /
  兜底窗口延到 09:40 / 维持现状。
- **OrderBook 09:25 连续第二天失败**：`provider=Some(Tencent)`、`gRPC OrderBooks
  查询失败: 服务端内部错误`，本地侧调用与审计正常，属对端。
- **R-07 明日观察池 11-16 未推的根因**（11-14 是周六，不构成漏推；早前把
  11-14 当交易日是错的）：21:00 门开当日收盘估值未生成
  （11-13 23:06、11-16 23:55 才齐），空候选被旧逻辑判成
  `complete_source_no_data` 终态。已改（`38676a2ac`）：`items` 空且 `closes`
  空且为当日 → 返回 `expected_wait`，20 分钟一次重试、上限 23:59；
  收盘估值有货但仍无候选才保持 no_data。待今晚 21:00 验证。
- **7.4 多周期：providers 合同限制（实测）**：ExternalV1 `MinuteData` 带 `date`
  一律 `Unimplemented: Sina current-minute derivation has no verified historical
  date selector`；不带 `date` 返回当日 1min、`complete=true`（600703，
  sourceAt 2026-11-17T09:55）。`multi_timeframe` 按 5 个历史交易日逐日取数，
  在该 provider 上不可能成立 —— **根因是我们把 provider 钉在 Sina**。
  Windows 2026-11-17 回复（`grpc_handoffs/2026-11-17-minute-data-historical-date-response.md`）：
  Sina 对任何 date 返回 UNIMPLEMENTED；Tencent 支持但只保留最近 5 个交易日；
  Tdx 支持且回溯 ≥5 个月。Mac 侧复测确认：`date=2026-11-13`/`2026-10-16`
  + `preferred_provider=Tdx` 均 240 条、`complete=true`、`sourceAt` 当日 15:00；
  Tencent 对 2026-10-16 报 `FailedPrecondition: minute history omitted requested date`。
  修复：`external_v1.rs` 的 MinuteData 带 date 时改钉 Tdx（不带 date 仍用 Sina
  当日分钟）。非交易日按 Windows 口径预期 `FAILED_PRECONDITION`，客户端只用
  交易日历里的日期，不会命中。
  部署：源码 `60cbf9821`；`monitor` 55,771,896 bytes（与上一版同尺寸，sha256
  `18b1caa2…` ≠ 备份 `ccf2a29d…`）；pid 95903（12:11:55）；回滚
  `monitor.bak-20261117-1200`；12:14:09 `startup_health_check status=ok`。
  单测 `minute_data_uses_sina_schema_and_optional_date` 1/1。
  验收点：14:00 / 明早 10:30 两槽应出现 Tdx 历史分钟、并真正投递多周期正文。
- **B1 权益新闻**：交易时段候选 `scope=EquityAndPublic batches=4 total=109
  equity=48 global=61`（解耦生效）；仍有 10/11 条 `candidate failed` 为
  `daily bars are stale: latest 2026-08-17 vs expected 2026-11-16`；
  `news_ai_assessment` 今日 0 行，`completed ... deferred_delivery=4~7`，
  评分在跑但不落库/不投递，是下一层问题。

**2026-11-16 17:36 / 18:12 已部署（明日计划改独立调度）**：

- 现象（实据）：`data/buy_zone_pushed/` 只有 5 个日期——11-09 18:50、11-10 16:06、
  11-11 16:01、11-12 16:19、11-13 04:58，时间全部落在进程重启时刻；11-16（周一）
  完全缺失（11-14 是周六，本来就不该有）。今日 8MB 日志（15:00–17:31 区间）里 `[可买价]` 出现 **0** 次，
  同段 `[排雷]`、`[日线均线]`、`[观察池存档]` 也是 **0** 次。
- 原实现：写在 `market_loop` 内层循环的盘后段（`main.rs:13411` 起，marker
  `data/buy_zone_pushed/<date>`），只有循环执行到该处才会评估 16:00 条件；
  15:15 重启后进程一直在收盘流程里跑，条件等不到。整条盘后分支为什么没被走到
  **未定位**，列为排查项。
- 改法：新增 `post_close_plan_scheduler()`（`main.rs:16099`），与财务预取并列
  `tokio::spawn`，60 秒 tick；交易日 ≥16:00 且 marker 不存在时渲染 → 归档
  `data/buy_zone_archive/<date>.txt` → `push_wechat` → 成功后写 marker。
  原块保留：marker 命中即跳过，不会双推。
- 部署：源码 `8b237a4a5`；release `monitor` 55,693,712 bytes；pid 41430（17:36:16）；
  回滚 `monitor.bak-20261116-1730`（55,675,616，15:15 版本）。
- 实据：17:39:08 `[可买价] 明日计划调度启动`；17:40:28 生成 3516 字；17:40:29 已推送；
  marker 与归档均落 `2026-11-16`。正文含“参考区间”11 处、“未核验成交”9 处、
  “非下单指令”1 处，持仓段只给加仓参考/止损，观察池 23 只。
- 同批 `59e76783b`：`position_sizing` 理由串“买点与放弃价脱节”→“参考区间与放弃价脱节”
  （`monitor::position_sizing` 4/4）。18:12 部署，`monitor` 55,693,712 bytes，
  pid 46718；18:14:55 调度启动且**未重推**（marker 命中），幂等在真实进程里验证。
  今日已推送的旧正文仍含旧措辞，6.10 审计对今日样本仍判 FAIL，下一次渲染起干净。
- 6.6 财务预取当日实测（15:19 启动的调度）：16:49 起多批
  `[财务预取] date=2026-11-16 codes=10 ok`；`data/fundamentals/2026-11-16/` 80 个 JSON。
  16:49 时活跃票 80 只（缺失 0、多余 0），17:36 前后观察池重建后活跃票升到 88 只，
  新增 8 只留待下一交易日 16:30 补抓。
- 未验证：11-17 16:00 在**无重启**情况下自然触发（今日是“已过点立即补”，代码同段
  但时间条件不同）；盘后分支其余块（排雷/观察池存档/日线均线）是否同样缺失待查。

**2026-11-16 成交台账补录（10-08~11-13）**：

- 用户导出 41 笔成交明细（2026-10-08~11-13），`scripts/import_broker_fills.py` 去重后
  新增 13 笔、跳过 28 笔（含 11-09~11-13 已入库的 15 笔），`source=manual_broker`。
- 对账口径：`trades`（`source in ('manual','manual_broker')`）按 code 净额 vs
  最新快照数量。仍不一致的只有历史建仓：600396 -2000、002131 -1000、002421 -1000、
  600667 -600、600703 -500（快照多出），以及 600584/603031/603052 各 +1000
  （2026-07-13 买入、卖出不在导出区间）。说明导出起点 10-08 仍晚于建仓日，
  需要账户开户以来的完整成交区间才能闭合，不能用快照倒推。

## 2026-11-17 下午：全项目审计抽出的真因与回收（14:00 槽）

**7.4 分钟线 14:00 槽 10/10 失败的真因（已修，`171306d22`）**

- 11-17 13:08 版二进制仍在每次请求时打印
  `[DEBUG query_external_native] from_external_operation(MinuteData) 返回 None`，
  随后映射成 `external_query_rejected provider=None retryable=false`。
  请求根本没发出去——不是 Sina/Tdx 选源问题，也不是日期格式问题。
- 根因：`src/grpc_client/external_query_transport.rs` 的
  `ExternalQueryMethod::from_external_operation` 漏了 `Operation::MinuteData`。
  合同适配器（`instrument={code,exchange,asset_class}`）、Tdx 选源、
  `client.minute_data` 都已具备，只差路由表项；与此前 BoardMemberships/
  BoardConstituents/FinancialStatements 漏表是同一类事故。
- 修复：补枚举变体/serde 名/generated_method/path/分发臂；新增回归测试
  `minute_data_route_is_mapped_and_method_bound`（1/1 通过）。
- 真实验证（`src/bin/minute_data_probe.rs`，同生产路径
  `MarketCapabilitiesGateway::minute_data`）：
  `600703 2026-11-16 -> records=240 provider=Tdx batch=tdx:…:minute
  source_at=2026-11-16T15:00:00+08:00`。
- 部署：15:02 重启 pid 55882，`monitor` 55,408,056 bytes；
  15:03:59 数据库初始化完成，15:04:00 `startup_health_check status=ok`。
  下一交易日 10:30/14:00 两槽应以真实 240 条/日为准复核。

**内存“泄漏”结论纠正**

- 14:31–14:35 连采 6 次：RSS 1273–1329MB 波动，physical footprint 210–311MB，
  无单向增长；此前“10MB/min、14h 到 7.4GB”是启动/全量校验窗口或短窗噪声。
- 15:02 重启启动期实测：RSS 109MB → 946MB（3 分钟）→ 1185MB（5 分钟），
  120 秒完成 startup_health_check。仍按“启动期高、稳态有界”记录，不再当泄漏处理。

**当日实时数据线断点（对端，未修）**

- 13:10–14:38 monitor 侧 121 次
  `[盘中监控] 资金流 overlay 获取失败 … MoneyFlows 查询失败: 服务端内部错误`。
- 桥接日志同时出现 `[grpc][RealtimeQuotes] … no_verified_batch` 连续、
  `smart health check failed: [E2103] response length mismatch: security bar row 0 is truncated`、
  `MoneyFlows outcome=unsupported provider=Eastmoney`。属桥接侧，需对端处理。

**磁盘回收（已执行，约 26.5GB）**

- `data/private_evidence` 删 2026-07-18..09-24 共 19.75GB，保留 10-09..11-02 六个小目录。
- 删 `data/backups/20261027-pre-ticket-decision` 5.1GB；保留 11-02 pre-rebind 库作最近全量备份。
- `monitor.bak-*` 35 → 3（保留 11-17 11:30/12:00/13:10），释放约 1.7GB。
- 4.1GB stderr + 882MB 桥日志已轮转并在后台 gzip。

## 2026-11-17 收盘后自然触发实测（无重启到点）

**16:00 明日计划**：`16:00:04` 生成 1512 字、`16:00:05` 飞书回执
`receipt=validated`、marker `data/buy_zone_pushed/2026-11-17` 落盘、
archive 2967 bytes。调度本身已自然触发，不依赖重启。

当日正文暴露的问题（已修一条，其余待定）：

1. `📊 板块：读取失败（Unexpected null for non-null column）`：
   `board_rotation_signal` 20 行里 10 行 `rank_today IS NULL`，而
   `RotationRow.rank_today` 声明为非空 `BigInt`。已改 `Option<i64>` 并渲染
   `第—`（`2a0babe85`，16:50 部署 pid 72306；下一份计划复核）。
2. 现价/参考价用的是 11-16 收盘（11-17 日线尚未入库）：002131 显示
   4.00，今日实际 3.83；其余同理。计划在 16:00 生成，日线在更晚才更新。
3. 002131 `止损：跌破 4.07` 而现价 4.00，已跌破却仍写“跌破”。
4. 亏损票的 `移动止盈：跌破 {max(近5日低, 成本)} 提示` 会给出远高于现价的线
   （如 001216 26.12 vs 15.54），等于立即触发，语义失效。
5. `本周预算：已用 16575 / 预算 13233｜剩余 0`：预算按资产 30% 计，已用超预算。

**16:30 财务预取**：调度 30 min tick 以进程启动时刻为锚（15:04 → 16:34），
`16:34:02` 自然触发：活跃 67、缺缓存 67，`data/fundamentals/2026-11-17/`
写入 67 个 JSON（10×6+7），与活跃票一一对应；`fiscal_period` 仍为 null（6.6 已知缺口）。

**21:00 R-07**：待今晚验证（新 `expected_wait` 重试路径）。

## 2026-11-17 晚：明日计划正文 4 缺陷修复（源码，未部署）

上节缺陷 2–5 已修（缺陷 1 板块 NULL 已由 `2a0babe85` 修复）。改动仅
`src/monitor/buy_zone_dispatch.rs` 与 `src/monitor/weekly_budget.rs`：

1. **价格陈旧（缺陷 2）**：`BuyZone.as_of` 本就是真实日线日期，渲染器此前没用。
   现在持仓「现价」行内标注「（MM-DD 收盘）」（仅当日线日期 ≠ 计划日），
   并在标题下加计划级一行「⚠ 当日日线未入库，全文价位按 {date} 收盘计算」
   （全市场 `MAX(date)` 判定，覆盖新买入段）。不引入新数据源、不等日线、
   不用旧值冒充当日（BR-222，R-07 日线摘要同款口径）。模块头「16:00 数据齐了」
   的错误注释一并更正（当日日线实测 ~21:30 才入库）。
2. **止损措辞（缺陷 3）**：`stop_loss_line(close, abandon)`——现价 < 放弃价时
   写「止损：已跌破 {abandon}（现价 {close}，参考线已失效）」，否则原措辞不变。
3. **移动止盈语义（缺陷 4）**：`trailing_take_profit_line`——trail=max(近5日低,成本)
   **不低于现价**时写「移动止盈：不给（线 X 不低于现价 Y，无保盈意义）」；
   线在现价下方时原措辞不变。亏损票（trail≥成本>现价）自然落入「不给」。
4. **预算超支显示（缺陷 5）**：`summary_line` 超支时写「超支 {used-budget}」，
   不再写「剩余 0」掩盖。**算术本身没错**：11-17 是周二，week_start=周一 11-16，
   台账买入 4375（600703 周一）+6000（600667）+6200（001216）=16575，
   预算 44110.5×30%=13233，真实超支 3342。口径 C（快照差分/台账取 max）不变。
   **待拍板**：今日 600667/001216 两笔是卖旧买新的等量轮动（净新增≈0，
   快照差分 A=0），台账 B 计全额买入——轮动是否按净额计是口径决策，未擅自改。

验证（TDD，先 RED 后 GREEN）：
- 新增 4 测试均先对旧行为失败（止损/移动止盈/日期后缀/超支显示），修复后
  `cargo test --lib monitor::buy_zone_dispatch` 6/6、`monitor::weekly_budget` 3/3。
- `cargo run --bin monitor -- --test --push-dry-run` **EXIT=0**
  （families=59 failed=0 external_process_attempted=0）。
- 生产库只读副本（`.backup`）实跑 `tomorrow_plan --date 2026-11-17` 核对正文，
  四处全部生效：标题下「⚠ 当日日线未入库，全文价位按 2026-11-16 收盘计算」；
  002131「现价 4.00（11-16 收盘）」「止损：已跌破 4.07（现价 4.00，参考线已失效）」；
  001216「移动止盈：不给（线 26.12 不低于现价 15.54，无保盈意义）」（6 只持仓全为亏损票，
  移动止盈全部落入「不给」）；「💰 本周预算：已用 16575 / 预算 13233（台账）｜超支 3342」。
  CLI 启动期一条 `descriptor_attestation_ambiguous` ERROR 为 9/1 起既有噪音，非本次引入。

**未部署**：按 AGENTS.md 日常源码编辑不触发部署；上线需随下一批部署走
src 改动激活纪律（重发 activation）。验收点：下一份 16:00 明日计划正文。

## 2026-11-18 早盘：P-02 09:25 仍零投递的真因（09:20 兜底占冷却）

**现象**：09:20:24 投递一条 `竞价热点量能 Top10（09:20:23）`（量比—、按高开%排序）；
09:22–09:24 四次 `RejectedDurable`；09:24:31 之后无任何 AuctionVolume 尝试。
09:25–09:30 无投递，按现判据不合格。

**实证根因**：
- `cooldown_heads` 中 `AuctionVolume/Global` 的 `blocked_until = 2026-11-18T01:30:35Z`
  （= 09:30:35 CST），即 09:20 那条投递按 `cooldown_secs()=600`（notify.rs:445）
  占住了全局冷却；09:25 的正常 P-02 被冷却拒绝。
- 而 `auction_vol_pushed_date` 在 09:20 成功时已置位，09:25–09:30 的 Final 兜底
  整段被跳过（main.rs:12237 条件 `auction_vol_pushed_date != Some(today)`）。
- 09:20 之所以走降级：`AuctionStage::Live` 阶段量比本就没有（09:25 Final 才是唯一可靠来源），
  11-16 新增的 `prepare_auction_volume_snapshot_with_gap_fallback` 在 Live 也生效，
  用高开%兜底推了一条。

**修复（`6c2ab9970`）**：给 gap fallback 增加 `allow_gap_fallback` 开关；
op61 生产入口只在 `AuctionStage::Final` 允许兜底，Live 阶段量比缺失保持拒绝。
新增回归 `p02_live_stage_keeps_gap_rejection_for_final_retry`；`p02_` 18/18 通过。

**R-13 根因**：6 只观察池票全部
`qualified trading facts unavailable reason_code=trading_fact_contract_not_delivered`。
`QualifiedTradingFactsGateway::acquire` 只查进程内 `trading_facts_authority` 注册表，
生产环境该表为空，直接返回 `ContractNotDelivered`——权威事实源未交付，
不是本地可修项（handoff 2026-09-27/2026-10-17 已列）。

**OrderBook**：09:25 第三次连续失败，`provider=Tencent`、`服务端内部错误`；
桥侧日志同时有 `OPERATION_ORDER_BOOKS` 失败，属对端。

## 2026-11-18 下午：BR-134 缺项定位与卖出侧修复

**缺项不是 today_pnl 计算，而是 execution quote 的价带依赖**：

- `broker::PublicQuoteProvider` 每只票都要 `qualified_price_band_for_code` →
  `QualifiedTradingFactsGateway::acquire` → 进程内 authority 注册表为空 →
  `trading_fact_contract_not_delivered`，报价直接失败。
- `paper_ledger_runtime::account_metrics()` 因此返回 Err，banner
  `account_metrics_complete=false`，`paper_risk_context_from_banner` 恒 Err，
  `paper_scans.scan(Intraday, risk_context)` 永远拿不到上下文 → 卖出扫描停摆。
  （`paper_sell` 的规则只用价格，risk_context 仅作准入。）
- 另一层：`account_metrics` 逐票取报价，6 只持仓到第 4 只已 `age_ms≈5.9s`，
  超过 BR-218 的 5s 门——即使价带可用，指标也会因报价过期而不完整。

**修复（`8377425ad` + `38f894eff`）**：

1. 本地桥 op 67 的 provider-observed 观察价带（`listing_state=listed` +
   `limit_up/down` + 证据批次）作为 authority 未交付时的执行价带兜底；
   authority 一旦可用仍优先。解析走 `provider_observed_trading_facts::parse_fact`，
   不塞进权威模型。
2. 批量取价带 + 批量取报价：一次 op67（≤50 只，300s 缓存）+ 一次
   `realtime_quote_coverage`，同一批 source_at，避免逐票超时。
3. 探针 `paper_account_probe` / `qualified_facts_probe` / `quote_age_probe` 留存。

**实测（14:52，盘中）**：

```
epoch=paper-epoch-20261102-154611-687e69a6 version=25
cash=2007.82 market=31717.00 equity=33724.82
valuation_source=实时行情估值 pnl_period=Some(PreviousClose{2026-11-17})
today_pnl_pct=Some(0.2914) consecutive_stop_loss_n=Some(0) total_pos_cheng=Some(9)
metrics_complete=true
```

15:06 部署 pid 45638，15:08:45 `startup_health_check status=ok`。
收盘后（15:00 后）`intraday_session_open_at=false`，指标回到冻结估值口径，
仍会打「BR-134 complete account metrics are unavailable」——这是既有收盘行为，
21:35 收盘估值结算后次日盘中恢复完整；真正的盘中验收点在明日 09:30–15:00：
预期不再出现该 warn，且深度浮亏持仓进入卖出评估。

## 2026-11-18 傍晚：盘后卖出评估的窗口死锁修复

**死锁两层，第二层是上游 agent 方案没覆盖的**：

1. 窗口早于前提：原 `post-close scan` 挂在 `15:30` 单分钟，而当日收盘 Mark 要等
   日线落库（实际常在 21:30 之后，17:25 仍是 `paper close 001216 lacks exact
   price_date=2026-11-18`）。15:30 时 BR-134 指标必然不完整 → `risk_context=None`
   → 扫描永远拿不到运行资格。
2. 执行价没有盘后口径：即使窗口挪到 15:35，`ProductionPaperSellReadIo` 仍走
   `broker::execution_quote` 的 5s 实时新鲜度门；收盘后只有 15:00 的旧报价，
   扫描会以 `stale` 失败。**只挪窗口不修这一层，仍然零卖出。**

**修复（`4850ca4b9`）**：

- 新 `ClosePaperSellReadIo`：成交价取当日收盘 Mark（要求 `price_date == today`），
  价带仍校验（authority 优先、op67 观察价带兜底）；`observed_at` 归一到当日 15:00。
  仅 `PaperScanPhase::PostClose` 使用；盘中仍走 5s 实时门。
- `main.rs`：15:30 块只留 `evening_review`；盘后卖出改为 15:35 起轮询，
  条件 = 交易日 + 绑定存在 + 未暂停 + BR-134 上下文就绪 + 收盘 Mark 就绪；
  扫描成功（含零触发）才记当日完成，未就绪只 debug，不刷 warn。
- 回归测试 `post_close_scan_waits_for_closing_marks_not_1530_window`：
  断言 15:30 块内不再出现 `PostClose`，且新调度标记存在。

**状态**：17:56 部署 pid 69298，17:58:07 startup ok；日线未落库前收盘 Mark 仍在重试，
新扫描按设计静默等待。今晚 Mark 写入后会以收盘价评估六只深度浮亏持仓。

## 2026-11-19 早盘：卖出侧首次真实成交 + 买入生产者实测存在

**修复链闭环（`d492dd90a`，09:33 部署 pid 67927 / 55,923,968）**：

- 09:31–09:33 旧二进制仍在 `paper evidence unavailable: … trading_fact_contract_not_delivered`
  （执行前独立价权 `ExecutionPriceQualification::acquire` 仍只查 authority）。
- 补 op67 观察价带兜底后，09:38–09:43 六只持仓全部按 ATR 动态止损虚拟卖出
  （BR-234，account_mode=Frozen、data_mode=Degraded/Full 均放行）：
  001216 100@14.98、002131 1000@3.77、002421 2000@2.78、600396 1000@9.04、
  600703 500@8.80、600667 600@12.26；`paper_trades` ids 2593–2597/2605 全 Filled，
  `paper_sell_v1` 飞书推送 6 条 Pushed（stdout audit）。
  这是 2026-09-24 之后第一批真实虚拟卖出。

**同时推翻「买入侧无生产者」**：

- 09:42–09:43 `intraday_monitor` 从 `pushed_stocks` 消费 VolumeSurge 候选，
  写 V2 账本 `pushed-stock-buy-v1` Executed（`paper_trades` 2598–2604）：
  603220/002955/603887/000815/603985/002197 各 100 股，000889 NotFilled。
  该路径此前被同一个执行价权缺口挡住，op67 兜底后恢复；早前“无生产者”的结论
  只对 legacy `paper_engine` 成立，V2 侧生产者一直在，只是从未获准成交。
- 缺口：买入成交没有对应推送（`PushKind` 无 PaperBuy，只有 PaperSell counted），
  用户只能从账本/候选看到。是否加「虚拟买入」批量提醒需拍板（6 笔逐条太吵）。

**仍失败**：09:25 OrderBook `provider=Tencent 服务端内部错误`（连续第 4 个交易日）。
B1 复核（11-19 09:00–09:43）：`news_items` 今日 312 条全部有 code；09:32 起
`[NewsAI][BR-172] candidates scope=EquityAndPublic equity=16→26→32→44`，权益候选
确实出现。真正的堵点是评估结果不落库：`news_ai_assessment`/`delivery_event` 最新
仍是 2026-10-14，所有候选都走 `assessment retained for governed delivery recovery`
（existing=false/true 交替），即“算完只挂恢复队列”。这是 BR-172 governed delivery
的合同行为，不是候选缺失；要恢复落库需单独处理 recovery 队列，不在本批改动。

## 2026-11-19 午间：7.4 结构性恒死修复 + evening_review 后置 + 买入逐笔提醒

**7.4 恒死（审查发现，实跑复核）**：`assess_entry` 要求 ≥30 根 60min bar，而
`MINUTE_HISTORY_TRADING_DAYS=5` 只有 20~24 根 → `present=false` 恒成立，10:30/14:00
两槽永不产出。5 天限制原本是 Sina/Tencent 保留期降级；11-17 改走 TDX 历史后前提消失。
- `c5ad757f1`：恢复 8 天（32 根 + 当日已完成 ≥1），加算术回归测试
  `minute_history_days_cover_the_60min_entry_minimum`。
- 只读探针 `src/bin/multi_timeframe_probe.rs` 实测 600703（12:14）：
  `present=true hit=0/5 ready=false risks=[60min MACD 未金叉, 15min RSI6=56.3…]`，
  同代码在 5 天下必然 `present=false`。
- `dcf4a7d0c`：槽位只推 `hit_count>0`，零命中只记数（`零命中=N`），避免每日 10 条
  “命中0/5”刷屏。

**evening_review 同类死窗（审查🟡，已修）**：R5 整盘扫原挂 15:30 单分钟，
BR-134 上下文要等收盘 Mark（实际 21:30 后），每日 15:30:16 报错。
改为 ≥15:35 轮询 + 依赖 `EVENING_LAST_RUN` 当日防重入；未就绪只 debug。
（`c5ad757f1`）

**买入逐笔提醒（用户决策：逐个提醒）**：`1cd4512f2` 成交即入队、主循环逐笔走
counted 通道（`PushKind::PaperTrade`/T-10 token，5 min/票，幂等键
`paper-buy:{date}:{code}`），文案 `[虚拟盘买入] …`。未新造 PushKind，避免动
BR-196 钉死的 61 描述符/59 活跃清单。

**部署**：11:30:51 pid 88784（买入提醒）；12:31 生产覆盖 pid 779（7.4 + evening_review，
55,567,576），12:33:37 startup ok；14:00 槽为 8 天口径首次真实运行。

> 2026-11-19 外部审查（3 红 / 若干黄）的逐条落账、修复与待拍板项，见
> `docs/audit-2026-11-19-external-review.md`。本文件只保留实施流水，不重复结论。

## 2026-11-19 傍晚：6.9 连续验收入口与 B1 诊断

- `scripts/ticket_audit_all.py` 新增 `--with-acceptance`：同一 root/date 串跑
  6.9 证据审计 + 6.10 文案审计 + ticket 验收，任一 FAIL 即整体 FAIL。
- 新增 `scripts/ticket_acceptance_streak.py`：按 `stock_daily` 最近 N 个交易日
  逐日跑验收，台账写 `<root>/data/ticket_acceptance_streak.json`；连续 3 日全 PASS
  才退出 0。今日实跑：11-18/17/16 均 FAIL（B1、OrderBook 等），记录已落盘，
  等修复后重跑。
- B1（news_ai_assessment 自 10-14 零新增）加诊断 `4f1b375d1`：写入成功打
  `assessment inserted id=…`，命中已有 assessment_id 打
  `assessment deduped existing id=… (identity collision)`；16:29 部署 pid 47641
  （startup degraded 仅因盘后 FullMarketRankings 不可用），待下一批候选给出判定。

## 2026-11-19 傍晚：6.10 四模板禁词断言 + 两项销账

- 6.10：`push_templates` 四个模板用例（P01 临时参考 / R-07 日线指标行 /
  T-03 持仓建议 / 竞价量能观察池行）统一加
  `assert_no_actionable_reference_wording`：先剔除 `非自动买入/不是买入信号/
  不建议买入/非下单指令/未核验成交` 等否定形，再拒绝 `建议买入/立即买入/可买/
  买入信号/自动买入`。四例全部通过。
- 销账：未成交提案次日失效有实据——`ticket_event` 近 7 日 `entry_expired` 17 条
  （含 11-19）；定向监控“涨停强度确认/不可成交”旧文案在 `main.rs`/`push_templates.rs`
  已无匹配（grep 0），不再列为欠账。

## 2026-11-19 晚：买入策略只读台账

VolumeSurge/Momentum 买入此前“在跑但无度量”。新增
`scripts/paper_buy_strategy_audit.py`（`ee993552b`）：从 `paper_trades`
（Filled 买入、virtual_reason ∈ VolumeSurge/Momentum）按成交日收盘计算
T+1/T+3/T+5 前向收益与胜率，输出标注零成本毛值；只读，不改交易行为。
11-19 的 6 笔买入因为 11-19 日线未入库、尚无前向收盘，台账显示 0 笔；
11-20 收盘后开始积累，样本 <30 不判结论（与批 9 口径一致）。

## 2026-11-19 晚：量价背离只读标记

`ticket_card::compute_volume_price` 增加背离标签：非涨停、收盘价创 20 日新高、
且近 3 日均量低于此前 10 日均量 80% 时，输出「量价背离（新高缩量）」并替换
基础「量价正常/缩量上涨」标签。只做展示，不参与触发、不进证据包；
`monitor::ticket_card` 5/5（含新增 `volume_price_flags_new_high_on_shrinking_volume`）。

## 2026-11-19 深夜：R-13 价带兜底

R-13（T+1 昨日关注回填）此前逐票 `qualified trading facts unavailable:
trading_fact_contract_not_delivered` 全跳过。改为：仅当该 reason_code 时退回
`broker::observed_qualified_band`（本地桥 op67 观察价带，逐票校验、不伪造
生命周期事实），authority 可用仍优先。`review::watchlist_tracking` 15/15。

## 2026-11-20 早盘：B1 恢复写入 + 验收只剩 OrderBook

- 09:37:24 `[NewsAI][BR-172] assessment inserted id=9aa8f3ea…`，
  `news_ai_assessment` 新增 id=1468（target_code=603030，batch=telegraph），
  自 2026-10-14 以来第一行；`news_ai_assessment_chain` 同步。
- 同期 `news_ai_global_critical_v1` 已 59,534 行（purpose=global_critical_v2），
  说明一般新闻走 global-critical 链，只有被指定目标的新闻进 assessment 表；
  “B1 零落库”不再成立，后续判定看 target_code 行数（今日 1 条）。
  10-14~11-20 之间的空档成因未定（恢复队列 visited=0 后才开始新评估，需再观察）。
- 今日验收：仅 `09:25 OrderBook 五档` FAIL（腾讯 internal，第 5 个交易日），
  其余 PASS/PENDING（B1 在 15:00 前按 PENDING 处理，已有 1 行）。
- P-02：09:26:17 Final 兜底 `Delivered`（live 仍全缺量比）。

## 2026-11-20 用户拍板（按助手建议）

1. 统计口径走 A：入场优先当日虚拟盘已成交买入加权价（`paper_trades` 真实触发价），
   无成交退回推送日收盘并在 note 标 `entry=close_basis`；change_t1/t3/t5、MFE/MAE
   统一扣往返成本 0.11%（佣金万三双边 + 卖出印花税万五，不含最低 5 元，不含滑点）。
2. 买入策略预注册等批 9 结论（11-23）后再起算，避免污染实验。
3. activation 11-23 样本外结论后再重发。
4. 6.5 全市场分页 Gate A 不纳入本方案，维持挂起。
其余 8 项（量比 A 门、MACD 参数、技术退出硬规则、OrderBook 口径、T0Advice、
ST 5%、周预算净额、雷标降权）维持现状，只记录，11-23 后一起看。

## 2026-11-20 下午：6.6/B2/6.9 按拍板落地

- 6.6 选 A：新增 `docs/handoff/external-v1-financial-second-source-2026-11-20.md`
  （第二 provider 字段、fiscal_period 派生、验收）；本地对账器
  `scripts/financial_second_source_reconcile.py`，自检通过，输出 MATCH/DIVERGENT/
  PERIOD_MISMATCH/MISSING_*，退出码 1 表示非 MATCH。
- B2 走桥：`stock-analysis-bridge` 的 `BoardConstituents` 对 `BK` 板块增加
  push2 本地取数兜底（provider=Eastmoney，source=eastmoney-push2-members），
  失败才回退 TDX；修复观察池“东财板块成分 0 个板块”。
- 6.9 选 A：`ticket_acceptance_streak.py` 将外部 provider 失败单列 `EXTERNAL`，
  不打断连续验收；`ticket_acceptance_check.py` 将 7.4 零信号视为正常完成。
  11-20 记录：`EXTERNAL (pass=12 fail=1 external=1 pending=7) RESULT PASS`。

### 6.9 每日自动验收（待用户加载）

已写 LaunchAgent `~/Library/LaunchAgents/com.stockanalysis.ticket-acceptance.plist`
（每日 21:40 跑最近 3 个交易日）。当前会话被网关限制，不能执行 launchctl
bootstrap；需在普通终端加载该 plist。

日志：`<运行根>/logs/ticket-acceptance.{stdout,stderr}.log`。

## 2026-11-20 14:00：7.4 首次产出并投递

`[多周期] slot=14:00 评估完成 evaluated=9 failed=1 零命中=3 有信号=6`，
随后 `已投递 6 条信号`；正文在
`data/push_log/2026-11-20/140329_*.md`，含 15min RSI / 60min MACD 与
“未共振/只读”说明。`MINUTE_HISTORY_TRADING_DAYS=8` 在生产二进制生效，
外部审查“7.4 数学上恒死”正式闭环；1 只 600703 因
`acquisition_audit_unavailable`（Tdx 日线审计）失败，属单票降级。

## 2026-11-20 16:19 部署（B2 路由修复 + 证据包替换）

- `monitor` 55,856,968 / pid 62924 / 16:19:25 startup；备份
  `monitor.bak-20261120-1616`；字节校验 `本地桥 BK 成分失败`、
  `ticket event replace failed`、`net_of_cost` 各 1。
- B2 根因：`grpc_source.rs` 对 BK 码硬编码走 ExternalV1，绕开本地桥。
  已改为本地桥优先、ExternalV1 回退（`50cbd6e02`）。桥侧 grpcurl
  `BK1588` 已返回 `ADMITTED/provider=Eastmoney/complete=true`；
  主仓端到端要等下一交易日 15:40 观察池（今日 marker 已写，不重跑）。
- 证据包事件改为按 occurrence 替换（`5697ec390`），今日 6.9 审计 PASS。

## 2026-11-20 收盘后：逐项校对用户 7 项清单

1. 6.10 逐模板矩阵：现有 `ticket_push_wording_audit.py` 只校验实际出现的模板；
   P01/竞价量能/持仓已有参考语义，R-07 当日无推送样本。四态断言仍需按模板补齐。
2. 6.6：第二来源交接文档已出，provider 默认按 Eastmoney；等对端。
3. 6.9：`ticket_audit_all.py` 已合并决策/WP6/文案/验收；连续 3 日验收是时间门。
4. 未成交提案：现有实现为情绪型次一交易日、趋势型 3 个交易日到期
   （`ticket_entry_trigger.rs`），不是所有类型一律次日；与清单描述不同，需确认。
5. 定向监控涨停文案：已实现（`watch_pool_monitor.rs` `limit_up` 分支），
   涨停时输出“涨停强度确认，当前不可成交”，测试 7/7。
6. 量价背离：已实现口径为“收盘创 20 日新高 + 近 3 日均量 < 前 10 日均量 80%”，
   只读标签；若你要别的“前高”口径需重定义。
7. 盘后分支：今日实测 15:58 `[排雷] scanned=101 hits=48 written=38`、
   15:58 `[日线均线] targets=101 fetched=101 persisted_bars=3030`、
   16:21 再次补跑；并非没走到。明日计划仍走独立调度。

### 2026-11-20 用户确认

- 未成交提案：保持“情绪型次一交易日、趋势型 3 个交易日”到期，不改成一律次日。
- 量价背离：保持现口径（收盘创 20 日新高 + 近 3 日均量 < 前 10 日均量 80%）。
- 6.6 第二来源：默认 Eastmoney，按已出交接文档执行。

### 2026-11-20 17:49 部署（定向涨停文案）

- `monitor` 55,795,232 / pid 76322 / 17:49:44 startup；备份
  `monitor.bak-20261120-1747`；`涨停强度确认，当前不可成交`、`本地桥 BK 成分失败`
  各 1 次命中。
- 定向监控 `limit_up` 分支上线：10/20/30cm 涨停阈值命中时只推“强度确认、
  当前不可成交”，不再写成买入机会；单测 7/7。

### 2026-11-20 6.10 四态断言补齐

- `ticket_push_wording_audit.py` 同时审计 `.md` 与 durable JSON 的
  `rendered_content`，不再漏 counted 推送。
- P01（有计划行时区间/突破/放弃）、持仓（成本参考价位+止损线，或触发+距止损）、
  竞价量能（有观察池条目时触发/放弃）、R-07（参考区间/触发/止损/未核验成交）
  四态断言已加；11-20 共 161 条正文、`--expect reference` 0 失败。
  R-07 的实际样本要等 21:00 晚间推送再核。
- 判定顺序修正：`竞价热点量能` 先于 `09:25 竞价`；持仓用 `🎯 持仓建议`/
  `🚨 持仓风险` 兜底，避免把行情探针失败文案误判成持仓模板。

### 2026-11-20 6.6 本地第二源（Eastmoney）落地

- `financial_second_source_reconcile.py` 新增 `--fetch-eastmoney` 与
  `--apply-fiscal-period`：直接拉东财 `RPT_LICO_FN_CPD`（营收/归母净利/报告期），
  与 Sina 缓存逐票对账；只补 `fiscal_period`，不改主源数值。
- 11-19 缓存实测：86/86 `MATCH`（营收、归母净利、资产总计、所有者权益四项
  相对差 ≤1%），报告期一致；资产负债表走东财 `RPT_DMSK_FN_BALANCE` 补齐，
  不再缺项。
- `fiscal_period` 填充在缓存副本上验证：86 只 × 3 张表全部填 `Q3`，
  `fiscal_period_source=eastmoney`。
- ExternalV1 第二 provider 交接仍保留，但不再是 6.6 的唯一路径。

### 2026-11-20 R-13 19:00 空跑修复

19:02 R-13 首次尝试已用 op67 观察价带（6 票），但全部因
`latest bar 2026-11-19 != checked 2026-11-20` 跳过——当日日线 21:30 后才入库。
原实现会把“全跳过”按 NoData 收口，21:35 后不再重试。已改为：
`outcomes.is_empty() && !skipped.is_empty()` 且当前 <21:40 时返回
`ExpectedWait{retry_at:21:40}`，日线落库后再跑；21:40 后仍空才按无数据处理。

### 2026-11-20 19:18 R-13 等待逻辑部署

- 首次补丁只处理 `Ok` 分支，19:13 实际仍 `failed`；根因是
  `check_watchlist_today` 全跳过时返回 `Err`。已补 `Err` 分支
  （`50175a718`）。
- 部署：`monitor` 55,795,232 / pid 91930 / 19:18:21 startup；备份
  `monitor.bak-20261120-1916`。
- 实测日志：`[R-13] 当日日线未入库（R-13 all 6 watchlist entries skipped
  (data unavailable)）；等待 21:40 重试`，符合预期。

### 2026-11-20 6.6 生产缓存正式 apply

- `data/fundamentals/2026-11-20`：101 只，东财第二源 101/101 `MATCH`
  （四项指标全部 ≤1%），`fiscal_period` 已写入生产缓存（101/101 三张表齐全）。
- 第二源快照与对账报告：`~/.hermes/cache/scratch/em_second_20261120/`、
  `em_recon_20261120.json`；主源数值未改，只补报告期与来源标记。

### 2026-11-20 B2 端到端验证（探针）

`board_constituents_probe --board BK1588 --limit 5` 走主仓
`bridge_for("BoardConstituents")` → 本地桥，返回 `可用, 5 条`
（`600289/002929/000889/300310/603206`，kind=Concept，
batch=`0c69d654…`）。同路径即观察池 15:40 调用；因此 B2 不是“只能等明天”，
主仓路由已实证可用。明天观察池日志应出现 `东财板块成分 N>0`。

## 2026-11-22 上游归属更正（Windows 对端核查）

- `127.0.0.1:50052` 是 `client-bundle/connection.json` 的 ExternalV1 端点，
  `nc` 可连通但没有本机监听进程；本地桥是 `127.0.0.1:18082`（pid 52525）。
  50052 是 Parallels 端口转发，不是 LocalBridge。
- 对端 11-16～11-22 累计计数：order_books 1 次、t0_evidence 3 次（探针）、
  consensus 报障期 0 次。即 6 次 OrderBook 与 4,339 次 T0 失败**从未到达 50052**；
  主仓日志对应 `GrpcBridge`/`LocalBridgeV1`，归属应是本地桥/TDX/Tencent，
  此前把这三项归给 Windows 的判断撤回。
- Consensus：Mac 侧 `ConsensusDataGateway::fetch(code)` 是逐票调用，
  gRPC 9 已映射为 `invalid_request`（`retryable=false`），不存在“整批原子失败”
  的 Mac 调用形态；35,863 次是每轮 earnings/analyst 轮询对同一批无覆盖票的重复请求。
  待做：对 `no_current_reports`/`invalid_evidence` 加按票负缓存（建议 6h），
  并显式标记 `no_coverage`；批量拆分/部分成功合同变更不在本轮。

### 2026-11-22 Consensus 负缓存

- 主仓逐票调用；`no_current_reports`/`invalid_evidence` 已是
  `retryable=false`。新增 6h 按票负缓存：终态错误后 6 小时内不再打上游，
  日志 `consensus no_coverage cached 6h`；测试 2/2。
- 针对的是 35,863 次/日的重复轮询，不是单次重试风暴；批量拆分的合同变更不做。

### 2026-11-22 13:39 部署（Consensus 负缓存）

- `monitor` 55,858,936 / pid 76438 / 13:38:58 startup；备份
  `monitor.bak-20261122-1335`；`consensus no_coverage cached 6h`、
  `r13_daily_bars_not_ready`、`涨停强度确认，当前不可成交` 各 1 次命中。
- 周末非交易时段重启，无盘中影响；下周一 15:40 观察池日志可复核 B2。


### 2026-11-23 用户拍板 A：f62 允许当日

- `collect_money_flow_boards` 原要求 f62 正好上一交易日；11-23 起允许
  `trade_date == business_date`（观察池 15:40 在收盘后），仍拒绝更旧榜。
- 目的：解除 f62 缺 11-19 导致的 B2/mf `source unavailable`；不拿隔日榜冒充当日资金流。

### 2026-11-23 6.6 fiscal_period 进生产预取

- `ticket_fundamentals` 写缓存时按 `report_period` 派生
  `fiscal_period=Q1/H1/Q3/FY`，非标准日期保持 null；提交 `2fbf5c970`。
- release 6,410,272 字节，scratch 实测 600396：
  `Balance/Income/CashFlow` 均为 `Q3`（`2026-09-30`）；
  已替换运行根 `target/release/ticket_fundamentals`，今日 16:30 预取生效。

## 2026-11-24 09:02 生产恢复：monitor 卡死 21 小时

- 事实：pid 24550（11-23 11:14 启动）在 11-23 15:40 观察池前后卡死，
  持续 98.5% CPU 约 21 小时；11-24 09:00 检查发现主循环无 09:25 准备，
  `sample` 栈停在 `BoardDataGateway::memberships_blocking` →
  `SqliteConnection::transaction_sql`。
- 影响：11-23 15:40 观察池未落 marker，B2/mf 未验证；11-23 盘后与 11-24
  早盘任务未按时代谢。
- 处置：09:00 kickstart，pid 80099，09:02:55 startup 完成；09:25 前恢复。
- 未决：`memberships_blocking` 内 SQLite 事务为何不返回尚未定位；今日 15:40
  观察池有再次卡死风险。需要给 L2 概念索引/成员查询加硬超时或独立看门狗。

## 2026-11-25 09:06 6.9 连续验收改为 Hermes cron

- launchctl bootstrap 仍被网关禁止；改用 Hermes cron 任务 `6e788acb7863`，
  每交易日 21:40 跑 `ticket_acceptance_streak.py --days 3`。
- 包装器 `scripts/ticket_acceptance_streak_cron.sh`：PASS 静默，FAIL/EXTERNAL 输出。
- 今日实测最近 3 个交易日（11-20/23/24）`all_pass=true`，
  每日 pass=15、fail=0、pending=6；B2 仍 PENDING（观察池无成分记录）。

### 2026-11-25 09:10 6.6 预取与 paper 收盘口径修复

- 6.6 08:50 cron 昨日 `last_status=ok` 但没有生成 `data/fundamentals/2026-11-25`；
  手动跑同一脚本成功 179/179。已给预取脚本加输出校验：写文件数=0 或
  任一 chunk 失败即 exit 1，不再静默成功；仓库副本
  `scripts/ticket_fundamentals_prefetch.sh` 与 Hermes 副本同步。
- 09:08 手动补齐今日缓存 179 只，三张表 `fiscal_period=Q3` 179/179。
- `ticket_ops_check.py` 的 paper 收盘只统计 `qualified_daily_close_v1` marks；
  11-24 收盘事件 `paper-close-v1:...:2026-11-24` 存在但 marks=0（paper 已空仓），
  被误报 missing。已改为按 close 事件日期计数，0 marks 也算已收盘；
  11-24 复跑 `paper_close=ok`。

### 2026-11-25 09:26 P-02 兜底成功

- 09:20–09:25 HithinkFinance 竞价批次 55 行量比全缺，live 不发送；
- 09:25:27 进入 op61 Final 兜底（date=2026-11-25）；
- 09:26:25 `AuctionVolume Delivered bytes=1698`，
  `9:25 兜底推送成功 (stage=Final)`，入池 10 只。

### 2026-11-25 09:40 A-10 → R-13 断链根因

- `grpcurl ChainBatch date=2026-11-24` 返回：
  `题材链 Gateway 不可用: A-10-board-memberships data gateway failed
  reason_code=provider_transport provider=Some(Tdx) retryable=true: Server disconnected`。
- 即本地桥 TDX 板块成员连接断开，A-10 无法构建 batch；`catalyst_watchlist_daily`
  最新仍 11-19；11-24 R-13 因此拿 11-19 名单冒充“昨日关注”。
- 已加 R-13 新鲜度门：最新快照不是上一交易日就 no_data，
  记录 `R-13 stale watchlist snapshot ... (A-10 missing)`，不再错配行情；
  `review::watchlist_tracking` 15/15 通过。
- 待午休重启 `grpc_market_server` 重连 TDX，再验 ChainBatch 与今晚 A-10。

## 2026-11-25 审计后决策与虚拟全仓影子（D+C，记录-only）

本节是 2026-11-25 三视角审计复核后的拍板记录 + 3 天止血 + 虚拟全仓最终结论。
事实权威顺序：生产库/日志 > 源码 + git > 运行根 `.env`/plist > 架构蓝图 > 本方案 > 被审报告。

### 已拍板决策（D1–D12）

| 编号 | 决策 | 说明 |
|---|---|---|
| D1 | B | 策略降级为“推荐审计与复盘基础设施”；观察期不加真实仓；净期望表出来再评估。4 周仍负转 C 或只保留观察。 |
| D2 | a/b/c | 周预算 30%/板块 15% 二次确认不硬拦；组合回撤 8% 告警 + 手动确认，不自动熔断；持仓雷标强提醒 + 确认，不硬禁。 |
| D3 | B，仅虚拟 | 虚拟账本现金全仓：用全部可用现金买 1 只，最多 1 只并发；现有持仓按各自规则；真实账户不在输入里。纸账本 policy/数量改动要新 seed/rebind（B），未做。 |
| D4 | A | 成本统一现行口径：佣金 max(5, 0.03%) 双边 + 印花 0.05% 卖出 + 过户费 0.001%；旧千一保留为历史；输出 paper_100 / real_4_7k / real_all_in。 |
| D5 | A（2026-11-26 修正） | P01 分轨只保留标签层；分轨不解决筛选。P01 可执行入口改为 `auction_reference >10%`（触发价成交），不再给深回踩区；见文末 D13–D16。 |
| D6 | — | 新闻跨午夜改滚动 24h + stale 标注；更正稿只 critical 重推。 |
| D7 | 不限制 | 不设净期望自动暂停门；保留每周净期望告警 + 人工复审。 |
| D8 | 可以 | 三方对账前 2 周只告警 + 每日飞书摘要；差异 >5,000 元或现金/持仓不一致才暂停新买。 |
| D9 | — | 全局 Kill-Switch：一条开关停全部推荐/操作推送，保留数据/监控/审计/paper 账本，1 分钟生效。 |
| D10 | 8 项 | 报告纠错、watchdog/超时、ticket_event 唯一索引、price quarantine/provenance、recovery 预算隔离、产出断言、11-16 分段、parity check。 |
| D11 | 周六 | 2026-11-28 只做 schema/隔离切片，不做完整 M4。 |
| D12 | 按流程 | 部署按用户流程；schema 变更走周六窗口，代码修复盘后热部署。 |

### 虚拟全仓：Q1–Q6 与 D+C

- Q1 = A+B：评估全仓是否值得上真实资金 + 验证信号本身能否盈利；C（成本口径）是前置，不是目标。
- Q2 = A：接受首日 −10% 跌停；只保留 8% 组合告警，不额外加 −6% 持仓止损。paper 自身的卖出信号仍生效（603220 −8.76%、600371 +9.90%），全仓影子沿用。
- Q3 = A（top vol_ratio）先被采纳，随后被回放否定：见下一节。
- Q4 = A：清空/新 epoch，32,945.55 现金、0 持仓；现有 5 个 100 股 lot 留在原 paper 账本当基准，未动。
- D+C：停 B/真实资金；影子只做记录，三臂对照（first / top_vol / group_vol），至少 20 笔再评估；信号修好前不做全仓。

### 三臂回放（2026-11-01 起，5 笔，32,945.55）

| rank | equity | return | fills | skipped | fees |
|---|---:|---:|---:|---:|---:|
| first | 32,769.99 | −0.533% | 5 | 26 | 79.56 |
| top_vol | 30,496.21 | −7.435% | 5 | 26 | 74.34 |
| group_vol | 32,714.69 | −0.701% | 5 | 26 | 78.86 |

- first：603220 −8.76%、600371 +9.90%、603956 −0.66%。
- top_vol：11-19 选中 002197（vol_ratio 260.52、price_chg 6.71%，属 3~10% 负组）6.43→5.70，−11.35%；11-23 603948 +4.62%；11-25 603266 0.00%。
- group_vol：先过滤 price_chg_pct≤3.0；11-19 603985 −4.68%、11-23 603948 +4.62%、11-25 603266 0.00%。
- 批 9（132 可用/4 跳过）：D+1 ≤3% +0.34%、3~10% −1.45%、>10% −1.27%；D+3 −1.66/−4.97/−4.56%。只有 ≤3% 的 D+1 是正的且很弱；D+3 三组全负。
- 结论：三臂全负；top_vol 最差；group_vol 只缩小亏损，没有转正；002197 的 −11.35% 已超过 Q2 的 −10% 首日接受度。**不满足 B 的条件**。

### 3 天止血（11-25 盘后 → 11-27）

Day 0（11-25 盘后）
- 报告/SDD 纠错：13,846 积压→claim 日志 13,805 legacy + pending≈319（上界）；6 行除权→75 行 pct_chg<−30；21h→17h19m（11-23 15:40:04→11-24 08:59:28）；21 表→19；4.4 万→29,397.07；multi_agent/entity_linker 为活链；news_items 有 published_at+fetched_at；11-16 15:15 切换；P01 9d158717f/28922403f。
- watchdog/15:40 marker：`scripts/monitor_health_watch.sh` 已加 15:50–16:05 marker 缺失 capture+kickstart；11-25 15:45 marker 已写，15:55 cron 未 kickstart；15:55 报 CPU=113%（另开观察）。
- 成本/影子：`scripts/paper_all_in_shadow.py` 三臂 + `--all-ranks` + `--out`；自测通过；11-26 起每日记录。
- 备份/integrity：schema 前做 `integrity_check`（不用 quick_check）+ 备份。

Day 1（11-26）
- `memberships_blocking`：2–5s 超时 + `spawn_blocking`（`board_runtime.rs:346-369` → `grpc_source.rs:4514-4519` 同步 block_on）。
- 心跳 + 主循环 stall 告警；live/recovery 预算隔离（`news_ai_shadow.rs:368-375/430/505-509/672-681`）。
- 产出断言：`ticket_fundamentals_prefetch.sh` 式“0 文件/失败即 exit 1”；`watch_pool_perf`/`ticket_weekly_report` 加成本列。
- 11-16 15:15 切换分段重跑；`ticket_pre3_gain_audit` 分组净期望表。

Day 2（11-27）
- parity check：`stock_daily` 派生指标 vs 源；`paper` 100 股 vs real_cash_all_in 成本列。
- 验收：`ticket_acceptance_streak.py --days 3`（pass=15 fail=0 pending=6 基线）、`paper_all_in_shadow --all-ranks`、`integrity_check`、15:40/15:55 看护。
- 盘后热部署；不碰 schema。

周六 11-28（只做 schema/隔离切片）
- `price_bar_revision`/`price_bar_quarantine` 列；`ticket_event` 部分唯一索引 + `ON CONFLICT DO NOTHING`；`research_run`/`cost_model`；11-16 分段表。
- 备份 + `integrity_check`；迁移失败回滚；不做完整 M4/PIT。

### 2 周审计级（M1–M16，摘要）

- 价格：append-only `price_bar_revision` + 单一 projector + `corporate_action`；quarantine/provenance；raw vs adjusted 不自洽隔离。
- 单一 producer：`derived_metric` + `cost_model` + `policy_version`；每日 parity；禁止多写入口。
- 跨库：decision id + 幂等 finalizer + reconciliation；不用假原子事务；`reconciliation_run`。
- 进程：`memberships_blocking` 超时/`spawn_blocking`；心跳；live/recovery 隔离；有界队列。
- 新闻：gate 持久化；LLM 合同测试；cross-midnight 24h；correction critical only。
- 研究：`research_run` registry；PIT；pre3 重跑；不做 1,977 全量回测直到数据修复。
- 不做/未验证：完整 M4、P01 全量、1,977/0/3/12/12/98.5% CPU/consensus 8,566→32（仅报告/记忆，仓库无第二来源）、75 行归因、pending 319 精确值、`memberships_blocking` 根因、滑点 0.2–0.4%。

### 当前事实表（2026-11-25 16:00）

| 指标 | 值 | 权威/查询 |
|---|---|---|
| paper 现金 | 26,209.55 | `paper_ledger_head.projection_bytes` |
| paper 5 lots 市值 | ≈6,736 | 同上，marks 11-25 09:31 execution_quote |
| paper 权益 | 32,945.55 | 同上 |
| paper policy | 10%/15%/2% | `paper_ledger_account.manifest_bytes`；`paper_ledger_execution.rs:692-711` |
| 买入数量 | 100 股硬编码 | `intraday_monitor.rs:301/600/672/814` |
| 11-25 filled buys | 603956/605222/600722/603206/603266 | `paper_trades status='Filled'`；600814/603030 NotFilled |
| 批 9 | 132/4；D+1 +0.34/−1.45/−1.27；D+3 −1.66/−4.97/−4.56 | `scripts/ticket_pre3_gain_audit.py --since 2026-11-09` |
| 三臂影子 | first −0.533%、top_vol −7.435%、group_vol −0.701% | `scripts/paper_all_in_shadow.py --since 2026-11-01 --all-ranks` |
| monitor | pid 71175；15:40 marker 15:45；15:55 CPU 113%；15:58 CPU 0% | `ps`/`data/watch_pool/2026-11-25`/cron output |
| 实盘账户 | 29,397.07（11-23 快照，不在虚拟规则输入） | 用户实际账户；真实持仓另开任务 |
| 表数 | 19/19 | 主库/durable `sqlite_master` |
| stock_daily | 6.18M 行/5,229 只；最新 11-24；11-25 日线 21:30 后 | 主库 |
| 运行期 env | `TICKET_ENTRY_POLICY=new`；`.env` mtime 11-16 13:50 | 运行根 `.env`（不在 plist；3 个 provider key 值 [REDACTED]） |

### 下一步

1. 11-26 按 Day 1 做止血；11-28 周六 schema 切片。
2. 影子 11-26 起每日收盘后手动跑 `--all-ranks --out $ROOT/data/paper_all_in_shadow/$(date +%F).json`，至少 20 笔后看净期望/回撤。
3. 三条臂都负 → 不重启 B；回到信号/数据修复（3 天止血 + 2 周审计级）。
4. 15:55 CPU 113% 单独观察：确认是盘后批处理尖峰还是主循环异常；不影响本轮 paper 结论。

## 2026-11-26 R:R 回测与可行方案（D5 执行修正）

### 为什么要修正 D5

2026-11-25 的 D5 是“P01 分轨：只出题材强度报告（非入场），不给入场价”。
它只把“强度”和“入场”拆成两个标签，没有回答“选谁、什么价进、什么价止损、
什么价止盈、能不能成交”，因此不是筛选方案。2026-11-26 用生产库 478 条
`ticket_decision` 做了只读回测，改按“入场—止损—止盈—可成交性—成本”评估。

回测脚本（只读，不写库）：
- `scripts/ticket_rr_backtest.py`：3 种入场 × 固定 1.0/1.5/2.0R × 5 日持有；
- `scripts/ticket_rr_matrix.py`：source × entry_mode × pre3 分桶 × 5 种退出
  （target / d3 / d5 / trail5 / trail3）。

### 结果（原始口径，未修正；修正见下）

固定目标/纯持有（478 快照）：没有任何桶为正。auction_reference -0.77%、breakout -1.94%、
pullback -2.54%（k=1.0，成本 0.084%）。**2026-11-26 17:30 的 547 快照下 auction 已转
+0.78（n=19，1 个 target）**，但这是截断样本，不构成正期望证据；结论应写成“478 快照
下无正桶；547 快照的 auction 转正待完整窗口复核”。

trail 3%（高点回撤 3% 止盈，止损用 `abandon`，止损优先），n≥10 的正桶：

| source | mode | pre3 | fill | fill% | stop | avg_net | avg_win | avg_loss | MFE |
|---|---|---|---|---|---|---|---|---|---|
| news_catalyst | breakout | 3~10% | 17 | 63.0 | 0 | +3.42 | 7.19 | -5.35 | 7.54 |
| p01_preopen | auction_reference | >10% | 12 | 66.7 | 1 | +2.49 | 5.09 | -10.02 | 7.23 |
| board_rotation | breakout | >10% | 22 | 84.6 | 0 | +2.02 | 4.45 | -8.46 | 6.33 |
| board_rotation_pm | breakout | >10% | 22 | 91.7 | 0 | +1.59 | 4.14 | -6.69 | 5.79 |

同桶换退出（证明“退出决定正负”）：
- `board_rotation_pm >10%`：target +1.12 / d3 +1.13 / d5 +1.77 / trail5 -0.43 / trail3 +1.59；
- `news_catalyst 3~10%`：target -1.89 / trail3 +3.42。

负桶（全部暂停）：
- 所有 `<=3%`：board_rotation_pm -1.04、board_rotation -1.69、news_catalyst -3.69；
- `pullback` 整体：成交率 22.3%，21 笔中 13 笔止损，avg_net -2.54%。

### 决策（D13–D16，覆盖 D5 的执行部分）

- **D13 退出**：改为“高点回撤 3% 止盈”，止损用 `abandon`，止损优先；不再用固定 R 目标。
- **D14 选股**：只跑 4 个正桶（上表；2026-11-26 重放修正后 3 个，`board_rotation >10%` 出局，
  见下节）；`<=3%` 与 `pullback` 暂停成提案；不是永久硬门，20 笔样本后按证据放开。
- **D15 验证**：虚拟盘 4 桶 + trail3，至少 20 笔；不碰真实资金；同时记录最大回撤与单笔
  最大亏损（p01 的 avg_loss -10.02% 是重点）。
- **D16 schema（11-28 周六）**：`ticket_decision` 补 `target_price` / `trail_pct` /
  `exit_rule` / `expected_r`；历史 478 条只标记“未按新规则”，不回改。
- **D5 修正**：P01 分轨只保留标签层；P01 的可执行入口回到 `auction_reference >10%`
  （触发价成交），不再给深回踩区（601188 11-10 的 3.48/3.55 区 0 成交，4.19 触发后
  11-11 开盘 4.31 可成交）。

### 2026-11-26 重放修正（T+1 / 前日 peak / 跳空）

外部复核发现 `ticket_rr_matrix.py` 原 `simulate()` 有两处结构性乐观偏差：
从入场当日（days[0]）开始判止损、把当日 high 并入当日 trail 基准，违反 A 股 T+1。
用修正口径（入场日不退出、trail 用前一日 peak、跳空按开盘价成交）重放同一批
478 决策、同一成本：

| 桶 | 原文 avg_net | 修正后 | 入场日退出/成交 | 盈转亏 | 截断 |
|---|---|---|---|---|---|
| news_catalyst 3~10% | +3.42 | +0.98 | 10/17 | 5 | 17/17 |
| p01_preopen >10% | +2.49 | +2.08 | 7/12 | 2 | 4/12 |
| board_rotation >10% | +2.02 | **-1.04** | 11/22 | 7 | 6/22 |
| board_rotation_pm >10% | +1.59 | +0.97 | 13/22 | 8 | 7/22 |
| board_rotation_pm 3~10% | -0.38 | -2.09 | 11/26 | 5 | 10/26 |
| board_rotation_pm <=3% | -1.04 | -1.41 | 14/43 | 9 | 16/43 |
| board_rotation 3~10% | -1.62 | -2.47 | 16/45 | 8 | 6/45 |
| board_rotation <=3% | -1.69 | -2.54 | 7/19 | 3 | 3/19 |
| news_catalyst <=3% | -3.69 | -4.28 | 17/47 | 6 | 47/47 |

修正后仍为正的只剩 3 个，且全部被截断：

- `p01_preopen >10%` +2.08（4/12 截断）；
- `news_catalyst 3~10%` +0.98（17/17 全部截断，0 条完整 5 日窗口）；
- `board_rotation_pm >10%` +0.97（7/22 截断）；
- `board_rotation >10%` 修正后 **-1.04，出局**。

**D14 修正**：不直接进 4 桶影子。先跑 `p01_preopen >10%` 与
`board_rotation_pm >10%` 两个有部分完整窗口的桶；`news_catalyst 3~10%` 从
11-26 起只做观察，等 5 日窗口齐了再纳入；`board_rotation >10%` 暂停。
这 3 个桶仍无一个是“全窗口正期望”，当前证据只能支持“缩小到 2 个桶做冒烟”，
不能支持“已找到正期望策略”。

**D15 修正**：20 笔是冒烟不是验证。每桶约 5–10 笔、单笔 σ≈6–8% 时均值标准误
≈2–3%，分辨不了 +1~2% 的期望；改为 pooled + 分桶置信区间（bootstrap 或 t 区间），
并等 news 的完整 5 日窗口。

**D16 不受影响**：`target_price/trail_pct/exit_rule/expected_r` 四列照旧；
修正只影响退出计算与样本口径。

**执行第 1 步修正**：影子加 trail3 时，trail 用前一日 peak、跳空按开盘价、
卖出走 paper 的 T+1 门；不要移植旧 `simulate()`。`scripts/ticket_rr_matrix.py`
的 `simulate()` 已改为修正口径默认值，可直接复用；`scripts/paper_all_in_shadow.py`
的接入还没做。

**成本口径**：0.084% 是 33k 仓位的近似；按 D4 公式（佣金万三双边最低 5 + 印花万五 +
过户费万一双边）33k 约 0.112%。修正表又降 0.028 个点，实际比表中更低。

**样本结构（比偏差更根本）**：

- 截断：全库 187/478（39%）以不足 5 日窗口入样；news 141 条决策 0 条有完整窗口；
- 日期集中：news 17 笔集中在 3 天（11-20/23/24）；board_rotation 8/22 在 11-04；
  board_rotation_pm 6/22 在 11-05。有效独立样本≈天数，不是笔数；
- 多重比较：n≥10 的 9 个桶 × 5 种退出 = 45 格；target 1 正 / d3 2 / d5 1 /
  trail5 3 / trail3 4。“4 正桶”是矩阵最大值，不是 4 个独立假设。

**状态漂移**：`ticket_decision.proposal_status` 已从文档快照 237/142/65/34 变为
244/136/65/33（活表，不是错误）；引用时以查询时刻为准。

**证据**：`/tmp/ticket_rr_audit/`（corrected_replay / timing_query / check_601188）
只读复跑；修正后的 `scripts/ticket_rr_matrix.py` 输出与复核一致（p01 2.08 vs 2.09
为四舍五入差）。未写库。

### 执行顺序

1. 11-26/27：`scripts/paper_all_in_shadow.py` 增加 trail3（前一日 peak + T+1）与 2 active + 1 观察
   过滤（p01>10%、pm>10%；news 3~10% 只观察），日线回放；
2. 11-28：`ticket_decision` 加 4 列 + 迁移；历史只读；
3. 11-29 起：虚拟盘每日记录 2 个 active 桶（p01>10%、pm>10%）+ 1 个观察桶（news 3~10%）；
   20 笔只是冒烟，正式评估按 6.8 预注册的 ≥30 成熟样本 + pooled/分桶 95% CI；
4. 2 周内：审计级 M1–M16 照旧；真实资金必须等 6.8 确认窗口（≥20 交易日）或每桶
   mature ≥30 + 95% CI 不跨 0 + 回撤可接受；
5. 验收：净期望 >0、最大回撤、单笔最大亏损、trail 触发率。

### 边界

- 正桶 n=12~22，是样本内；20 笔虚拟盘才是样本外。
- trail 3% 用日线高低点模拟，盘中会提前触发，收益可能低于回测。
- `abandon` 是弃单价，不是严格止损；601188 11-19 出现 trigger=abandon=4.57，需先清洗。
- 478 条中 187 条（39%）截断，news 141 条 0 条完整 5 日窗口；11-25 之后的只是其中一部分；
  `proposal_status` 未区分 expired/open；成本按 all-in 0.084% 算（D4 公式对 33k 约 0.112%），
  real_4_7k 0.25%、paper_100 1.1% 下修正后的正桶会进一步缩水。
- 本节不保证盈利；只保证只跑有正期望证据的桶，并用能锁住利润的退出减少回吐。

### 当前事实表（2026-11-26）

| 指标 | 值 | 权威/查询 |
|---|---|---|
| ticket_decision | 478 条；entry/trigger/abandon 全非空 | 主库 |
| 来源 | board_rotation_pm 158 / board_rotation 143 / news_catalyst 141 / p01_preopen 36 | 主库 |
| regime | trend 345 / emotion 133 | 主库 |
| status | 快照 237/142/65/34；现库 244/136/65/33（活表漂移） | 主库 |
| 正桶 | 3 个（修正口径，n≥10；board_rotation >10% 转 -1.04 出局） | `scripts/ticket_rr_matrix.py --exit trail --trail 3` |
| stock_daily | 11-25 已入库 | 主库 |

### 2026-11-26 评估表与预注册边界（修正版设计）

#### 1. 预注册优先：6.8 确认窗口不能被探索性规则污染

`docs/research/ticket_expert-preregistration-2026-11-10.json` 已 `signed_frozen`
（zhangzhen 11-10 10:09 签字），关键条款：

- 确认窗口 11-10 起、目标 20 个交易日（约 12-08 满）、期间不改规则；
- `interim_peek_policy`：期间只允许看样本量，不看分组收益；
- 停止规则：`min_group_n=30`、`max_window_days=40`；
- confirm 需预声明方向 + 95% bootstrap CI 不跨 0 + n≥30；
- 口径：样本单位是 `ticket_event(entry_triggered).summary` 的现价，主指标 D+1 收盘收益，
  成本 0.2% 双边，pre3 = close(D-1)/close(D-4)-1。

因此：

- D13 trail3、D14 桶过滤只作为 `rr_trail3_exploratory` 影子/纸面新臂，不进生产触发管线；
- 评估表用 `study_id` 分开 `6.8_confirmatory` 与 `rr_trail3_exploratory`；
- 周报对 `6.8_confirmatory` 只报样本量，不报分组收益，直到停止规则满足；
- “每桶 mature ≥30 谈真实资金”直接继承 6.8 的停止规则，不另立一套。

#### 2. 表结构（DDL）

```sql
CREATE TABLE ticket_outcome_eval (
  decision_id TEXT NOT NULL,
  study_id TEXT NOT NULL,            -- 6.8_confirmatory | rr_trail3_exploratory
  eval_rule_version TEXT NOT NULL,   -- rr_t1_gap_v1 ...
  data_version TEXT NOT NULL,        -- sha256(as_of-3..as_of+5 窗口 OHLC)
  decision_rule_version TEXT,        -- ticket_decision.rule_version（现全 v1）
  source TEXT, entry_mode TEXT, pre3 TEXT,
  entry REAL, stop REAL, trail_peak REAL,
  exit_kind TEXT, exit_price REAL, exit_date TEXT,
  gross_pct REAL, cost_pct REAL, net_pct REAL,
  window_days INTEGER, complete INTEGER, evaluated_at TEXT,
  PRIMARY KEY (decision_id, study_id, eval_rule_version, data_version)
);
```

- `pre3` 必须随 `data_version` 物化，不能 join 时现算（日线修订会改桶）；
- `cost_pct` 必须存（0.084 / 0.112 / 0.2 三套口径不能混比）；
- `decision_rule_version` 与 `eval_rule_version` 分开记：前者是提案生成版本，
  后者是退出引擎版本。

#### 3. data_version 用窗口内容哈希，不用 max(date)

- `max(date)` 每天变 → “版本变了才重算”退化成每天全表重算；原位修订
  （75 行 `pct_chg<-30`、除权）不改 max(date) → 恰恰漏掉要防的情形；
- `stock_daily.updated_at` 不可用：6,309,393 行 `updated_at > date`，是回填痕迹；
- 正解：`sha256(as_of-3..as_of+5 窗口的 OHLC 内容)`。修订变、新 bar 成熟也变、
  不变即跳过；M1 `price_bar_revision` 落地后可换成修订 epoch。

#### 4. 每日任务：launchd + 入库门，不用会话 cron

- `com.stockanalysis.daily-bars-fallback` 是 21:45，固定 21:30 评估会跑在入库前；
- 会话 cron 在会话退出后消失（本仓库实测）；
- 正解：独立 launchd plist（参照 `com.stockanalysis.weekly-outcome-review`，周五 20:30、
  运行根脚本），22:00 触发 + 门控：`max(stock_daily.date) >= 最近交易日` 才跑，
  否则延后重试；成熟性再按每个 decision 自己的窗口判断。

#### 5. lib 统一范围

仓库已有四套 outcome 口径：matrix 新 `simulate`、backtest 旧 inline、
`ticket_audit_eval.py`（证据包 T+1/T+3/T+5，只按实际 bar，截断感知）、
`ticket_expert_eval.py`（D+1/D+3 + 10000 次 bootstrap）。

`scripts/ticket_rr_eval.py` 只统一退出引擎：`entry_price/entry_date/days/stop/params ->
exit_kind/exit_price`。入场各留各的：影子回放真实 `paper_trades` 成交（费/滑点/T+1 门
`paper_all_in_shadow.py:281`），eval 模拟触发成交。Rust 周报读表，不 import Python；
表 schema 即合同。

#### 6. 统计口径

- CI 用 day-block bootstrap：news 17 笔集中在 3 天，iid 重采样会低估方差；
  `ticket_expert_eval.py` 现版也是 iid，统一时一并改；
- 成熟定义：按“该票自身后 5 根 bar”（停牌会拉长窗口，`is_suspended` 列存在），
  写进 `eval_rule_version`；不按自然日；
- 只统计 `complete=true`；截断样本单列“观察中”。

#### 7. 时间线与纪律

- `full5` 仅 225/478；news 最早完整窗口约 11-27~12-03（视 decision 日期）；
  按当前成交率 p01 >10% ~0.7 笔/日 → 30 笔成熟约 45 个交易日；
  board/pm ~1.1 笔/日 → 约 27 个交易日。≥30 门对 p01 是月级等待，属正常。
- 建表走 11-28 周六窗口（D11/D12），与 D16 四列一起；今天不建，除非用户明确豁免。
- 周报是 Rust：`src/monitor/ticket_weekly_report.rs` 改动 → BR-183 hash 变 →
  运行根构建 + 重发 activation + 单实例重启。步骤 1–2（Python + 新表）不触 activation；
  步骤 3（周报读表）触。

#### 8. 未验证

- `ticket_expert_eval.py` 实跑（确认窗口样本量/是否存在阶段性产出）；
- `weekly_outcome_review` Rust bin 内部；
- 13:34:02 批量 `created_at` 来源；
- 0.084% 与 D4 公式（33k ≈0.112%）的逐笔对账；
- 预注册“现价”口径与 `ticket_event.summary` 的逐条对账。

## 2026-11-26 效度框架与执行门（修正版）

### 四处事实修正

1. `<=3%` 负期望：按 n≥10，三来源一致——news_catalyst 52 笔/-4.58、board_rotation_pm
   49 笔/-1.59、board_rotation 27 笔/-3.37；p01_preopen 仅 2 笔/-2.48，方向负但不计入证据。
   （以上是 source 级、含全部 entry_mode；breakout-only 为 47/43/19，数值略有差异。）
2. pullback 的 -2.54 是旧引擎 k=1.0 target 口径；修正口径 trail3 下 pullback = -5.34
   （21 fills、9 stops）。结论更稳，但引用必须带口径标签，新旧不能混用。
3. 除权行：`pct_chg<-30` 全表 814 行；“75 行”只是某个日期范围的口径。478 条决策的
   前向 5 bar 与前 3 bar 窗口命中 0 条，所以当前样本结论不受除权污染；门仍要前装。
4. PIT 缺口比“不能重建”窄：`ticket_decision` 的条款列（abandon/price_low/price_high/
   trigger_level/regime/rule_version）与 `context_json` 双冻结，创建后不改，决策侧已经是
   PIT；p01 另有 selection/extension，news 另有 prev_high/selection。缺 PIT 的只有 bar 侧：
   成交模拟用的未来 OHLC、pre3 用的历史收盘。`data_version` 标记 bar 版本，决策条款无需重建。

### 除权/停牌窗口门（现在就能装）

评估时若窗口（as_of-3..as_of+5）含 `pct_chg<-30` 或 `is_suspended` bar：

- `complete=false`，进 quarantine 单列，不进统计；
- 当前 478 条命中 0，不影响现有结论；库里有 814 行除权 bar，未来决策会踩到；
- 这是前视修订偏差里唯一不需要 `price_bar_revision` 就能防的子集；M1 落地后再扩到全量修订。

### 监控阈值（待拍板，候选）

“偏离超过阈值就降级”目前是口号，需要数字。候选二选一，需用户签字：

- A：影子成交率偏离回测 >15pp、实现往返成本 >0.3%（real_4_7k 档）、单笔亏损 >回测
  `max_loss×1.5` → 暂停该桶；
- B：前 20 笔只校准不降级，20 笔后按实测分布定阈值。

未签字前默认 B（只校准不降级），避免用未定阈值误杀机会。

### 两处小注

- 预注册停止规则有内部张力：`confirmatory_window.note` 写“20 个交易日或每组 n≥30 后评估”，
  `stopping_rules` 是 `min_trading_days=20` 且 `min_group_n=30`；文件已冻结，操作门以
  `decision_rules.confirm`（预声明方向 + 95% CI 不跨 0 + n≥30）为准。
  算术：11-10 算第 1 天，第 20 个交易日是 12-07，12-08 评估。
- `stock_daily.data_source` 有两代 TDX 拼写（`tdx_day` 6,193,369 / `Tdx` 121,123）+
  `Baidu` 121；M2 单一 producer 与 `data_version` 口径都要覆盖 source basis，
  不能只哈希 OHLC 漏掉来源。

### 其余判定

news +0.98/17 全截断、p01 +2.08/4 截断、pm +0.97/7 截断、board -1.04 出局，与修正引擎
一致；“不保证这 3 个桶有效，保证它们被预注册、被样本外检验、被持续对账、无效时能被
及时否定”是这轮唯一稳的方法论结论。

证据：`/tmp/ticket_rr_audit/validity_claims.py` 只读复跑；未写库。监控阈值待签字。

### 2026-11-26 效度执行修正（日历 / 影子时钟 / peek 工具）

**1. news 日历修正（决策点提前）**

现有 17 笔 news 成交的 as_of 分布是 11-20×4、11-23×7、11-24×6：

- 11-20 的 4 笔 → 第 5 根 bar 在 11-27 成熟；
- 11-23 的 7 笔 → 11-30；
- 11-24 的 6 笔 → 12-01。

首批 11-27 就能看，全部 17 笔 12-01 收盘完整；12-03 是 11-26 起新决策的成熟日，
不是“首个”。决策点定 11-27（首批 4 笔）与 12-01（全部 17 笔）。

**2. “旧口径全部作废”过强**

作废的是**退出口径收益**（T+1/当日 peak 污染的那部分）。不依赖退出口径的事实仍有效：

- pullback 成交率 22.3%、601188 零成交、478 条样本构成；
- `<=3%` 三来源负、pullback 负方向（旧 -2.54 → 修正 -5.34，更稳）。

正确表述：旧退出收益作废；成交率、构成、负桶方向保留。

**3. 影子的样本外时钟**

影子回放的是 `paper_trades` 历史成交（`--since` 可回溯），只有**规则冻结日 11-26 之后**
的成交才计入 20/30 门。把 11-01–11-25 的回放成交混进去，就是把 478 快照的样本内问题
搬进 paper。JSON 必须按成交日切分 in-sample 演示段与 out-of-sample 计数段；
逐笔、append-only、每日归档，字段至少含：`study` / `rule_version` / `data_version` /
`cost_pct` / `pre3` / `complete` / `exit_kind` / `exit_price`。只存聚合统计，历史不可复现。

**4. study_id 缓建的两条程序护栏**

- 影子输出文件名/路径标 `exploratory`；12-08 前不喂周五 launchd 的
  `weekly-outcome-review` 管线（常驻，接进去就污染确认样本）；
- 确认组收益不看；只允许看样本量。

这两条做到，缓建 `study_id` 是安全的。

**5. peek-safe 样本量工具（已补）**

`ticket_expert_eval.py` 原版一跑就打印分组收益，违反 interim peek。已加 `--n-only`：
只输出窗口交易日、触发/入样/排除数、各组 n，不输出均值/中位/胜率/CI。

当前实跑（confirmatory，11-10 起）：

- 窗口内交易日 12（目标 20）；触发 216、入样 167；排除 no_D+1=19、no_D-4_or_D-1=3、
  no_trade_date=24、st_or_delisting=3；
- Q1：pre3_gt_10 n=27、pre3_le_3 n=102；
- Q2：auction_lt_-2 n=4、auction_2_to_6 n=88；
- Q3：position_quantity 缺失 167，has_position/no_position 都是 0 —— Q3 当前无法评估，
  先修证据包的 position 字段。

**6. 措辞修正（支持缓建）**

影子不是“唯一能产生样本外数据的东西”——生产 paper 账本（launchd KeepAlive 常驻）
在记录成交，影子只是评估透镜。因此手动回放可接受：漏跑几天用 `--since` 补跑，
每次戳 `data_version`，数据不丢；缓建 launchd 的风险比先前暗示的低。

**未验证**：日历按无节假日推算，11-27/12-01 以实际入库为准；`--n-only` 的 JSON
输出未接周报；Q3 的 position 缺失根因未查。

### 2026-11-26 代码落地状态（lib / 影子 / 矩阵 / schema 稿）

已完成：

- `scripts/ticket_rr_eval.py`：共享退出引擎（T+1 / 前日 peak / 跳空；target/d3/d5/trail）；
  `pre3_bucket` / `entry_price` / `ex_rights_blocked` / `data_version`（窗口 OHLC + data_source）；
  自带 self-test，实跑通过。
- `ticket_rr_matrix.py`：import 共享引擎；新增 quarantine 列（除权/停牌窗口，当前 0 命中）。
- `ticket_rr_backtest.py`：import 共享引擎，旧 inline 退出删除。修正后（2026-11-26 17:30
  快照，live 547 条，stock_daily max=11-26）：auction +0.78（n=19）、breakout -1.45、
  pullback -4.38；旧 -1.05/-1.93/-5.02 与 -0.77/-1.94/-2.54 均已过期。
  **注意：547 的增长来自 11-25/26 新决策的截断成交，不是窗口成熟**；as_of 11-20 仍只有
  4 根前向 bar，首批完整窗口 11-27 才齐。数字必须带 max-date/data_version，否则一天就过期。
- `paper_all_in_shadow.py --trail3`：只跑 `p01_preopen >10%`、`board_rotation_pm >10%`
  两个 active 桶 + `news_catalyst 3~10%` 观察；样本外时钟 11-26；每笔带
  study / rule_version / data_version / cost_pct / pre3 / complete / segment；
  除权/停牌进 quarantine；同票并发 1、持有到 exit_date。
  当前 `--since 11-01`：0 in-sample（旧成交不在 active 桶）、0 out-of-sample、5 skipped。
- `scripts/ticket_outcome_eval.sql`：DDL 稿，未执行；11-28 窗口建独立 research 库。

未完成（日期/决策门控）：

- `ticket_outcome_eval` 建表、launchd、周报读表：等 11-28；监控阈值 A/B 待签字。
- 6.8 确认窗口：11-27（news 首批 4）、12-01（17 笔）、12-07/12-08（第 20 日）。
- Q3 `position_quantity` 缺失 167：根因是 `stock_position` 是**当前持仓态**（buy_date/sell_date/
  status），不是逐触发日的 PIT 快照；expert_eval 按 code 直查当前表，历史触发大多查不到。
  修法二选一：按 buy/sell 区间重建触发日持仓，或用证据包 `portfolio` 的 PIT 字段。
- 部署：L2 120s、审计 5s、周报成本列仍未进运行根。
- 3 天止血剩余：heartbeat/stall、报告 0 产出断言、11-16 分段/parity、`watch_pool_perf` 成本列。
- 2 周 M1–M16 与原方案缺口（P6 归因、ticket_priority、同 code 多活跃票、position 幂等、
  明日计划旁路、P3.3 WARN、板块资金流链）未动。

当前数字（2026-11-26 17:30 快照，`ticket_decision` 547、`stock_daily` max=11-26）：
矩阵 trail3（n≥10）p01 14/+3.38、news 21/+2.78、pm 24/+2.11、board 23/-0.94。
**上移不是验证**：news 仍 0 条完整 5 日窗口，p01/pm 的完整窗口也在 11-27 之后；
这些是“旧窗口续一根 bar + 新决策短窗”的截断样本。

### 2026-11-26 因子可用性审计（266 条 new_ctx）

`scripts/ticket_factor_audit.py` 实跑：

| 因子 | 可用 | 覆盖率 | 数据源 | PIT | 建议 |
|---|---|---|---|---|---|
| 趋势 | 254 | 95.5% | context.selection(pre20/dist_hi60)/regime | 是 | 保留 |
| 量能 | 242 | 91.0% | stock_daily.volume_ratio | 是 | 保留，缺失时降级 |
| 成交额 | 251 | 94.4% | stock_daily.amount | 是 | 辅助 |
| 新闻 | 75 | 28.2% | news_ai_assessment(target_code, -3d) | 是（需校验） | 保留，先做情绪分桶 |
| 财报 | 4 | 1.5% | financial_statement(announced_on<=d) | 是（覆盖稀） | 只作过滤 |
| 预期/估值 | 0 | 0.0% | 无 PE/目标价/一致预期表 | 否 | 淘汰或补数据 |
| 交易单 | 0 | 0.0% | 无市场盘口/逐笔；order_audit 是券商委托 | 否 | 淘汰 |

按来源：news_catalyst 的新闻覆盖 69/77（90%），board_rotation_pm 4/102、
board_rotation 2/83、p01_preopen 0/4；财报全来源几乎为 0。

结论：六个因子里，**只有趋势、量能、（仅 news_catalyst 来源的）新闻**在现有数据上可用；
财报 1.5%、预期 0%、交易单 0% 是数据缺口，不是设计取舍。多因子在当前数据下实际只能是
“趋势 + 量能 + 新闻来源”，其余先补数据再谈。

未做：趋势/量能/新闻的单因子分桶回测；财报覆盖为何只有 1.5% 的根因（376 行、announced_on
口径）；估值/一致预期数据源；Level-2/逐笔可行性。

### 2026-11-26 因子全景、数据缺口与分档方案

#### 1. 市场调研：别人看什么、赚不赚钱

| 方向 | 主流做法 | 公开证据 | 对本系统适用性 |
|---|---|---|---|
| 趋势/动量 | 美股 12 个月动量 | A 股月度动量不成立，1 个月反转显著 | 不能照搬；短周期反转更贴合 |
| 涨停/连板 | 首板、一进二、打板 | 首板次日溢价约 2%；首板晋级二板约 16.4%；二板后主升约 57% | 溢价存在，但封板率/T+1/滑点吃掉大半 |
| 龙虎榜 | 机构席位跟随 | 公开回测 12.1% 年化，修正前视规则后 3.6%；机构净买 5000 万跟随年化 -9.7% | 负期望，不作核心 |
| 北向 | 持仓比例因子 | 持仓比例因子有显著 alpha；净流入择时不可靠 | 数据可得性差 |
| 订单流 | 高频 OFI/tick | 1 分钟预测准确率 60-62%；依赖 Level-2 | T+1+散户通道，用不上 |
| 新闻情绪 | 情绪+反转增强 | 改进后多空 8.1%、多头 14.5%、回撤 -27%；2024-09 后阶段性失效 | 可用，覆盖/相关度/衰减要处理 |
| 财报质量 | ROE/毛利率/应计/负债 | 长期有效，月/季频 | 对几天持有帮助有限 |
| 预期/估值 | PE/增速/目标价 | 慢变量，月/季调仓 | 日频 ticket 不适合 |
| 量化私募 | 多因子+ML+组合 | 2025 年 833 只股票量化多头平均超额 17%+，91% 正超额；2024 小市值回撤时超额大幅回撤 | 机构优势在分散/算力/数据/成本 |

结论：公开策略的盈利数字普遍含规则前视（龙虎榜 12.1→3.6）、幸存者偏差、成本/容量三类水分；
“散户+日线+公开信息”的稳定超额很薄（920260 的公开研究结论同此）。

#### 2. 挑战“六个因子”的框架

1. “投资不是一天能判断”成立，但本系统按天决策；D+1/D+3 是实际持有期，长期趋势无法解释它。
2. 六因子高度共线（趋势/量能/新闻/涨停溢价在情绪票上重叠），全加会过拟合。
3. A 股与美股相反处不能忽略：月度动量不成立、1 月反转显著。
4. 公开盈利数字有水分：规则前视、幸存者偏差、成本/容量。
5. 交易单在本系统数据里不存在（无 Level-2/逐笔）。
6. 最缺的不是因子，是数据质量（财报 23 只、新闻日期坏值、volume_ratio 缺失、无盘口）。

#### 3. 库内因子资产盘点

| 因子族 | 库内表 | 现状 |
|---|---|---|
| 价值/质量/规模/流动性 | `factor_snapshot`（pe_ttm/pb/roe/market_cap/turnover_rate） | 表存在，**0 行** |
| 涨停/连板 | `limit_up_pool_daily` | 1,445 行 |
| 龙虎榜 | `lhb_daily` | 1,477 行 |
| 概念/板块 | `stock_concepts` / `board_ranking_daily` / `board_member` | 1,699 / 6,578 / — |
| 事件（分红/送转等） | `corporate_action` | 75,223 行 / 5,137 只 |
| 新闻情绪 | `news_ai_assessment` / `news_items` | 1,804 / 45,965 |
| 新闻评分 | `news_ai_n01_score` | 0 行 |
| 市场状态 | `market_regime_daily` | 24 行 |
| 催化剂 | `catalyst_watchlist_daily` | 336 行 |
| F10 画像 | `stock_f10_profile` | 474 行 / 325 只，文本 |
| 特征快照 | `selection_feature_snapshots` | 0 行 |
| 融资融券/北向/解禁/股东户数/增减持/大宗交易/业绩预告/分析师预期/盘口 | 无表 | 缺 |

#### 4. factor_snapshot 为什么填不起来

- 需要输入：股价、**总股本/流通股本**、**资产负债表（净资产）**、净利润、成交量。
- 现有：`stock_daily` 有股价/成交量/成交额，**无股本**；`financial_statement` 188 利润表+188 现金流、**仅 23 只**、**无资产负债表**；`stock_f10_profile` 是经营分析文本，非结构化股本。
- 结论：市值/PE/PB/ROE/换手都缺关键输入；补齐成本 = 股本数据源 + 资产负债表 + 覆盖到 5,229 只，不是改公式。

#### 5. 分档方案

**第一档：已有数据，接进回测（不新增数据源）**
- 涨停池/连板、龙虎榜、概念/板块、公司行动、新闻情绪、市场状态；
- 先做 join + 单因子分桶，验证在 266 条 new_ctx 上有没有条件期望。

**第二档：有表没数据，补输入**
- `factor_snapshot`：先补股本（F10 文本抽取或新数据源），市值/换手可先行；PE/PB/ROE 等资产负债表。
- `news_ai_n01_score`、`selection_feature_snapshots`：确认是否还有生产者，没有就删表或重建。

**第三档：无表，评估后再接**
- 业绩预告/快报、分析师预期、融资融券、北向、解禁、股东户数、增减持、大宗交易、Level-2。

#### 6. 执行顺序

1. 第一档 join + 分桶回测（现成数据，优先）；
2. 查 `corporate_action` 真实字段 + F10 股本可抽取性；
3. 决定是否补资产负债表/股本数据源；
4. 第二档填充；第三档只做成本评估，不先接。

第一档分桶已跑（`scripts/ticket_factor_buckets.py`，new_ctx 227 条有 D+1，成本 0.112%）：

| 因子 | 桶 | n | D+1 净 | 胜率 | D+3 净 |
|---|---|---|---|---|---|
| 涨停/连板 | 未涨停 | 219 | -3.29% | 32.0% | -1.88% |
| 涨停/连板 | 2-3 板 | 7 | **+10.67%** | 100% | +5.17% |
| 涨停/连板 | 首板 | 1 | +8.85% | 100% | -6.86% |
| 龙虎榜 | 未上榜 | 206 | -3.03% | 33.5% | -1.52% |
| 龙虎榜 | 净卖 | 11 | -2.74% | 36.4% | -4.55% |
| 龙虎榜 | 净买 | 10 | **+1.79%** | 50.0% | -0.75% |
| 市场 phase | ebb | 105 | -4.25% | 28.6% | -0.61% |
| 市场 phase | ferment | 45 | **0.00%** | 51.1% | -0.87% |
| 市场 phase | repair | 35 | -3.31% | 25.7% | +0.26% |
| 市场 phase | ice | 35 | -1.79% | 37.1% | -5.61% |
| 新闻条数(3d) | 0 | 180 | -2.31% | 37.8% | -1.76% |
| 新闻条数(3d) | 1-2 | 42 | -4.25% | 23.8% | +0.46% |
| 新闻条数(3d) | >=3 | 5 | **-8.54%** | 0% | — |
| 概念数 | 0 | 72 | -1.87% | 45.8% | -0.76% |
| 概念数 | 1-10 | 41 | -3.93% | 22.0% | +0.67% |
| 概念数 | 11-20 | 71 | -2.75% | 31.0% | -4.15% |
| 概念数 | >20 | 43 | -3.41% | 32.6% | -0.40% |
| 公司行动(30d) | 无 | 215 | -2.85% | 33.5% | -1.47% |
| 公司行动(30d) | 有 | 12 | -2.10% | 50.0% | -3.75% |

可见的候选：**2-3 连板（+10.67，n=7）、龙虎榜净买（+1.79，n=10）、ferment 阶段（0.00，n=45）**；
反面：**新闻 >=3 条 -8.54（n=5）、ebb 阶段 -4.25（n=105）、概念 11-20/-2.75（n=71）**。

但 n=7/10/5 都太小，且概念是当前快照非 PIT；这只能作为“下一步做多因子组合时优先验证的假设”，
不能直接进选股。D+3 上 2-3 连板 +5.17、净买 -0.75，说明连板的优势集中在 D+1，不持续。

未做：2-3 连板/净买/ferment 的样本外验证；多因子组合（连板×净买×phase）；概念 PIT 化；
corporate_action 的 category 拆分；F10 股本抽取；资产负债表数据源。

**多因子组合**（`scripts/ticket_factor_combo.py`，227 条，净收益）：

| 组合 | n | D+1 | 胜率 | D+3 |
|---|---|---|---|---|
| A 连板>=2 | 7 | +10.67% | 100% | +5.17% |
| B 净买 | 10 | +1.79% | 50% | -0.75% |
| C ferment | 45 | 0.00% | 51% | -0.87% |
| D 连板+净买 | 3 | +14.29% | 100% | +0.02% |
| E 连板+ferment | 1 | +2.95% | 100% | +12.89% |
| F 净买+ferment | 1 | -1.99% | 0% | -1.55% |
| G 打分0 | 170 | -4.04% | 27.6% | -2.23% |
| G 打分1 | 52 | +0.10% | 51.9% | -0.76% |
| G 打分2 | 5 | +8.76% | 80% | +2.28% |

打分 = 连板>=2 + 净买 + ferment，缺一项加 0。结果呈单调：0 分 -4.04%（n=170）→ 1 分
+0.10%（n=52）→ 2 分 +8.76%（n=5）；3 分无样本。方向值得继续验证，但 2 分只有 5 条、
D 只有 3 条、E/F 各 1 条，不能当规则。

下一步：① 用 11-27 起的完整窗口做样本外复核；② 把打分作为纸面影子的排序字段，不当硬门；
③ 继续查 Q3 PIT / 11-28 schema。

#### 7. 调研来源（leads，待核）

以下链接是“公开证据”的出处，均未逐条复核口径，按文档权威顺序只能算 leads，不能直接
驱动分档决策：

- 量化私募 2025 业绩：中证网 https://www.cs.com.cn/tzjj/smjj/202508/t20250814_6506802.html ；
  每经 https://www.nbd.com.cn/articles/2025-07-24/3956577.html ；
  证券日报 http://www.zqrb.cn/simu/dongtai/2025-12-17/A1765960308301.html
- A 股动量/反转：清华五道口 http://cfrc.pbcsf.tsinghua.edu.cn/__local/4/AE/67/89980D797AD790C70C6AD15BEAB_F3C5BFB8_73992.pdf
- 涨停/连板：淘股吧 https://tgb.cn/a/2vukyfdk79d-1 ；雪球 https://xueqiu.com/9149516451/222410378 ；
  东方财富 https://caifuhao.eastmoney.com/news/20261101204315414934120 ；
  https://zpyztech.com/limit-up-next-day-premium-explained
- 龙虎榜前视偏差：https://juejin.cn/post/7707860963332390962 ；机构跟随
  https://agents-quant.com/blog/龙虎榜机构接力回测实录-机构净买5000万的票次日接不接/ ；
  弈衡 https://fanrujin.cloud/quant/strategies/factor_dragontiger
- 北向：广发/华创，https://v6.bigquant.com/papers/2913af72-35ef-4a52-b881-987208826f4c ；
  https://v6.bigquant.com/papers/4498f1c6-7e68-4600-81af-6a87fb078be7
- 订单流：https://zhuanlan.zhihu.com/p/711382937 ；https://blog.csdn.net/qing606/article/details/150015538
- 新闻情绪：腾讯云 https://developer.cloud.tencent.com/article/2269135 ；
  BigQuant https://bigquant.com/wiki/doc/Rg1jo3cTQB ；方正
  https://finance.sina.com.cn/roll/2025-03-13/doc-inepnyni3523740.shtml
- 质量因子：华泰 https://crm.htsc.com.cn/doc/2018/10750101/1ba488e8-20d3-47c1-96e2-a5129032d378.pdf ；
  FactorHub https://factorhub.cn/factors/category/quality
- 散户公开信息难获超额：https://920260.com/research
- AQR 动量（海外对照）：https://www.aqr.com/Insights/Datasets/Time-Series-Momentum-Factors-Monthly

**这些数字只能当方向线索**；要进方案决策，需逐条核对样本期、成本、容量、前视规则。

### 2026-11-26 11-16 分段结果（pre3 重跑）

`ticket_pre3_gain_audit.py` 新增 `--split`（默认 2026-11-16）与 `--costs`（1.1/0.25/0.112
三档）；实跑（`--since 2026-10-28`，474 触发、426 可用）：

| 段 | 分组 | n | D+1 胜率 | D+1 毛 | D+1 净（1.1/0.25/0.112） | D+3 毛 |
|---|---|---|---|---|---|---|
| pre | <=3% | 148 | 53.1% | +0.62% | -0.48/+0.37/+0.51 | +0.40% |
| pre | 3~10% | 119 | 49.6% | +0.02% | -1.08/-0.23/-0.09 | -0.19% |
| pre | >10% | 66 | 36.4% | -1.80% | -2.90/-2.05/-1.92 | -1.78% |
| post | <=3% | 67 | 23.9% | **-4.19%** | -5.29/-4.44/-4.30 | -2.37% |
| post | 3~10% | 15 | 33.3% | **-6.14%** | -7.24/-6.39/-6.25 | -11.88% |
| post | >10% | 11 | 27.3% | **-3.16%** | -4.26/-3.41/-3.27 | -7.52% |

关键结论：**11-16 15:15 口径切换后，三个桶全部转负，且 <=3% 从 +0.62% 掉到 -4.19%。**
之前“<=3% 是唯一正桶”的结论只在 pre-11-16 成立；post-11-16 样本（<=3% n=67、
3~10% n=15、>10% n=11）不支持任何桶有正期望。11-16 当天改了什么，需要按这条
时间线回查；在查清之前，不能把 <=3% 当“正桶”使用。

**11-16 15:15 改的是什么（已回查）**：不是成本，是 **WP8 `TICKET_ENTRY_POLICY=new`**
加 `145ba6ea5` 的 fallback。runtime `.env` 在 13:50 写入 `TICKET_ENTRY_POLICY=new`
（备份 `.env.bak-20261116-1340`），15:15:40 重启生效；活跃票 74 只中只有 16 只有
open decision context（13 只未过期），原 new 逻辑会跳过其余 58 只，`145ba6ea5`
改为“有 context 用 EntryPolicy、无 context 回退 judge_legacy”。

实际触发分支已查（`ticket_event.occurrence_identity` 为 decision_id 即 new_ctx，
为空即 legacy）：

> **2026-11-28 更正**：这里用 `occurrence_identity` 非空判断 `new_ctx` 是错的。
> shadow 模式在 11-16 15:15:40 CST 之前也会写入 decision_id，实际仍按 legacy
> 触发；因此下表及后续 pre/post `new_ctx` 表不能用于判据归因，已被文末
> “2026-11-28 审计更正”一节取代，仅保留作历史记录。

| 段 | legacy | new_ctx |
|---|---|---|
| pre-11-16 | 222 | 116 |
| post-11-16 | **0** | **136** |

也就是说 **post-11-16 的触发全部是 new_ctx，没有 legacy**；58 只兜底票在 post 窗口
没有产生 `entry_triggered`（或没有触发）。之前“mixed 样本”的假设不成立，
post 的 <=3% -4.19%、3~10% -6.14%、>10% -3.16% 全部来自新判据/带 context 的票。

这仍不能直接判“新判据差”，因为 pre 的 116 条 new_ctx 也在同一张表里；下一步要拆：

1. pre-new_ctx vs post-new_ctx：同一判据在不同时间段的差异（判断 regime）；
2. pre-legacy vs post-new_ctx：新老判据的差异（判断判据本身）；
3. post-new_ctx 内部按 source/regime 再分，看是否某一来源拖累。

上述三组已跑（`scripts/ticket_policy_branch_audit.py`，474 触发、48 跳过、成本 0.112%）：

| 段 | 分支 | pre3 | n | D+1 毛 | D+1 净 | D+3 毛 |
|---|---|---|---|---|---|---|
| pre | legacy | <=3% | 103 | **+1.00** | +0.89 | +0.63 |
| pre | legacy | 3~10% | 71 | +0.45 | +0.34 | -0.05 |
| pre | legacy | >10% | 43 | -1.56 | -1.68 | -1.62 |
| pre | new_ctx | <=3% | 44 | -0.26 | -0.37 | -0.14 |
| pre | new_ctx | 3~10% | 48 | -0.61 | -0.72 | -0.40 |
| pre | new_ctx | >10% | 23 | -2.25 | -2.36 | -2.09 |
| post | new_ctx | <=3% | 67 | -4.19 | -4.30 | -2.37 |
| post | new_ctx | 3~10% | 15 | -6.14 | -6.25 | -11.88 |
| post | new_ctx | >10% | 11 | -3.16 | -3.27 | -7.52 |

post new_ctx 按 source（n≥5）：news_catalyst <=3% 32/-5.68；board_rotation_pm <=3%
26/-3.14；board_rotation <=3% 9/-1.94；board_rotation 3~10% 7/-5.98；
board_rotation >10% 5/-1.04；news_catalyst >10% 5/-4.40。

**结论**：唯一的正期望是 **pre-legacy <=3%**（+1.00，n=103）；新判据在 pre 阶段
（shadow）就已经是负的（<=3% -0.26、3~10% -0.61、>10% -2.25），11-16 全量切 new
后进一步恶化（-4.19/-6.14/-3.16）。也就是说：**这不是“切完才变差”，而是新判据本身
在 shadow 阶段就没有正期望；切换放大了亏损。** 之前“<=3% 是唯一正桶”属于 legacy 判据，
不是新判据。

**同一批票、双判据对照**（`scripts/ticket_policy_same_batch.py`，252 条 new_ctx 触发、
44 跳过、成本 0.112%）：

| 段 | n | P>=H | 均价 P | 均价 H | 新 D+1 | 老 D+1 | 差（老-新） | 老-新 D+3 |
|---|---|---|---|---|---|---|---|---|
| pre | 115 | 115 | 30.14 | 29.54 | -0.80 | **+0.65** | **+1.46** | +1.44 |
| post | 93 | 84 | 73.95 | 73.34 | -4.38 | -3.74 | +0.65 | -0.31 |

含义：同一只票、同一天、同一出场，如果按老判据买在昨高 H，而不是新判据实际成交价 P：

- pre：老比新便宜约 0.6 元、D+1 多 +1.46pp（+0.65 vs -0.80）；
- post：老仍比新多 +0.65pp（-3.74 vs -4.38），但两者都是负的；
- P>=H 比例：pre 115/115、post 84/93——新判据的成交价几乎总在昨高之上，
  **没有解决“买贵”，反而买得更贵**。

结论：切换不是“修好了买贵”，而是把入场价从 H 抬到 P；同一批票上新判据 D+1 比
老判据差 +1.46pp（pre）。post 两者都负，说明 11-16 后还有 regime 因素。

**影子对照：legacy / 新判据实际 / 修好的新判据**（`scripts/ticket_policy_shadow_compare.py`，
252 条 new_ctx、44 跳过、成本 0.112%）：

| 段 | n | legacy n | fixed n | 均价 H | 均价 P | 老 D+1 | 新 D+1 | 修 D+1 | 老 D+3 | 新 D+3 | 修 D+3 |
|---|---|---|---|---|---|---|---|---|---|---|---|
| pre | 115 | 115 | **0** | 29.54 | 30.14 | +0.65 | -0.80 | — | +0.80 | -0.64 | — |
| post | 93 | 84 | **2** | 78.48 | 73.95 | -3.56 | -4.38 | +1.97 | -3.65 | -5.13 | -0.63 |

关键：**修好的新判据（买在决策区间/触发位）在 115 条 pre 样本里一条都成交不了**
——因为触发日的最低价已经在区间上沿之上；post 也只有 2 条能成交。也就是说
新判据的“区间买点”与它的“实际触发价”是脱节的：实际触发时价格早已离开区间。

所以三种口径的真实关系是：
- 老判据买在昨高 H，pre D+1 +0.65；
- 新判据实际买在现价 P（比 H 高约 0.6），pre -0.80；
- 修好的新判据（区间价）pre 直接不成交，等于“不买”，无法用收益比较。

结论：**新判据不是“买贵了”，而是“触发条件与买点区间不匹配”**——先按现价触发，
再看区间，区间早就被跳过了。修法不是调价，而是把“触发”和“入场”统一：要么在
区间内才触发（pullback），要么在触发位成交（breakout/auction），不能两套。
**这层语义其实已编码在 `ticket_decision.entry_mode` 里**——pullback 在区间内成交、
breakout/auction 在触发位成交，RR 回测一直按此模拟。所以不是新设计，是让生产触发
尊重已有的 `entry_mode` 合同。

未做：把“触发与入场统一”后的完整回放；区间不可达时的替代入场（突破/竞价）；
11-16 后市场基准。

## 2026-11-28 D10/D16 落地（schema + 退出参数 + 评估日任务）

事实顺序：生产库 > 运行根二进制/日志 > 源码 + git > 本方案。

### 生产库已执行

- 12:53 主库备份 `data/backup/stock_analysis-20261128-pre-schema.db`（7,318,057,296
  字节）+ `integrity_check` 通过（`.integrity_20261128.log`）。
- `ticket_decision` 已加 `target_price` / `trail_pct` / `exit_rule` / `expected_r`
  四列 + `idx_ticket_decision_target`；620 行历史记录四列全 NULL（旧二进制未写，
  属预期；不能把“列存在”当功能完成）。
- `research.sqlite3` 已建 `ticket_outcome_eval`；15:39:31 首跑 378 行，其中
  `complete=180`，`study_id=rr_trail3_exploratory`，`eval_rule_version=trail3_t1_v1`。
- `ticket_event` 去重 8,096 → 8,094 行：每组
  `(ticket_id,event_kind,occurrence_identity)` 保留最大 `id`（最新证据包 hash），
  然后建部分唯一索引 `idx_ticket_event_occurrence_unique`；去重前整表 dump 到
  `data/backup/ticket_event-20261128-pre-dedupe.sql`（1,923,614 字节）。
- 6.6 预取脚本 `ticket_fundamentals_prefetch.sh` 从 zsh 语法改为 bash 3.2 兼容：
  Hermes cron 用 `/bin/bash` 执行 `.sh`，旧版 `${(f)CODES}` / `${(j:,:)chunk}`
  直接 bad substitution，11-27 `written=0`。修复后手工全量跑：
  `prefetch done written=302 expected=301 failed_chunks=0`（18:19:10）。

### 代码（主仓，2026-11-28）

- `DecisionContext` 四字段：`#[serde(default, skip_serializing_if = "Option::is_none")]`，
  旧 context 反序列化不失败，序列化不改变既有 `decision_id`；`persist_proposal`
  写 23 列。
- `propose_for_observing` 写 trail3 参数：`trail_pct=3.0`、`exit_rule=trail3`、
  `target_price=high+1.5*(high-abandon)`（无 abandon 时 None）、`expected_r` 只在
  有 target 时给 1.5。
- `ticket_event` 部分唯一索引 + `INSERT OR IGNORE`；新增单测覆盖重复 occurrence
  幂等、NULL occurrence 不受限。
- `ticket_weekly_report` 增加 paper_100 / real_4_7k / all_in 三档净收益与成本列；
  `round_trip_cost_pct` 按 D4（佣金 max(5,0.03%) 双边 + 印花 0.05% 卖出 +
  过户 0.001% 双边）加单测。
- `news_monitor` L2 概念索引 120s 整批 deadline；`data_acquisition_audit`
  busy_timeout 5s（运行根同批打补丁）。
- 新增 `scripts/ticket_outcome_eval_daily.py`：入库门（`stock_daily` 最新日期必须
  到最近交易日）+ 成功静默/失败输出；Hermes cron `ticket_outcome_eval_daily`
  由 21:35 改为每日 22:00。

### 部署（运行根）

- 构建：`cargo build --release --bin monitor` 在运行根，18:14:44 → 18:37:07
  （22m22s，仅 21 条既有 dead_code 警告）；二进制 55,993,024 字节，
  `sha256=f362fcad52a3b83f6eda75a3dcfb1cf77f99c5bae7b58026df066fa46290a602`。
- 旧二进制备份：`target/release/monitor.bak-20261128-d16`
  （`sha256=b8d21260259066a4f1548aefa979fc13ae65bf4dd6d524c72cf61a295cf474dd`）。
- 嵌入路径核对：`strings` 命中运行根、`Desktop/Quant` 0 次；启动行
  `bound root mode=production path=/Users/zhangzhen/.local/share/stock-analysis-runtime`。
- 重启：18:38:37 `launchctl kickstart -k gui/501/com.stockanalysis.monitor`，
  新 PID 15923；`数据库初始化完成` 18:42:43（migrations 241.5s）；
  `startup_health_check status=degraded` 18:44:03（`perf_recent=false` 为允许的
  启动态）；`观测订阅已建立` 18:44:15。
- 去重后 `integrity_check` 18:35:58 返回 `ok`。
- 观察：18:31/18:36 旧进程在 `integrity_check` 期间出现
  `BR-159 acquisition audit append: database is locked`；新二进制的
  `busy_timeout=5s` 只是缩短等待，不等于可与 24 分钟全量校验并发；
  下次全量 `integrity_check` 仍应避开写路径/盘中。
- `BuildIdentity` 的 source/binary/contract 漂移是观测告警（不阻断），
  因为运行根源码改动未同步 pin；不是启动失败。
- 测试：`ticket_lifecycle` occurrence 幂等、`ticket_decision` 四列落库、
  `ticket_weekly_report` 成本公式三条单测全部通过（lib test harness 编译 15m24s，
  执行各 0.01–0.03s）。注意 `-- --exact` 配部分路径会匹配 0 条（实测），
  复跑命令不带 `--exact`；四列真实写入要等 11-30 15:40 下一批提案，
  不能在 11-28 宣布“已验收”。
- 11-30 16:00 已建一次性 Hermes cron（job `1de525dfcce9`，脚本
  `ticket_d16_verify.sh`）：查询失败 exit 2；当日无决策报 PENDING（exit 0，
  不打印 PASS）；有决策时逐行核对 trail_pct=3.0、exit_rule=trail3、
  target/expected_r 成对且 target>high、target 公式、expected_r=1.5；
  **price_high > abandon 时 target/expected_r 必填**（生产公式可计算，
  不能两列都为 NULL 混过）；任一不满足 exit 1。已用合成库测过
  PASS / 缺两列 FAIL / high<=abandon 允许空 / PENDING / 查询失败五态。
  修正前实测：注入 SQLite 查询失败仍打印 “PASS：四列已开始写入” 并 exit 0；
  另实测 high=10、abandon=9、target/expected_r 同时留空时旧脚本返回 0/PASS；
  现已分别改为查询失败 exit 2、缺列 exit 1。

#### 第二版（2026-11-28 20:21，审计修正）

- 构建：运行根 `cargo build --release --bin monitor`，19:54:29 → 20:21:37
  （27m07s，与 lib 测试编译并发，故比首版慢）；二进制 55,985,936 字节，
  `sha256=f076216e8b16048ac59478dd9b66e2282ade5b9eabf2f97e17402b0e51db1a1f`。
- 回滚点：`target/release/monitor.bak-20261128-audit`
  （首版 `f362fcad…a602`）；另有 `monitor.bak-20261128-d16` 为 11-24 构建。
- 重启：20:23:59，新 PID 93560；`bound root` 20:24:01；
  `数据库初始化完成` 20:34:04（migrations 592.7s）；`startup_health_check=degraded`
  20:34:16；`观测订阅已建立` 20:34:29。迁移成功即证明旧库补列/去重路径可执行。
- 二进制核对：`idx_ticket_event_occurrence_unique`、`batch deadline exceeded after`
  等新串存在；运行路径仍是运行根，`Desktop/Quant` 0 次。
- 四列真实写入：11-30 15:40 新提案 19 条，16:00 D16 **PASS**（19/19 非空，
  `target_missing=0`）；周一 16:00 一次性核验任务已改为历史记录。
  （Hermes 包装脚本 `~/.hermes/scripts/ticket_d16_verify.sh` 只是 `exec` 仓库脚本）。
- 22:00 `ticket_outcome_eval_daily` 已用新代码跑成功：
  `written=372 skipped_no_entry=174 no_bar=74 complete=178`，研究库 372/178；
  这是纳入 as_of 根、成熟过滤后的口径，不是旧的 378/180。

### 仍未做（不是今天能凭名字建的）

- `price_bar_revision` / `price_bar_quarantine` / `cost_model` / `research_run` /
  `reconciliation_run` / 11-16 分段表：方案只给了表名，没有字段、写路径和回滚语义；
  不建空表。
- 周报读 `ticket_outcome_eval`：Rust 跨库读取会改 BR-183 hash，留到下一批单独部署。
- 6.8 确认窗口：11-27 首批 4 条、12-01 17 笔、12-07/12-08 第 20 日；时间门未到。
- 策略结论已撤回并重算：原“新判据在 shadow 阶段已负”是错误归因
  （11-16 15:15:40 前实际是 shadow/legacy），不能作为切换放大亏损的依据；
  见下一节 2026-11-28 审计更正。三臂全仓影子全负是另一条独立结论，未在本轮重算。

### 复跑验证

```bash
sqlite3 "file:$DB?mode=ro" "SELECT COUNT(*), SUM(target_price IS NOT NULL) FROM ticket_decision;"
sqlite3 "file:$DB?mode=ro" "SELECT name FROM sqlite_master WHERE type='index' AND name='idx_ticket_event_occurrence_unique';"
sqlite3 "file:$RESEARCH?mode=ro" "SELECT eval_rule_version,COUNT(*),SUM(complete) FROM ticket_outcome_eval GROUP BY 1;"
python3 scripts/ticket_outcome_eval_daily.py   # 成功无 stdout，日志写 logs/ticket_outcome_eval.log

cargo test --lib append_event_is_idempotent_per_occurrence_identity
cargo test --lib proposal_roundtrips_and_status_closes_open_window
cargo test --lib round_trip_cost_matches_d4_formula_with_minimum_commission
```

## 2026-11-28 审计更正（策略归因、提案关联、回踩成交、成熟样本）

### 撤回的结论

- “新判据在 shadow 阶段已经亏损”：错误。11-16 15:15:40 CST
  （07:15:40 UTC）之前 `TICKET_ENTRY_POLICY=shadow`，实际按 legacy 触发，
  `decision_id` 只是影子上下文；11-16 上午 9 条（`created_at`
  01:32–02:28 UTC）也早于切换。按 `occurrence_identity` 非空判 `new_ctx`
  不成立。
- “115 笔提案全部无法成交 / 区间不可达”：错误。旧回放按 `code+as_of`
  找最新提案；313 条带 decision_id 的触发全部可按
  `ticket_event.occurrence_identity = ticket_decision.decision_id` 找到原提案。
  旧条件 307 条找不到、6 条找错。修正后 fixed 成交 89/124（shadow_legacy）、
  109/126（new）；unified 成交 97/124、113/127，不是 0。fixed 比首版少
  是因为第二版又去掉了“触发日拿 open/low 博触发前价格”的样本，不是行情缺失。
- “回踩 -5.34% / 全负”：回踩成交价 bug。旧 `ticket_rr_eval.entry_price`
  在低开时仍记 `price_high`；39 笔回踩中 10 笔入价高于当日最高价
  （301077：区间 20.56–20.97，次日只交易 17.11–18.95，旧记 20.97）。
  修正后生产要求价格进入 `[price_low, price_high]`：全天低于下沿且未回到
  下沿不成交；开盘在下沿之下、盘中回到下沿按下沿；开盘在上沿之上、盘中
  回到上沿按上沿；开盘在区间内按开盘价。研究库现在 33 笔 pullback，
  0 笔 `entry > day high`、0 笔 `entry < day_low`；688691 这类次日最高
  54.20 < 下沿 55.34 的记录不再成交。matrix 已只统计成熟样本（178 笔），
  不再把 371 笔含截断窗口的结果当收益。旧回踩数字全部作废。
- 成熟样本重复计数：`data_version` 原覆盖 as_of-7..+10 自然日，补第 6 根 bar
  会换版本，同一决策留两条 complete。现改为前 3 根 + **as_of 根** + 恰好
  hold 根前向 bar 哈希（提案日收盘变化会改变 pre3，必须进入版本），并在
  填表前删除同 decision/study 旧行；研究库从 378/180 变为 371/177，
  再因纳入 as_of 根变为 **372/178**，每决策唯一。合成库实测 5 根=1、
  6 根=1、提案日收盘改动 data_version 必变、提案前一根停牌 quarantine=1。

### 修正后的数字（2026-11-28 重跑）

- `ticket_policy_branch_audit.py`（成本 0.112%，事件现价 P，D+1 净）：
  shadow_legacy <=3% +0.54（n=152）、3~10% -0.27（n=121）、>10% -1.92（n=68）；
  new <=3% -3.53（n=70）、3~10% -3.37（n=29）、>10% -1.38（n=26）。
  描述性统计，未做显著性；pre/post 仍受时间/regime 混杂，不能写成“切换导致”。
- `ticket_policy_same_batch.py`（313 条全部命中；表内已扣 0.112% 成本）：
  shadow_legacy n=124、P>=H 124、老 H +0.40 vs 实际 P -1.00（差 +1.40）；
  new n=126、P>=H 110、老 -2.43 vs 实际 -2.93（差 +0.51）。
  毛收益对应老 -2.31 / 实际 -2.82；之前方案写的老 -2.03 是抄数错误，
  已订正。
- `ticket_policy_shadow_compare.py`：触发日只允许用事件现价 P（不再拿当日
  open/low 博触发前价格），并按 fixed/legacy 各自 D+3 分母计算。结果
  shadow_legacy fixed n=89、D+1 -0.67、new fixed n=109、D+1 -3.32（均净）；
  legacy D+1 +0.40 / -2.15，actual -1.00 / -2.93。fixed n 下降是去掉
  “触发前 open/low”样本后的诚实结果，不是行情缺失。
- `ticket_policy_unified.py`：统一回放尊重触发时刻（j=0 只用 P）、提案
  `valid_until` 和 `abandon`；结果 shadow_legacy unified 97/124、
  D+1 -0.50，new 113/127、D+1 -3.35（净）。旧“171 笔取触发前开盘价、
  18 笔在到期后成交”的口径已废弃。
- 回踩：matrix 仅成熟样本 178 笔、fill 369、truncated 191；pullback 桶
  成熟数分别为 news <=3% 1、board_rotation <=3% 7、
  board_rotation_pm <=3% 3，**都低于 min_n=10，不能据此给正负结论**。
  旧的 +1.98 / +0.04 / -2.37 是含未成熟样本的错数，已撤回。
- Q3：expert_eval 208 入样，`position_quantity` 缺失 208；3 条流水回填
  全部是 `source=manual, reason=virtual` 的 1,000 股虚拟买入（600584/
  603031/603052），按券商台账口径排除；流水净额 <=0 不能证明“无底仓”，
  因此 Q3 现在 has_position/no_position 都是 0，确认组不能评估。
- 因子：涨停/龙虎榜/phase/新闻改为触发日前一交易日；概念数仍是当前快照
  （非 PIT）。PIT 修正后的组合打分：G0 +0.87、G1 -4.34、G2 -6.06，
  只能当线索，不能直接用于早盘排序。
- 影子：`paper_all_in_shadow` 的 complete 改为必须走完 hold 根；decision
  取 `as_of < trade_date` 且 `created_at <= trade ts`；pre3 用前一交易日收盘。
  观察桶（news 3~10%）现在独立记账：只进 fills.observation，不占仓位、
  不动现金；合成回放从“正式交易被挤掉 0 笔”变为 1 笔。当前 trail3 仍
  0 fills（多数 paper buy 没有前一日 ticket_decision），这是真实缺口，
  不是“样本外通过”。

### 6.8 预注册污染记录

- 11-16 之后按 pre3 的 D+1 收益已在方案/脚本中公开；
  `ticket_expert_eval --n-only` 只挡住主脚本，`ticket_pre3_gain_audit`
  仍默认输出收益。已给后者加 `--n-only`（默认仍输出，研究用途）。
- 该次提前查看必须写进最终确认报告；6.8 的 Q1 结果不能当作未被查看过的
  干净确认。

### 本轮已补

- D16 验收补 `price_high > abandon` 时 target/expected_r 必填断言；历史
  620 条提案中 605 条满足该条件，旧脚本对同时留空会误报 PASS，现已 FAIL。
- 旧库/旧备份升级：`create_schema` 用 `PRAGMA table_info` 检测并 `ALTER TABLE`
  补四列；`ticket_event` 先去重再建唯一索引，失败不再 `.ok()` 吞掉。
  合成旧库测试覆盖补列、去重、索引。
- L2：增加“请求返回后再次检查截止时间”，避免最后一只跨线后仍安装超时索引；
  单请求本身的阻塞超时仍未包，最坏仍可拖 35s 才被拒绝。若最后一只在第 120 秒
  前开始、第一次失败后仍退避 800ms 再试一次，整批最坏约 191 秒才返回；
  文档不再按 120 秒描述上限。
- 看护：marker 缺失检查移到 CPU/停滞分支之前，卡死时不会错过唯一重启机会；
  工作日休市（非周末节假日）仍可能误重启，因为脚本还没有交易日历判断。
- 财务：第二来源按利润表同一报告期取资产负债表；主源也分别读 Income/
  Balance 的 `report_period/announced_on`，两者跨期直接 `PERIOD_MISMATCH`。
  合成样例（Q3 利润 + Q2 资产 + Q3 第二源）已覆盖；11-28 的 302 份缓存
  两张表同为期，当前批次未命中该缺陷。
- Q3：按事件 `created_at` / `trades.traded_at` 截止；排除
  `source='manual' AND reason='virtual'` 与 `snapshot_inferred`；流水净额
  仅 >0 时才回填“有底仓”，<=0 保持未知。3 条回填全部是虚拟买入，已不再
  计入；Q3 当前 n=0，确认组不能评估。
- 因子：涨停/龙虎榜/phase/新闻改前一交易日；概念数仍未 PIT。
- 6.8 旁路：`ticket_pre3_gain_audit.py` 加 `--n-only`，确认窗口可只报样本量。
- 观察桶：`paper_all_in_shadow` 的 observation 不再占 `position`/现金，
  合成回放中正式桶交易从被挤掉变为 1 笔。

### 本轮仍开放

- L2 单请求阻塞超时未做：单请求最坏 35s，整批最坏约 191s（含一次退避重试）。
- 新库/旧备份升级只在合成库测试过；生产回滚副本上尚未再跑一次升级演练。
- 观察池看护的交易日历判断未做：工作日休市可能误判 marker 缺失。
- gRPC 换版/B7：未提交的 gRPC 改动与两个 B7 测试失败，未处理。
- 周报读 eval 表、M1–M16、price revision/quarantine 等仍未做。
- 回放收益只能当口径验证：fixed/unified 已不再用触发前价格，但只有 178
  笔成熟、pullback 桶成熟数 <10，不能据此评价生产策略的胜率。

### 复跑命令

```bash
python3 scripts/ticket_policy_branch_audit.py
python3 scripts/ticket_policy_same_batch.py
python3 scripts/ticket_policy_shadow_compare.py
python3 scripts/ticket_policy_unified.py
python3 scripts/ticket_rr_eval.py                       # self-test
python3 scripts/ticket_outcome_eval_selftest.py          # 成熟/版本回归
python3 scripts/financial_second_source_reconcile.py --self-test
python3 scripts/paper_all_in_shadow.py --self-test
python3 scripts/ticket_rr_matrix.py --exit trail --trail 3 --json
python3 scripts/ticket_outcome_eval_fill.py
python3 scripts/paper_all_in_shadow.py --db "$DB" --since 2026-11-01 --trail3 --json
python3 scripts/ticket_expert_eval.py --root "$ROOT" --n-only
cargo test --lib create_schema_backfills_old_ticket_decision_and_dedupes_events
cargo test --lib br188_concept_index_rejects_batch_that_returns_after_deadline
```

## 2026-11-29 最终版：决策主脊与风险控制（Q1–Q11）

> 本节是唯一实施口径；同日第一版、第二轮 Q1–Q6、第三轮风险审查只保留在文末
> “已撤销草案”附录，不再用“以本节为准”的优先级栈。

### 0. 定位与主脊

系统要证明的不是“推过”，而是一条完整链：

```text
证据 → decision → order/no-fill → fill → lot → outcome → 归因
```

- D16 四列验收是 **2026-11-30 15:40（今天）** 的 schema 门，16:00 跑脚本；
  不等于策略可冻结。
  - 2026-11-30 15:40 新提案 19 条；15:45 预检四列 19/19；16:00 D16 **PASS**：
    `target/trail/exit/expected` 各 19 条非空，`target_missing=0`。
  - 这只证明写入规则成立，不是策略有效；下一步只进 process pilot。
- 只改文档、不改代码/数据库/monitor；schema 变更按 D11/D12 在副本验证。
- 不新增 OMS、不建 `decision_input_snapshot`、不建 `position_lot` 权威。

### 1. 三条真理线（依赖关系，不是平行权威）

| 线 | 权威 | 能证明 | 不能证明 | 依赖 |
|---|---|---|---|---|
| real | Windows/TDX 导出快照 + 组合层对账 | 现金/持仓/总 P&L 是否对得上 | 单决策归因、成交概率 | 无（外部） |
| paper | PaperLedgerV1 事件溯源 + 保守成交模型 | 模拟约束下的策略表现 | 真实可执行性、真实滑点 | decision 包 |
| research | 不可变 decision 包 + lot/exit outcome | 决策→成交/未成交→结果的因果链 | real 盈亏、未来收益 | paper 或 real |

research 不是独立执行权威；它必须依赖 paper 或 real，报告分栏，不能互相替代。

### 2. 决策合同与不可变包

`ticket_decision` 扩展：

- `qty`：计划数量；为空只能 `Reference`，不得 `Executable`。
- `output_kind`：reference / executable / no_decision。
- `sizing_model_version`：唯一仓位来源版本（复用 `position_sizing` 风险预算；
  paper 若保留 100 股，标独立实验）。
- `config_hash`、`context_schema_version`；不加重复 `context_hash`。

`context_json` 写后不可改：

```sql
CREATE TRIGGER decision_context_immutable
BEFORE UPDATE OF context_json ON ticket_decision
BEGIN
  SELECT RAISE(ABORT, 'context_json immutable');
END;
```

- 修正不改旧行，插入新 decision + `supersedes`；旧行保留。
- 外部可变引用（概念/板块/持仓/竞价）存 `snapshot_ref = <path/sha256>`；
  重放只读决策包 + 引用文件，不读当前库。
- `decision_id` 继续用现有内容哈希；canonicalization 只审计 volatile 字段
  （created_at/DB id/推送 id），不推翻现有 ID 方案。
- 篡改测试：改当前表，旧重放不变；改决策包，hash 校验失败。

### 3. 执行账本与 Q7 校准

paper：

- PaperLedgerV1 是唯一权威；成交写入点 `paper_trade.rs` / `paper_engine.rs`
  必须写 `decision_id`；不另建 position_lot。
- 成交模型含涨跌停/停牌、可成交量/排队、显式滑点；不能价格触碰即成交。
- `observation` 桶独立记账，不占正式仓位/现金。

real：

- 本系统无券商接入；real 是 TDX 快照差分 + 组合层对账。
- 单决策 real 归因仍是 out of scope；能确定性匹配的写 `decision_fill(source=real)`，
  匹配不上进 `unlinked_fill`（带原因/账龄/owner），不静默按 code+日期猜。
- `stock_position` 的 `entry_decision_id`/`exit_decision_id` 只接确定性匹配；
  不强行拆真实快照。

Q7 校准（D1 显式例外）：

- 做 20 笔最小手数真实校准交易，单独标 `source=calibration`。
- 总预算上限 **200,000 元**（含费用；这是总投入上限，不是允许亏损 20 万，
  不加杠杆）。
- 单笔按最小手数；单笔名义金额上限 **20,000 元**；若该票最小手数金额超过
  2 万，跳过并记录原因，不缩小到不足一手。
- 累计投入达到 20 万或完成 20 笔即停止；未达 20 笔不得用“预算没用完”继续加。
- 不计入生产 P&L、不进入策略评价；只用于校准 paper 成交率/成交价/滑点/未成交原因。
- `stock_position` 回链列只接 calibration 记录；生产 real 仍走组合对账。
- 校准失败（见 §6 阈值）→ paper 只标“模拟”，不进入生产结论。

### 4. 结果口径

- `decision_outcome` 按 `lot/exit leg` 记，允许部分止盈/止损；decision 层只做
  聚合视图；P&L 用 lot，转化率用 decision。
- `fees` 是实际/估算费用；`slippage` 是模型输出；挂 `cost_model_version`，
  分 `observed_fill_price` 与 `modeled_slippage`。
- MFE/MAE 日线近似标 exploratory；有盘中路径才升级。
- 未成交是样本：no_fill_reason（未触价/失效/到期/用户不执行/资金不足/涨跌停）。

### 5. 评估：主终点与冻结

- 确认性主终点：**完整政策 lot 净 P&L**（含成本、滑点、未成交机会成本）。
- D+1 只作**信号研究**的 exploratory 指标，单独 study，不进确认窗口；不再
  在看到 horizon 结果后选主终点。
- 确认窗口重新预注册，书面承认之前看过 horizon。
- 样本按 cluster：n_effective = 独立股票/日 cluster 数；目标 n_effective≥30，
  不是行数；同票同日取主决策或聚类；cluster bootstrap；多重比较校正。
- Phase 0 吞吐估算作为 Phase 3 的 go/no-go：若 n_effective≥30 需要超过 26 周，
  不建 efficacy gate 整套，诚实输出“样本不足，不判定”。

### 6. 冻结门与 Kill criteria（数字写死）

冻结门：

1. D16 四列 PASS（process gate）；
2. process pilot：20 条 paper 决策走完 decision → fill/no-fill → lot → outcome；
3. 存在探索期非负候选策略；删除“或有明确经济逻辑”的逃生舱。三臂全负时
   不冻结负期望策略；要么修信号，要么短周期证伪后停用。
4. 冻结包固定 rule_version/config_hash/universe/cost_model/code commit；
   行为变更重启；non-behavioral 修复需 byte-identical shadow。

Kill criteria：

- 组合对账：沿用 D8，现金/持仓缺口 >5,000 元或现金/持仓不一致 → 暂停新买。
- paper-real 校准：成交率差 >20 个百分点，或成交价偏差 >0.5% → paper 只标模拟；
  20 笔样本 CI 很宽，超线先扩校准，不下统计结论。
- PIT 篡改测试任一失败 → 停止评估，先修证据链。
- n_effective 在 26 周窗口上限内 <30 → 报“不判定”，不降门槛。
- process gate PASS 但扣成本净收益为负 → 不扩面。
- 确认窗口出现会改变决策输出的变更 → 重启窗口，旧样本标 mixed。

### 6.1 风险 → 控制（最终口径）

| 风险 | 控制 |
|---|---|
| paper-first 退化成 paper-only | 20 笔 calibration + 保守成交模型 + 报告分栏；差异超线只标模拟 |
| PIT 假象 | context_json 写后不可改；外部引用 content-addressed；重放只读决策包；篡改测试 |
| 用 D16 触发冻结 | D16 只作 process gate；process pilot + 探索期非负候选才冻结 |
| n≥30 伪重复 | n_effective 按股票/日 cluster；同票同日取主决策；cluster bootstrap |
| 成交/成本把模型当事实 | observed_fill_price 与 modeled_slippage 分列；cost_model_version |
| real 归因不可达 | 组合层对账；unlinked_fill 有 owner/账龄/原因；不设 unlinked 比例告警 |
| 双权威 | PaperLedgerV1 是 paper 权威；stock_position 只作 real 快照 |
| 迁移/跨库事务 | 副本演练/回滚/双跑；主库 outbox；durable_delivery 异步幂等 |
| Goodhart | process/evidence/efficacy 三层验收；no_fill_reason 抽样审计 |
| 选择性偏差 | eligible/excluded/no_decision 漏斗 + 敏感性 |
| 过拟合/regime | 冻结 + 独立窗口 + 多重比较校正 + 经济逻辑只作必要非充分 |
| 文档双版本 | 本节唯一口径；旧三版仅附录，不生效 |

### 7. Phase 分支与顺序

**审计分支（当前默认）**：Phase 0–2 即终点，输出探索性监控；没有候选策略就
不建 Phase 3 机器。

**研究分支**：先修信号，产出探索期非负候选，才进入 Phase 3 冻结。

- Phase 0（现在，不冻结）：基线/备份/回链审计；不可变 trigger 设计与篡改测试；
  20 笔校准（总预算 200,000 元、单笔名义上限 20,000 元）；mature 积累率/
  n_effective 估算；D16 只作 schema 门。
- Phase 1（paper 单票）：20 条决策走通 decision → fill/no-fill → lot → outcome；
  paper 写入点接 decision_id；成交模型保守；outcome 按 lot/exit leg。
  - 2026-11-30 生产 schema 副本演练：647 条 `ticket_decision` 迁移成功，
    `output_kind=reference` 647 条，context 不可变 trigger 生效，rollback 通过；
    尚未上生产，等 12-05 周六窗口。
- Phase 2（PIT 与校准）：context_json 逐输入元数据；外部引用不可变；paper-real
  校准报告；real 组合对账 + unlinked owner/账龄；不冻结策略。
- Phase 3（确认，仅研究分支）：冻结政策 + 抽样框；n_effective≥30；主终点
  lot 净 P&L；不足则“不判定”。
- Phase 4（扩面）：闭环稳定后，才扩新规则/来源/板块/L2；不先扩票数。

### 8. 验收分层

1. process gate：写入/回链/未成交原因/事务完整性。
2. evidence gate：PIT 篡改测试、context 重放、paper-real 校准。
3. efficacy gate：扣成本 lot 净 P&L、fill rate、mature 比例、机会成本、n_effective。

任何一层 PASS 不能替代另一层；process PASS 不能写成“策略有效”。

### 9. 文档与实施

- 附录 A/B/C 只作历史记录；实施只按本节。
- 旧 §2.2 DDL 进附录“已撤销设计”；不得按旧表建 snapshot/position_lot。
- paper 成交写入点、`stock_position` 回链列、calibration 标记在 Phase 1 明确到文件。
- 本文档只改方案，不改代码/生产；D16 四列验收口径不变。

## 2026-12-01 第一性原理：负期望拆解与修复顺序

> 本节把“胜率”问题改写为“扣费后期望”问题；不冻结策略，不改变 §7 的
> Phase 分支。数据快照：`ticket_outcome_eval`，`2026-11-30 22:00`，
> `rr_trail3_exploratory`，仅成熟样本。

### 1. 当前事实

- 成熟样本 178；盈利 92；胜率 **51.69%**。
- 平均盈利 **+4.548%**；平均亏损 **-5.754%**；期望 **-0.429%/笔**。
- 打平条件（单独满足其一）：
  - 胜率提到 **55.8%**；或
  - 平均亏损压到 **4.87%**；或
  - 平均盈利提到 **5.75%**。

结论：胜率过半但期望为负；不能把“提高胜率”当唯一目标。

### 2. 负期望集中在 `board_rotation`

| 来源 | n | 胜率 | 平均盈利 | 平均亏损 | 期望 | 止损率 | 止损均值 |
|---|---:|---:|---:|---:|---:|---:|---:|
| board_rotation | 86 | 45.3% | +2.91% | -6.25% | **-2.09%** | 18.6% | -10.21% |
| board_rotation_pm | 68 | 54.4% | +4.97% | -4.91% | **+0.46%** | 5.9% | -7.49% |
| p01_preopen | 13 | 53.8% | +5.62% | -5.94% | **+0.28%** | 15.4% | -8.83% |
| news_catalyst | 11 | 81.8% | +9.08% | -6.68% | **+6.22%** | 9.1% | -7.73% |

- 机械剔除 `board_rotation` 后剩 92 笔，样本内期望 **+1.13%**；
  这是**事后剔除**，不能直接当确认结论，必须 forward paper 验证。
- `p01_preopen`、`news_catalyst` 样本太小；不能因为期望为正就扩面。

### 3. 亏损尾部来自止损，不是止盈

- `trail`：111 笔，胜率 65.77%，平均 +1.33%。
- `time`：44 笔，胜率 43.18%，平均 -0.13%。
- `stop`：23 笔，胜率 0%，平均 -9.51%。

`board_rotation` 贡献 16 笔止损、平均 -10.21%；其 `time` 退出平均 -4.13%。
说明主要是**入场质量差**，不是止盈太早。

静态估算：仅把止损从 -9.5% 收到 -6%，大约只能把整体期望从 -0.43% 拉到
0 附近，且会提高止损频率；**单靠调止损不够**。

### 4. 执行层先修，否则策略数据不可观测

- 2026-12-01 盘中 19 条 `entry_triggered`、`paper_trades=0`。
- 原因：`paper account valuation requires complete fresh qualified quotes`；
  `PAPER_LEDGER_ACCOUNT_BINDING` 已设置时 `main.rs` 不回退 SnapshotPaper。
- 这条链断掉时：
  - 没有 paper fill / no-fill；
  - 没有 decision_id 回链；
  - 没有 outcome；
  - 没有 `PaperBuy` 推送。
- 已提交修复：
  - `4c3ab8516`：二次报价新鲜度检查 5s → 10s 总处理时间；
  - `1eb53dbbf`：失败日志带 `max_age_ms`；
  - `3c2860eb6`：盘前热点明确“仅观察，不追高；不构成买入建议”。
- 生产尚未部署；按收盘后构建/备份/重启流程执行。

### 5. 解决顺序（第一性原理）

1. **先修观测**：paper 成交、decision_id、qty、outcome；没有事实就没有学习。
2. **把负期望来源降级**：`board_rotation` 退出生产触发，只留 shadow/paper；
   `board_rotation_pm >10%`、`p01_preopen >10%`、`news_catalyst` 保留 paper 观察。
3. **止损改为结构失效 + 风险预算**：先定义入场失效条件，再定止损；
   不用固定百分比兜底，不把“收紧止损”当唯一修复。
4. **仓位按 1R 风险预算**：当前 paper 固定 100 股会让高价股主导 P&L；
   必须先补 qty/risk 口径，再做策略比较。
5. **目标函数改为期望与尾部**：每日看期望、止损率、fill rate、time exit 比例、
   平均亏损；胜率只作辅助。
6. **预注册 + 样本外**：下一阶段 paper forward，n≥30/组前不改规则；
   不足则“不判定”，不冻结，不扩面。
7. **真实校准仍最后**：paper 闭环和 paper-real 校准通过前，不启动真实资金。

### 6. 验收边界

- 178 成熟 / 194 未满窗口，当前胜率和期望只覆盖成熟样本。
- 按来源拆分的正期望组样本小，存在选择偏差；`board_rotation` 剔除效应
  只是样本内证据。
- 今天 paper 0 成交，不能计算“当日 paper 胜率”；`paper_performance_snapshot`
  最后更新 2026-09-27，已停更，不能当当前值。
- 真实账户是历史遗留仓位，不是策略胜率。

### 7. 2026-12-07 复核更新

`research.sqlite3` 的 `ticket_outcome_eval` 在 2026-12-06 22:00 已重新评估到 437 条成熟样本，覆盖 2026-10-28~11-27、23 个 day-block：

- 成熟 437；盈利 281；胜率 **64.3%**
- 平均盈利 **+6.546%**；平均亏损 **-4.845%**；期望 **+2.48%/笔**（cost 0.084%）
- 退出分布：trail 307 笔、胜率 75.6%、均值 +3.84%；time 91 笔、53.8%、+2.61%；stop 39 笔、0%、-8.52%
- 来源：news_catalyst 74.9%、board_rotation 55.6%、board_rotation_pm 57.0%、p01_preopen 65.0%

这组数字只覆盖 12-01 之后的追加成熟样本，**不是 confirmatory**：

- 仍是日线近似回测，不是 paper/real 成交；没有盘口队列和滑点
- 11-23~11-27 的强样本贡献很大，23 个 day-block 高度相关
- 12-01 的 178 笔/51.69% 是更早 cutoff 的快照；两组不能混用
- 需要 forward paper 或未触碰 holdout 才能升级为可交易结论

## 附录：已撤销草案（历史记录，不生效）

### 附录 A：2026-11-29 第一版第一性原理草案

> **历史记录**：本节是第一版草案，已被文首最终版取代；其中
> `decision_input_snapshot`、`position_lot`、broker 字段、跨库原子等设计
> 已撤销，只作追溯，不生效。

### 0. 结论与定位

本节不是新增功能，也不是再写一版架构；它回答一个更基础的问题：

> 当前 ticket 方案能否证明“一条决策被执行、被成交、被归因，并从结果中学习”？

答案是：**还没有**。系统能证明“发过提案、写过事件、推送过”，但不能稳定证明
“这笔提案最终有没有成交、成交多少、赚亏多少、为什么”。因此本节把方案的顺序
倒过来：

1. 先建 `decision_id` 主脊：决策 → 订单 → 成交/未成交 → 持仓 → 结果 → 归因；
2. 再补 PIT 输入与证据快照；
3. 再冻结确认性评估；
4. 最后才扩来源、规则和票数。

判断标准不再是“ticket 表有多少行、验收脚本多少 PASS”，而是：
**每条决策是否可执行、可成交、可归因、可重放；没有成交的决策是否记录了原因。**

### 1. 当前缺口（实测，不是推测）

- `ticket_decision` 有 25 列（价格区间、触发位、放弃价、有效期、四列退出参数），
  但没有 `qty` / `position_size`；它能表达“买什么价”，不能表达“买多少”。
- `trades` 561 笔，`signal_id` 非空 **0** 笔；`stock_position` 没有 `decision_id`。
  提案、真实成交、持仓之间没有必填主键。
- 生产 620 条提案、`target_price` 非空 0（截至 11-29，四列真实写入仍待周一）；
  研究库 372 条 / 178 mature；Q3 可用持仓 0 条。系统有大量“决策记录”，
  但没有一条完整闭环到结果。
- 6.8 预注册（11-10 起）之后仍发生 D13–D16 入场/退出改动和 11-28 四列 schema；
  确认窗口的处理不是稳定的，当前样本只能算 exploratory。
- `ticket_event` 的幂等/唯一性已由 D10 部分唯一索引 + `INSERT OR IGNORE` 补上，
  `append_event` 集中在单模块，decision+event 已有事务；剩余缺口是逐输入新鲜度
  元数据和外部引用不可变性，不是“无约束追加”。
- 概念索引、持仓、板块、竞价等输入仍有“当前快照”进入回放；`data_version`
  直到 11-28 才纳入 as_of 根，PIT 并未闭环。

### 2. 最小实体模型

先区分五个实体，禁止再用一个 `ticket.stage` 兼任：

| 实体 | 含义 | 权威表 |
|---|---|---|
| Instrument | 股票 | 现有证券主数据 |
| Ticket | 一只票在一段时间内的问题案卷 | `ticket_lifecycle`（只做案卷） |
| Decision | 某时点的条件决策 | `ticket_decision`（扩展） |
| Order/Fill | 决策对应的最小意图与成交 | 新增 `decision_order`（最小）/ `decision_fill`；paper 成交仍走 PaperLedgerV1 |
| Position/Outcome | 真实或模拟持仓、结果 | 现有 `stock_position`/PaperLedgerV1 补回链；不建 `position_lot` 权威 |

`ticket` 只表达 observing / active / closed；`holding` 不再是 ticket 的权威状态，
持仓由 position 账本推导。这样 Q3、复盘、归因不再靠 `code + 日期` 猜。

### 2.1 `ticket_decision` 扩展（先加列，不重写）

最小新增：

- `qty`：计划数量；为空表示只允许 `Reference`，不得标 `Executable`。
- `output_kind`：`reference` / `executable` / `no_decision`。
- `sizing_model_version`：仓位来源版本（见 F8；不能出现第三套 sizing）。
- `config_hash`：规则配置哈希（与 `rule_version` 分开）。
- `context_schema_version`：context_json 的 schema 版本；不再新增重复的
  `context_hash`，`decision_id` 本身已是内容寻址 ID（见第二轮 Q5）。

`qty` 为空不是“待补”，而是明确的“参考级输出”；这样不会再把“价格区间”
误当成“可执行买价”。

### 2.2 新增表（草案；实施前在副本验证）

```sql
-- 订单意图：一个 decision 可以有多个订单（分批/重试）；不建 OMS
CREATE TABLE decision_order (
  order_id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL,
  side TEXT NOT NULL CHECK (side IN ('buy','sell')),
  qty INTEGER NOT NULL CHECK (qty > 0),
  limit_price REAL,
  valid_until TIMESTAMP,
  terminal_status TEXT NOT NULL,     -- filled/partial/cancelled/rejected/expired/no_fill
  no_fill_reason TEXT,
  created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
);

-- 成交：真实与 paper 分开，但都回链 decision
CREATE TABLE decision_fill (
  fill_id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL,
  order_id TEXT,
  source TEXT NOT NULL CHECK (source IN ('real','paper','calibration')),
  trade_id TEXT,                     -- 真实 trades.id 或 paper_trades.id
  filled_at TIMESTAMP NOT NULL,
  qty INTEGER NOT NULL CHECK (qty > 0),
  price REAL NOT NULL CHECK (price > 0),  -- observed fill price
  fees REAL NOT NULL DEFAULT 0,           -- actual/estimated fees, not slippage
  cost_model_version TEXT,
  modeled_slippage_bps REAL,             -- model output, not observation
  UNIQUE (source, trade_id)
);

-- 结果：按 lot/exit leg 记，允许部分止盈/止损；decision 层做聚合视图
CREATE TABLE decision_outcome (
  outcome_id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('real','paper','calibration')),
  lot_ref TEXT,                      -- PaperLedger lot / position lot ref
  exit_leg INTEGER NOT NULL DEFAULT 1,
  filled_qty INTEGER NOT NULL DEFAULT 0,
  avg_entry REAL,
  exit_kind TEXT,                    -- stop/target/trail/time/no_fill/invalidated/expired
  exit_price REAL,
  exit_at TIMESTAMP,
  gross_pct REAL,
  net_pct REAL,
  fees REAL,
  mfe_pct REAL,
  mae_pct REAL,
  holding_days INTEGER,
  opportunity_cost_pct REAL,         -- 未成交但事后达标的成本
  no_fill_reason TEXT,
  evaluated_at TIMESTAMP,
  data_version TEXT,
  UNIQUE (decision_id, source, lot_ref, exit_leg)
);

-- PIT 元数据：不建新快照表；扩展现有 context_json（见第二轮 Q5）
-- 每个 input 在 context_json 内带 source_at/observed_at/snapshot_ref/health；
-- 外部可变引用（概念索引/板块/持仓快照）另存不可变快照引用，不重复 payload。
```

不建 `position_lot` 权威表；至少在 `stock_position`/PaperLedgerV1 的成交/持仓库上补
`entry_decision_id`、`exit_decision_id`，lot 继续由现有账本推导；否则 Q3 和归因
仍无法闭环。真实快照拆不出的部分标 `unlinked`，不强行拆。

> 本节 schema 是目标形态草案，不是立即执行的 DDL：实施按 D11/D12 在数据库副本
> 验证、备份并保留回滚；不改变 11-30 15:40 的 D16 四列验收口径。

### 3. 状态机与不变量

Decision 状态：

```text
reference
  -> open
  -> triggered
  -> partially_filled / filled
  -> closed
open -> invalidated | expired | superseded
triggered -> no_fill | cancelled
```

Ticket 状态只保留：`observing -> active -> closed`；持仓由 position 推导。

必须由单写者 + 事务强制的不变量：

1. `decision_id` 全局唯一；一个 proposal 只有一个当前状态。
2. 终态不可再转移；`invalidated/expired/superseded` 不得再触发。
3. `triggered` 必须落在 `valid_from..valid_until`。
4. `fill` 必须有对应 `order`；`filled_qty <= order.qty`。
5. 一个真实 `trade_id` 只能链一条 `decision_fill`（或进入 `unlinked_fill` 队列）。
6. 平仓的 lot 必须有 outcome；lot 从现有 PaperLedgerV1/持仓账本推导，不新建权威表。
7. 主库内状态变化在一个事务内写 decision + order/fill + 主库 outbox；事件只是审计，
   不是状态权威。`durable_delivery` 是另一个物理库，跨库只允许异步幂等复制，
   不假装跨库原子事务。

### 4. PIT 与来源健康

- 每个 decision 扩展现有 `context_json`：每个输入带 `source_at/observed_at/
  snapshot_ref/health`；概念、持仓、板块、竞价、公告、财务都按 as-of 记录。
  当前表只能标 `current_snapshot`，不得进回放；不另建 `decision_input_snapshot`。
- 输入缺失就 `unknown`，输出 `reference` 或 `no_decision`；禁止补 0、补价、补映射。
- `data_version` = context_json 输入哈希 + rule_version + config_hash，不再只哈希日线。
- L2 概念索引按“输入源”治理，不按“每次全量”治理：先定新鲜度 SLO（例如开盘前
  必须有一次成功），再决定减池、缓存、增量或并发。38 只串行在 120 秒内只能完成
  13–16 只，是吞吐量不足，不是超时参数问题；失败只允许降级概念关联，不能升级为
  禁掉整个决策。

### 5. 执行与归因

真实账户：

- 本系统没有券商接入；real 数据来自 Windows TDX 导出快照差分，单决策 real 归因
  不可达。real 侧只做组合层对账审计（D8 三方对账），不写“每日导入券商成交”。
- 能确定性匹配到 decision 的快照差分写 `decision_fill(source=real)`；
  匹配不上的进 `unlinked_fill` 队列，带原因/对账状态，不静默按 code+日期猜。
- 未成交也要记录：未触价、失效、到期、用户不执行、资金不足、涨跌停/停牌。

Paper 账户：

- 单独的 `source=paper`，同样走 decision → order → fill → outcome；
- 成交模型要含滑点、费用、成交量/排队约束；只“价格触碰”不算可成交；
- 观察桶独立记账，不占正式仓位/现金。

归因：

- 实际 P&L、机会成本（没买但事后达标）、反事实（买了会怎样）、费用/滑点分开；
- 每条结果必须回链 `decision_id`，否则不进策略评估；
- 只有真实成交或 paper 成交且成熟的样本才算收益；未成交单列原因分布。

### 6. 评估

- 确认性研究冻结 `rule_version + config_hash + universe + 成本/成交模型`；
  窗口内任何改动只进 exploratory 分支，不污染确认样本。
- 样本单位是 decision / position lot，不是 ticket_event。
- 只统计 filled 且 mature 的样本；未成熟、未成交分别报；分母按各自集合。
- 6.8 当前 11-10 起样本已被 D13–D16 改动污染，只能标 `exploratory_mixed`；
  新的确认窗口从冻结日重新计时。
- 成本：佣金/印花/过户/滑点/冲击；研究结论必须带成本与成交假设。
- 多重比较、小样本、日线近似都标探索性；确认性需要预注册方向 + CI + n>=30。

### 7. 输出与风控

- `ReferencePrice`：参考价/区间，带证据状态、数据年龄。
- `ExecutablePrice`：必须有 qty、limit/zone、有效期、执行条件、行情健康；缺一不可。
- `NoPrice`：证据不足，明确说不能给价。
- DataMode 差 → 降级为 Reference 或 NoPrice，不是全局禁掉所有价格建议。
- 风控在仓位/组合层（单笔风险预算、总仓位、相关性），不用全局 Frozen/Unsafe
  否决所有个股决策。

### 8. 实施顺序（最小切片）

**Phase 0：基线（现在，不冻结政策）**

- 现在只做只读基线/备份/回链审计，不改入场/退出；D16 验收通过后的首个交易日
  才进入政策冻结（见第二轮 Q2）。
- 当前 rule_version 标 `legacy_mixed`，仅用于区分历史样本，不作为确认基线。
- 备份/只读副本；记录哪些历史样本不可用于确认。
- 统计并标注 561 笔 trades 中可确定性回链的比例；不能回链的统一 `unlinked`。
- 实测 mature 积累率，估算 n≥30 需要的时间；不足则先扩抽样框，不降门槛。

**Phase 1：决策主脊（1 只票、1 个来源、5–20 条决策）**

- 加 `qty/output_kind/sizing_model_version/config_hash/context_schema_version`；
  建最小 order/fill/outcome；不建 snapshot 表/position_lot。
- 新决策全部走链；先跑通一只票：决策 → 成交/未成交 → lot → 盈亏 → 归因。
- 验收：0 条 paper fill 无 decision；0 条 executable 无 qty；未成交 100% 有原因。

**Phase 2：PIT 与结果**

- 新决策扩 `context_json` 逐输入元数据；概念/持仓/竞价/板块按 as-of；当前快照
  标非 PIT；不建 `decision_input_snapshot`。
- paper 走同一 schema；real 只做组合对账 + unlinked 队列；20–30 条闭环后复核。
- 验收：从 context_json 重跑决策函数得到同一输出；0 个 unknown→0。

**Phase 3：确认性评估**

- 冻结政策 + 预注册抽样框；在抽样框内扩横截面积累 n≥30；窗口内 0 规则变更。
- 只报 filled/mature 的净收益 + 未成交原因 + 机会成本；不足则“不判定”，不降门槛。

**Phase 4：扩面**

- 闭环指标稳定后，才扩新规则、新来源、板块轮动、L2；不把扩抽样框当 Phase 4。

### 9. 验收门（第一性版）

- 0 条 decision 没有 qty 却标 `executable`。
- paper：0 条 fill 没有 `decision_id`；real：0 条 fill 被静默分配，未链上 100% 进
  `unlinked_fill`。
- 0 个 closed lot 没有 outcome；outcome 允许按 exit leg 多行。
- 0 个 unknown 被写成 0/补价。
- 0 条成交使用触发前价格、到期后价格、区间外价格。
- 0 条未成熟样本进入收益。
- 100% 未成交有原因；从 context_json 重跑决策函数 100% 同输出。
- 确认窗口内 0 次规则变更；non-behavioral 修复必须有 byte-identical shadow 证据。
- 报告同时有 filled、mature、no-fill、机会成本，不能只报一个平均收益。

### 10. 非目标

- 不做全量 CQRS/事件溯源、不做通用规则引擎、不让 LLM 定价；
- 不自动下单；
- 不伪造历史成交/持仓，不按 code+日期猜回链；
- 不在闭环建立前继续堆评估脚本、ticket 事件和更多来源；
- 不把“验收 PASS 数”当策略有效性的证据。

### 11. 与 11.9/11.10/11.11 的关系

- 11.9 给出组件（DecisionContext / EntryPolicy / 状态投影 / OutputContract）；
- 11.10 给出证明义务与最小可证伪架构；
- 11.11 给出实施原则；
- 本节补上它们共同缺的**执行主脊**，并调整顺序：先闭环，后评估，再扩面。

本节为历史草案，不生效：没有 decision → fill → position → outcome
的链路这一判断仍成立，但具体表/字段/验收以文首最终版为准。

## 附录 B：第二轮裁决（Q1–Q6，历史记录，不生效）

本节是 Q1–Q6 的历史记录，已被文首最终版取代；只作追溯，不生效。Q7–Q11
（校准、主终点、冻结门、Kill criteria、合并）见最终版。

### Q1 real 侧：对账审计，不是订单回链

- 本系统没有券商接入；real 数据实际是 Windows TDX 导出快照的差分反推
  （`holdings_bridge_sync.rs`、`trade_ledger.rs`），同一票同日多条决策无法靠快照
  确定性区分。
- 因此 real 侧的主脊是**组合层对账审计**，不是单决策成交归因；与 D8 三方对账
  合流。单决策 real 归因明确列为 out of scope，不写成“每日导入券商成交”。
- `unlinked_fill` 是**归因终态**，不是缺陷：必须带原因、对账状态、人工处理标记；
  不允许静默按 code+日期分配。
- 验收门拆开：
  - paper：0 条 fill 无 `decision_id`；
  - real：0 条 fill 被静默分配；未链上的 100% 进 `unlinked_fill` 且有原因/状态；
  - real 组合层 P&L 仍须对账，但不要求每条决策都有 real fill。

### Q2 冻结时机与 bug fix

- 冻结起点：D16 四列验收通过后的首个交易日，**且**通过第三轮的 process pilot
  （20 条 paper 决策走完 decision → fill/no-fill → lot → outcome）与探索期
  非负/短周期证伪条件；D16 单独只算 schema 门，不足以触发冻结。
- 会改变决策输出的都算规则变更，重启确认窗口：入场/退出/选股/仓位/输出合同/
  成本模型/数据定义。
- 纯非行为修复（日志、崩溃、性能）只有同时满足以下两条才允许不重启：
  1. 预登记为 non-behavioral；
  2. shadow 重放对冻结样本输出 byte-identical。
  否则一样重启。这个例外不能事后解释。

### Q3 样本吞吐与 Phase 3/4

- 先实测积累率：eligible decisions/day → fill rate → mature rate → 每个待检验组
  的周产出；用这个估算 n≥30 需要多少周。
- 冻结的是**政策 + 抽样框**（universe 定义）；在预注册 universe 内扩横截面，
  属于功效需求，不算 Phase 4 的“功能扩张”。
- Phase 3 改为“冻结政策下扩样本框、积累 mature 样本”；Phase 4 才是新规则/
  新来源。若窗口上限内仍不足 n≥30，结论只能是“样本不足，不判定”，不能降门槛
  或提前看分组收益。

### Q4 持仓权威：不建 position_lot

- 不新建 `position_lot` 权威表；主路径是给现有持仓/成交补回链：
  - `stock_position` 补 `entry_decision_id` / `exit_decision_id`；
  - paper 成交事件补 `decision_id`；lot 继续由 PaperLedgerV1 的事件溯源 + FIFO
    推导。
- 真实持仓只做组合层对账，不强行拆到单决策；拆不出的标 `unlinked`。
- 现有 PaperLedgerV1 的单写者/事件溯源已经是方案想要的性质，不再造第二套。

### Q5 PIT：扩 context_json，不建新快照表

- 不建 `decision_input_snapshot`；620/620 决策已有 `context_json` 全量 payload，
  再加一张表会双份存 payload。
- 扩展 `context_json`：
  - 每个输入加 `source_at`、`observed_at`、`snapshot_ref/hash`、`health`；
  - 仅对外部可变引用（概念索引、板块成分、持仓快照等）做不可变快照引用；
  - 加大 payload 的 URI/hash 引用，不重复整份内容。
- `decision_id` 已是内容寻址 ID（`td-sha256`），不再加重复 `context_hash`；
  只加 `context_schema_version`。
- 定义 canonicalization：排除 `created_at`、DB 自增 id、推送 id 等非决策字段；
  否则“同一输入”不可复现。若现有 `decision_id` 含 volatile 字段，拆出
  `record_id` 与 `decision_hash`，不沿用旧哈希。
- 主库已有 343 万审计行的容量压力；快照引用必须可清理/可压缩。

### Q6 order 最小化

- 不建 OMS。order 只留：`decision_id`、`side`、`qty`、`limit/zone`、
  `valid_until`、`terminal_status`、`no_fill_reason`。
- 砍掉 `broker_order_id`、`submitted_at`、7 态状态机；paper 侧已有成交事件账本，
  不再建平行订单权威。等真有券商接入再加 broker 字段。
- `fees` 是实际费用；`slippage` 是模型输出，不能同列当事实。用
  `cost_model_version` 引用 11-28 已建的 cost_model 表，分开
  `observed_fill_price` / `modeled_slippage`。

### F4–F9 的文本修正

- F4：删掉“ticket_event best-effort、不变量未强制”的过时描述。D10 的部分唯一
  索引 + `INSERT OR IGNORE`、`append_event` 单模块、decision+event 事务已落地；
  真正缺口是逐输入新鲜度元数据和外部引用不可变性。
- F5：`decision_order` 按 Q6 最小化；不写 broker 字段。
- F6：删除 `position_lot` 新权威；Q4 的回链列是主路径。
- F7：验收门改写：
  - 重放 = 从 `context_json` payload 重跑决策函数 → 同一 decision_id/输出，
    不是“重读快照再哈希”；
  - 事务 = 主库内 decision + order/fill + 主库 outbox 原子；
    `durable_delivery` 是另一个物理库，明确异步、幂等复制，不假装跨库原子。
- F8：补 `sizing_model_version`，明确复用 `position_sizing` 的风险预算为唯一
  权威；paper 若保留 100 股，标为独立实验，不进主脊。
- F9：outcome 按 `lot/exit leg` 记，允许部分止盈/止损；decision 层只做聚合视图。
  样本单位明确：P&L 用 lot，转化率用 decision。MFE/MAE 日线近似标 exploratory，
  有盘中路径才升级。

### 修正后的 Phase 0–4

**Phase 0：基线与校准（不冻结）**

- D16 验收通过后仅进入 process pilot；pilot 通过且探索期非负/短周期证伪条件成立
  才冻结政策（见第三轮）。之前只做只读基线、备份、回链审计、PIT 篡改测试和
  paper-real 校准，不冻结策略。
- 统计 561 笔 trades 可确定性回链比例；不能回链的统一 `unlinked`。
- 实测 mature 积累率，给出 n≥30 的时间估算；不足则先扩抽样框，不降门槛。

**Phase 1：paper 单票闭环**

- 扩展 `ticket_decision` 的 `qty/output_kind/context_schema_version/sizing_model_version`；
  不建新快照表/position_lot。
- 新决策写 context_json 元数据；paper 成交/持仓补 decision_id；order 只留最小意图。
- 先跑通一只票 5–20 条决策：决策 → 成交/未成交 → lot → 盈亏 → 归因。

**Phase 2：PIT 与 paper 结果**

- 外部可变引用做不可变快照；概念/持仓/竞价/板块按 as-of；当前快照标非 PIT。
- paper 走同一 decision_id 主脊；真实侧只做组合对账 + unlinked 队列。
- 验收：从 context_json 重跑决策函数得到同一输出；0 个 unknown→0。

**Phase 3：确认性评估**

- 冻结政策 + 预注册抽样框；扩横截面积累 n≥30；窗口内 0 规则变更。
- 只报 filled/mature 净收益 + 未成交原因 + 机会成本；不足则“不判定”。

**Phase 4：扩面**

- 闭环指标稳定后，才扩新规则、新来源、板块轮动、L2。

### 修正后的验收门

- paper：0 条 fill 无 `decision_id`；real：0 条 fill 被静默分配，未链上 100% 进
  `unlinked_fill`。
- 0 条 decision 没有 qty 却标 `executable`。
- 0 个 closed lot 没有 outcome；outcome 允许按 exit leg 多行。
- 0 个 unknown 被写成 0/补价。
- 0 条成交使用触发前价格、到期后价格、区间外价格。
- 0 条未成熟样本进入收益。
- 100% 未成交有原因；从 context_json 重跑决策函数 100% 同输出。
- 主库事务不跨 `durable_delivery`；跨库只允许异步幂等复制。
- 确认窗口内 0 次会改变决策输出的规则变更；non-behavioral 修复必须有
  byte-identical shadow 证据。
- 报告同时有 filled、mature、no-fill、机会成本，不能只报平均收益。

### 一句话

Q1–Q6 全部接受：real 侧降为对账审计，paper-first；不建 OMS、不建快照表、
不建 position_lot；主脊改为“最小意图 + 现有账本回链 + context_json 元数据”；
冻结从 D16 通过后起算，确认窗口内只扩抽样框，不扩规则。

## 附录 C：第三轮对抗式审查（R1–R12，历史记录，不生效）

> 历史记录，已被文首最终版取代；只作追溯。最终版的 R1/R6 已改为组合层口径，
> 校准、Q7–Q11、Kill criteria 数字以最终版为准。

### 0. 审查结论

方案目前最大的风险不是“功能没做完”，而是：

> 闭环看起来成立，但证据仍然不可信。

具体表现为三条假闭环：

1. paper 闭环被当成 real 闭环；
2. context_json 写了元数据，但输入仍可变、重放仍读当前库；
3. 用 D16 的 schema PASS 当作策略可冻结的证据。

三条都必须拆开验证，否则文档越完整，错误越自信。

### 1. 三条真理线（不可混）

| 线 | 权威 | 能证明什么 | 不能证明什么 |
|---|---|---|---|
| real | Windows/TDX 导出快照 + 组合层对账 | 现金/持仓/总 P&L 是否对得上 | 单决策归因、成交概率 |
| paper | PaperLedgerV1 事件溯源 + 保守成交模型 | 策略在模拟约束下的表现 | 真实可执行性、真实滑点 |
| research | 不可变 decision 包 + lot/exit outcome | 决策→成交/未成交→结果的因果链 | real 盈亏、未来收益 |

报告必须分栏；任何一栏都不能替代另一栏。

### 2. P0 风险（会让结论失效）

R1 · paper-first 变成 paper-only
- 触发信号：paper fill rate 远高于 real；paper 收益好但真实账户不跟；unlinked 比例持续上升；paper 成交价总在区间边界。
- 后果：系统只在模拟里盈利，真实证据永远缺失。
- 控制：20 条 paper-real 校准；paper 成交模型含涨跌停/停牌/成交量/排队/滑点；报告分栏；差异超阈值时 paper 结论只标“模拟”。

R2 · PIT 假象
- 触发信号：改当前概念/持仓/行情后旧 decision 重放结果变化；context_json 更新后 decision_id 不变；重放脚本仍读当前 stock_daily。
- 后果：审计变成“用今天解释昨天”。
- 控制：context_json 写后不可改；外部可变引用存内容寻址文件；重放只读 decision 包；加篡改测试。

R3 · 用 D16 触发冻结
- 触发信号：D16 PASS 但 paper 0 fills；三臂影子仍全负；冻结日期被反复推迟。
- 后果：冻结一个未验证/负期望策略，确认性研究只是精确确认亏损。
- 控制：D16 只进 process pilot；pilot 20 条闭环 + 探索期非负或短周期证伪条件；否则不冻结。

R4 · n≥30 的伪重复
- 触发信号：n=30 但只来自 3 只票/5 个交易日；n_effective 远小于 n；CI 异常窄。
- 后果：统计显著来自同一事件重复计数。
- 控制：同票同日只取主决策或聚类；n_effective = 独立 cluster 数；cluster bootstrap；报告 n 与 n_effective。

### 3. P1 风险（会让系统有闭环但不可运营）

R5 · 成交/成本把模型当事实
- `fees` 与 `slippage` 分列；`observed_fill_price` 与 `modeled_slippage` 分开；挂 `cost_model_version`；paper 100 股硬编码标为独立实验。

R6 · unlinked 垃圾场
- 必须有 owner、账龄、原因、每周对账；unlinked 比例超预注册阈值就停止宣称 real 已对账；组合层 P&L 必须闭合。

R7 · stock_position 与 PaperLedger 双权威
- PaperLedgerV1 是 paper 权威；`stock_position` 只是 real 快照，不写派生 lot；回链列只在能确定性匹配时填；outcome 按 lot/exit leg。

R8 · 迁移/部署/跨库事务
- 副本演练、备份、回滚、双跑；盘中不改 schema；主库 outbox 明确消费者/重试；durable_delivery 异步幂等，不假装跨库原子。

### 4. P2 风险（会让验收绿但没用）

R9 · Goodhart
- “0 fill 无 decision / 0 unknown / 100% no_fill 原因”都可刷；必须抽样审计原因真实性，unknown 与 no_decision 分开统计。

R10 · 选择性偏差
- 只评估数据完整的决策会高估；报告 eligible/excluded/no_decision 漏斗和敏感性。

R11 · 过拟合/regime
- D13–D16 同段行情、6.8 已偷看、多桶多退出；确认性冻结 + 独立窗口 + 多重比较校正 + 经济逻辑 + kill criteria。

R12 · 文档双版本
- 第一性原理草案、Q1–Q6 裁决、第三轮并存，实现者可能照旧表建 snapshot/position_lot；最终必须合并成单一版本，旧设计只放“已撤销”附录。

### 5. 解决原则 → 具体动作

#### 5.1 决策包不可变（解决 R2）

```sql
CREATE TRIGGER decision_context_immutable
BEFORE UPDATE OF context_json ON ticket_decision
BEGIN
  SELECT RAISE(ABORT, 'context_json immutable');
END;
```

- 修正不 UPDATE 旧行，插入新 decision + `supersedes`；旧行保留。
- 外部可变引用（概念/板块/持仓/竞价）存 `snapshot_ref = <path/sha256>`；
  决策包只存 hash；重放只读文件，不读当前库。
- `decision_id` canonical JSON 哈希，排除 `created_at`、DB id、推送 id；
  加 `context_schema_version`；若旧 ID 含波动字段，拆 `record_id`/`decision_hash`。
- 篡改测试：改当前表，旧重放不变；改决策包，hash 校验失败。

#### 5.2 paper 可校准（解决 R1/R5）

- 20 条用户真实执行/手动确认的决策，记录实际成交价、数量、费用、未成交原因。
- 对比 paper 成交率、价格偏差、滑点、未成交原因；差异超阈值 → paper 只算模拟。
- paper 成交模型：涨跌停/停牌不成交、按可成交量/排队、显式滑点；不能价格触碰即成交。
- 报告分 paper / real 组合两栏。

#### 5.3 冻结有过程试点（解决 R3）

- D16 PASS → process pilot（20 条 paper 闭环），不是直接冻结。
- pilot 通过标准：链路完整、未成交原因真实、PIT 重放通过、lot/outcome 对账通过。
- 策略侧：探索期非负，或有明确经济逻辑；三臂影子全负时不冻结负期望策略；
  若要做证伪，设短周期和 kill criteria，不占用 3–6 个月确认窗口。
- 冻结包：rule_version/config_hash/universe/cost_model/code commit；行为变更重启。

#### 5.4 样本按 cluster（解决 R4/R11）

- 转化率单位 decision；P&L 单位 lot/exit leg；同票同日取主决策或聚类。
- n_effective = 独立股票/日 cluster 数；目标 n_effective≥30，不是行数。
- 先算 eligible/day → fill → mature → cluster/week；不足就扩预注册抽样框或“不判定”。
- 主要终点只留 D+1 净收益；其余 exploratory；多重比较校正；cluster bootstrap。

#### 5.5 验收分层（解决 R9）

1. process gate：写入/回链/未成交原因/事务完整性；
2. evidence gate：PIT 篡改测试、context 重放、paper-real 校准；
3. efficacy gate：扣成本净收益、fill rate、mature 比例、机会成本、n_effective。

任何一层 PASS 不能替代另一层；process PASS 不能写成“策略有效”。

### 6. 立即执行（Phase 0，不冻结）

1. 先做只读基线/备份/回链审计；统计 561 笔 trades 可确定性回链比例。
2. 写不可变 trigger 设计 + 篡改测试；不先建新表。
3. 做 20 条 paper-real 校准（可先手工记录），算 paper/real 差异。
4. 算 mature 积累率与 n_effective，给 n≥30 的时间估算。
5. 文档合并为单一最终版；旧设计进“已撤销”附录。
6. D16 仍按原计划验证四列，但只作为 process gate。

### 7. Kill criteria（预注册，超线即停/降级）

- real unlinked 比例超阈值且无下降趋势 → 停止宣称 real 对账。
- paper-real 成交率/价格差异超阈值 → paper 只算模拟，不进生产结论。
- PIT 篡改测试失败 → 停止评估，先修证据链。
- n_effective 在窗口上限内不足 → 报“不判定”，不降门槛。
- process gate PASS 但扣成本净收益为负 → 不扩面；先改策略或停用。
- 确认窗口内出现会改变决策输出的变更 → 重启窗口，旧样本标 mixed。

### 8. 一句话

先让决策包不可变、paper 可校准、冻结有过程试点、样本按 cluster 算；
这四件事不做，闭环越完整，越容易把 paper 的假象当成 real 的事实。
