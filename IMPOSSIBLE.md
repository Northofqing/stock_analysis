# IMPOSSIBLE / 已止损方案

## 2026-12-04：今天收盘前完整 ticket 方案上线

- 状态：不可行，已止损；改为 12-05 周六 schema + 12-07 部署 Phase 1。
- 证据：
  - 2026-12-04 09:22 RealtimeQuotes 仍 unavailable，paper risk context 报 BR-134；
    paper_trades 最后成交 11-26，当天 0 笔。
  - 20 笔真实校准 0/20；trades 里 source=calibration 0 条；Q7 需要真实下单。
  - 现在是交易日盘中，不能改 schema/重启生产；迁移只能收盘后。
  - 确认窗口按交易日算，最早 20 个交易日，不是当天能压缩的。
- 结论：不是工程排期问题；是数据源、真实成交样本和交易日历约束。任何“今天收盘完整上线”的承诺都会伪造验证。
- 可复现：`sqlite3` 查 `paper_trades`、`trades`、`research.sqlite3`；日志 `monitor-manual-20261203e.log`。

## 2026-12-05：r2 binary 直接装运行根

- 状态：已止损并回滚。
- 现象：启动日志 `bound root ... path=/Users/zhangzhen/Desktop/Quant/stock_analysis`，
  binary 用了仓库根，不是运行根。
- 原因：`cargo build --release` 未设置 `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT`；
  r2 的 build root 是仓库根。
- 修复：停 r2（PID 8714）→ 恢复旧 binary → 用
  `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=/Users/zhangzhen/.local/share/stock-analysis-runtime`
  重建 r3 → 启动后先看 `bound root` 再继续。
- 可复现：检查 `logs/monitor-phase1-20261205.log` 第一行，或
  `strings target/release/monitor | grep stock-analysis-runtime`。

## 2026-12-06：paper_trades 加 decision_id

- 状态：已止损并 repair。
- 现象：r3 启动后 `paper ledger integrity failure: paper book owner or fee namespace ...`；
  paper candidate recovery 被阻塞。
- 原因：`paper_snapshot_activation` 的 `source_objects_on` 精确比较
  `paper_trades` 的 `sqlite_master.sql`；`ALTER TABLE paper_trades ADD COLUMN decision_id`
  改变该 SQL，触发 CatalogMismatch。
- 修复：撤销列/索引；新建 `paper_trade_decision(plan_id, decision_id)` 侧表；
  迁移/回滚/代码/测试同步改；生产 repair 后源目录与迁移前 27/27 对象一致。
- 可复现：对生产库比较 `sqlite_master` 中 `paper_trades` 的 SQL 与
  `data/backup/stock_analysis-20261204-2305-pre-phase1.db`。

## 2026-12-04：社保资金流 8 期面板（2024Q4–2026Q3，7 cohort）

### 1. 聚合列表 HOLDCHA buy/sell

- 假设：东财股票级汇总 `HOLDCHA`（增仓/新进 vs 减仓）可作为买入信号。
- 结果：5 日 buy-sell 均值 -0.10%，cluster t=-0.66；10 日 +0.10%（t=0.31）；20 日 +0.21%（t=0.54）。
- 证据：`scripts/sec_holders/panel_quick.py` 输出。
- 结论：聚合口径把组合差异抹平，失败。

### 2. 20 日买入持有“社保增持”

- 假设：可识别社保增持组持有 20 日可跑赢。
- 结果：Q3 2026 单季度增持组绝对 -6.55%，异常 +0.84%（t=1.06）；减仓组异常 +0.91%；两组差 -0.07pp（t=-0.05）。
- 证据：`docs/research/sec_holders/2026Q3-social-security-pit-report.md` 第 6 节；`data/sec_holders/event_study.csv`。
- 结论：20 日多头无 alpha；市场 beta 主导。

### 3. multi_inc（≥2 家社保组合连续加仓）

- 假设：多家组合连续加仓是更强的“聪明钱”信号。
- 结果：5 日 +0.16%（cluster t=0.39）；10 日 +0.10%（0.15）；20 日 -1.39%（-1.24）。
- 证据：`data/sec_holders/panel_event_stats.csv`。
- 结论：真正连续加仓没有正超额；不要用“加仓”叙事。

### 4. top5（头部组合参与）

- 假设：一一四/一零三/一一三/一一八/四一三参与的新进/加仓更强。
- 结果：5 日 +0.07%（t=0.17）；10 日 +0.10%（0.37）；20 日 +0.07%（0.03）。
- 证据：同上。
- 结论：头部组合单独不构成信号。

### 5. pure_inc（单组合 matched 增持）

- 假设：单个组合的连续增持可跟随。
- 结果：5 日 -0.16%（t=-0.89）；10 日 -0.34%（-1.84）；20 日 -0.57%（-1.32）。
- 证据：同上。
- 结论：单组合增持是噪声/反向，失败。

### 6. 单组合 new_visible

- 假设：任一社保组合新进前十即可买入。
- 结果：Q3 2026 组合明细 746 行中 new_visible 244 行（32.7%）；59 个案例 Q3 持股 ≤ Q2 第 10 名门槛，属于“挤入”而非买入。
- 证据：`docs/research/sec_holders/2026Q3-social-security-pit-report.md` 第 7.3 节；`multi_new_check.py`。
- 结论：单组合新进不可用；必须 ≥2 家且过门槛。

### 7. 20 日 multi_new

- 假设：多组合新进可持有 20 日。
- 结果：multi_new 20 日异常 +1.08%，cluster t=0.71；genuine 20 日 +1.92%，t=1.25。
- 证据：`panel_event_stats.csv`。
- 结论：20 日衰减，不做 20 日持有。

### 8. 公募基金 Q3 对照

- 假设：东财基金持仓汇总可作为 Q3 同业基准。
- 结果：Q3 覆盖 705 只 vs Q2 758 只；Q3 市值 9,017 亿 vs Q2 19,456 亿；总股数 -49%；大票基金数 -32%~-41%。
- 证据：`scripts/sec_holders/analyze_peers.py` 覆盖诊断；`data/sec_holders/peer_comparison.csv`。
- 结论：Q3 基金数据不完整，不能当流量基准；已改用保险+QFII 并标注覆盖。

### 9. 宽口径 buy_id 单独 long

- 假设：净区间为正的股票可直接 long。
- 结果：5 日异常 +0.37%（cluster t=4.36），但中位 -0.02%、胜率 49.4%；收益靠右尾。
- 证据：`panel_event_stats.csv`。
- 结论：buy_id 是 long-short/avoid 信号；long-only 应使用 multi_new_genuine。

### 10. 日历时间 long-only 组合 vs 中证 500

- 假设：cohort 最后披露日 +1 等权买入 multi_new_genuine，持有 5/10 日，可跑赢中证 500。
- 结果：5 日净 +1.31%（累计 +9.25%，胜率 71.4%），但净超额 -1.07%；10 日净 +0.21%（累计 +1.35%，胜率 57.1%），净超额 -4.65%。
- 证据：`scripts/sec_holders/calendar_backtest.py`、`data/sec_holders/calendar_backtest.csv`。
- 结论：绝对收益为正，但跑输可投资基准；long-only standalone 失败。

### 11. 事件时间 long-only vs 中证 500

- 假设：个股 UPDATE_DATE 次日入场，持有 5/10 日，扣 0.21% 成本后可跑赢中证 500。
- 结果：genuine 5 日 +2.35% vs 中证 500 +1.48%，净超额 +0.66%，胜率 48.4%；10 日 +3.54% vs +3.13%，净超额 +0.19%，胜率 44.0%。
- 对中证 1000：5 日 +3.09%、10 日 +3.82%，但 2026Q2 日历组合对中证 1000 单期 -13.0%，是小盘 beta 而非稳定 alpha。
- 证据：`scripts/sec_holders/event_time_index.py`。
- 结论：研究基准（行业×规模）+1.58% 不能当作可实现收益；long-only 不成立。

### 12. long-only overlay（all_social / ex_sell / buy_count）

- 假设：在全部社保持股中剔除 sell_id，或只买 buy_count，可改善 long-only 相对中证 500 的表现。
- 结果：5 日净超额 all_social -1.29%、ex_sell -1.34%、buy_count -1.31%；没有一个跑赢中证 500，剔除 sell_id 也没有改善。
- 证据：`calendar_backtest.csv` 对应信号。
- 结论：long-only overlay 失败；只有 buy_id/sell_id 的 long-short 价差保留，但需要融券。

### 13. 五年（2021Q4–2026Q3）跟披露 long-only

- 假设：跟随社保/基本养老/养老金产品的可见买卖点，长期可跑赢中证 500。
- 结果：5,710 个往返，平均净 +1.07%、中位 -4.42%、胜率 41.8%；净超额 -1.82%、中位 -4.99%、超额胜率 40.7%。
- 分类型：社保 -2.07%、基本养老 -2.69%、养老金产品 +2.15%（但中位 -2.08%、胜率 44.2%，均值靠少数大赢家）。
- 账户持续性：训练期 top 20% 账户测试期平均超额 +1.15%、中位 -1.58%、胜率 45.7%；bottom -0.18%。
- 结论：全账户/养老金产品/选账户都不足以做独立 long-only 策略；只有 5 日 buy_id/sell_id long-short 仍活，但需融券。
- 证据：`docs/research/sec_holders/account-flow-5y-report.md`、`account_roundtrips.csv`、`account_persistence.csv`。

## 数据口径缺口：养老金未纳入（2026-12-04）

- 当前 `holder_raw` 5,984 行、89 个名称，全部是社保基金组合；基本养老保险基金 0 行、养老金产品 0 行。
- 2026Q3 前十大：126 只票含基本养老（43 个名称）、80 只含养老金产品（30 个名称）、34 只养老金-only。
- 合并 genuine 诊断计数约 207，社保-only 约 93；漏掉一半以上。
- 合并 long-only 没有变好：合并组 5 日净超额 -0.25%、10 日 -0.81%；养老金-only 5 日 -0.84%、10 日 -1.48%；社保-only 仍最强但 10 日仅 +0.02%。
- 若题目要改成“社保+养老金”，必须重建数据层（`type=3` + `type=7` 明细、养老金-only 股票池），不能给当前 `holder_raw` 直接改标签。
- 证据：`scripts/sec_holders/pension_check.py`、`pension_event.py`；报告第 12 节。

## 未决验证缺口（不是失败）

- CAR(0,60)：截至 2026-12-04 窗口未走完。
- 巨潮 PDF 20 只逐字段核对：未做；Gate A 文档已写。
- 个股级 `UPDATE_DATE` 次日开盘回测：日历回测当前用 cohort 最后披露日 + 1，待补。
- 2021Q4–2024Q3 历史扩展：未抓；当前 7 cohort，样本 91 个 genuine。
- 容量/冲击成本：未按实际资金规模测算。

## 2026-12-13：用 `DurableDeliveryCoordinator::open` 跑生产离线工具（已止损）

- 状态：已止损并完全回滚；冷却头已解锁，monitor 已恢复。
- 现象：`resolve_stale_uncertain --apply` 报
  `decision c03314d5803704bc... is not found`；改用带生产根重编的 binary 后
  apply 成功，但紧接着新 monitor 启动失败：
  `retained monitor requires an existing Schema9 store, got 14`。
- 原因：`CoordinatorConfig::production` + `DurableDeliveryCoordinator::open()`
  走的是**非** `monitor_schema9` 路径，`open` 会执行 DDL 迁移，把生产
  durable 库从 `user_version=9` 升到 `SCHEMA_VERSION=14`。而 monitor 只能用
  `open_existing_monitor_schema9`，要求精确 Schema9 catalog。
- 回滚：9→14 是纯增量（新增 18 张 g5b_*/p05_* 表 + 3 个挂在
  `delivery_decisions` 上的触发器，新表 0 行），所以恢复 = DROP 这 18 表 +
  DROP 3 触发器 + `PRAGMA user_version=9`。恢复后用
  `contracts/durable_monitor_v9/schema.sql` 建参照库逐对象比对，
  catalog 完全一致（10804 条 delivery_decisions 无损）。备份留在
  `data/durable_delivery.sqlite3.pre-schema9-restore-20261213-031657`。
- 结论：任何碰生产 durable 库的离线工具都必须用
  `open_existing_monitor_schema9`；`open()` 只适合全新/测试库。以后新增运维
  bin 前先确认这一点，否则一次 apply 就能让 monitor 起不来。
- 可复现：`sqlite3 data/durable_delivery.sqlite3 'PRAGMA user_version'`；
  日志 `monitor-manual.log` 里那条 `retained monitor requires an existing
  Schema9 store, got 14`。

## 2026-12-14　Ticket 执行与验收中已淘汰的方案

- 只按完整记录数验收会产生误判。基线 `ba4746903` 在内存库里把 20 次
  取价失败算作通过。同一批输入在修复后得到 `complete=20`、`evaluated=0`、
  `passed=false`。运行
  `python3 -B -m unittest scripts.tests.test_ticket_paper_pilot.TicketPilot.test_quote_failures_are_traceable_but_cannot_pass_the_pilot`
  可检查这一条件。测试数据不进入生产样本。
- 不直接把触发价当作执行报价。`TriggerHit` 没有保留行情源时间和当日价带。
  用 `git show ba4746903:src/monitor/ticket_entry_trigger.rs` 检查字段即可复核。
  触发价仍是买入限价。执行时单独取得可核验的行情。
- 不对整批服务中断逐票重试。在 `e6f383df6` 的 `TicketQuotes::new` 中，
  批量失败会被转换为空表。断网测试会在第一笔单票请求触发
  `outage fan-out`。网关标记可重试时，整批最多再取一次。
  整批仍然失败就保留错误，仅局部异常走独立取价。
  运行 `cargo test --lib broker::ticket::tests` 可验证中断、时间边界和调用次数。
  50 票中 1 票过时的受控测试记录了逐票 50 次、批量加刷新 2 次。
  这里只统计行情接口调用，不推断线上耗时、价带请求数或成交改善。
- 不能把 5 秒超时全部归因于上游。12 月 14 日 09:35 至 09:51 的 7 次
  过期拒单，行情完成审计时已过去 3,649 至 4,850 毫秒，距拒单还有
  438 至 4,386 毫秒。复核时按 `src/data_gateway/review.rs` 的
  `acquisition_request_hash` 计算 `RealtimeMarketQuotes` 单票请求哈希，
  取拒单前最近的同哈希成功记录，比较 `data_acquisition_audit.source_at`、
  `created_at` 和 `ticket_paper_intent.updated_at`。7 条记录的首尾时差与
  拒单原因内的 `age_ms` 相差不超过 1 毫秒。没有逐段耗时，无法继续拆分价带查询和本地处理。
- 仅在开盘补刷账户指标无法保证盘中持续可用。生产日志在 10:14 至 10:42
  多次出现 `paper account valuation requires complete fresh qualified quotes`。
  10:41:55 的 `max_age_ms=16137` 超过 10 秒。旧版先读持仓、再取价，
  随后重放账本和归因记录，最后再读一次版本。取价提前消耗了时间预算。
  当前先读取带归因的持仓视图，按去重代码批量取价，取价后复核版本和事件哈希，
  最后再做 10 秒检查。用 `cargo test --lib paper_ledger_runtime::account_metrics_tests`
  检查缺价、并发变更和时间限制。线上等待是否缩短仍需部署后验证。

## 2026-12-14　等待账户恢复后才处理 Ticket 过期

- 生产旧版一条意图于北京时间 10:23:39 创建，13:15:24 因行情已过
  5,389 毫秒而拒绝。创建到终态相差 10,304,589 毫秒，包含午休。
  在只读库中查 `ticket_paper_intent`，按 `created_at` 的 UTC 时间
  `2026-12-14T02:23:39` 前缀筛选，可核对时间和原因。当天 13:21
  的同一快照有 20 条完整记录、8 次报价失败、12 次有效评估、0 次成交。
  基线 `ba4746903` 的验收脚本返回通过，`78519eefd` 返回未通过。
- `78519eefd` 已在领取前拒绝跨时段执行，但只靠执行入口或按
  `valid_until` 日期扫描，账户指标缺失时中午不会写过期回执。
  测试把未到日期的意图推进到 11:30，原日期扫描没有触发回执。
  第一版逐条过期在一条回执写入失败后提前返回，导致两条都留在队列。
  现在逐条保留失败原因，其余条目照常处理，已提交订单保留原状态。
  用 `cargo test --lib decision::ticket_paper_execution::tests`
  复核回执故障、午后重启和收盘边界。实际清理时机取决于监控恢复循环
  和账本绑定可用性，不能把 30 秒调度间隔当成最大处理延迟。
- 20 次有效限价拒绝可以满足流程样本条件，仍没有成交证据。
  严格核查使用 `scripts/ticket_paper_pilot.py` 的 `--require-fill`。
  用 `python3 -B -m unittest scripts.tests.test_ticket_paper_pilot`
  复核零成交、关联错误和有效成交，测试库与生产库隔离。

## 2026-12-14　主推送量价不能假定为上一交易日

- 在提交 `0fcea2df3` 上，`volume_description` 会把正常标签渲染为“量价 量价正常”。
  `920396` 在 12 月 11 日竞价正文里被标作“上一交易日”，但在当次只读行情快照中，
  12 月 11 日之前最近的有效日线是 12 月 9 日。12 月 14 日的 4 条异动说明也只取到这根。
  用下列查询核对。缺表外证据，不能推断是停牌还是上游漏数。

```sql
SELECT code, max(date) FROM stock_daily
WHERE code IN ('920396', '920403') AND date < '2026-12-11' AND close > 0
GROUP BY code;
```

- 仅检查旧版审计的退出码会遗漏中文紧邻指标名的情况。
  在该提交上，`find_flags('站上MA20均线，RSI6超买')` 返回空列表。
  现在用 `python3 -B -m unittest scripts.tests.test_audit_push_tech_caliber`
  检查中文、不同周期、非交易日、盘中误用当日日线和零样本。
- 仅有涨跌幅缺失不能断言涨停状态未知。有精确涨停价且明确未涨停时，
  旧标签“涨停判定缺失”与 `limit_up_known=true` 冲突。
  用 `cargo test --lib monitor::ticket_card::tests` 复核精确价、两个量比的分母、除权日和日期上界。
  未复权标注不等于完成复权。只读库的 `corporate_action` 最新生效日为 2026-10-23，
  据此无法排除之后发生的公司行动。

## 2026-12-14　参考价和突破位混用

12 月 11 日和 14 日的两次日志抽样中，69 条突破确认有 14 条给两个不同价位都标了“触发位”。
用代码和事件日期关联 `ticket_event` 与 `ticket_decision`，核验时还要求
`occurrence_identity=decision_id` 且原摘要与日志一致。以 12 月 14 日的 000030 为例，
旧正文同时显示“站上触发位 4.08”和“触发位 3.44”。3.44 是提案区间两端重合时的参考价。
提案保存的突破位是 3.71，盘中按触发日之前最近的最高价 4.08 判断。

旧竞价文案也会比较提案突破位却展示区间下沿。抽样 277 条有提案的竞价记录，
其中 31 条突破提案的单点参考价与比较值不同，13 条的两个值分处竞价两侧。
在 `0fcea2df3` 中检查 `plan_note_on` 的 `zero_width` 分支可复现。
现用 `auction_compares_and_displays_the_same_proposal_level` 和
`zero_width_range_renders_trigger_not_degenerate` 核对比较值和展示值。
保留已有价格判据、终态、告警去重分组及成交核验逻辑。
