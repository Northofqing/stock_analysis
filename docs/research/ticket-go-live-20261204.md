# Ticket Phase 1 落地跟踪（2026-12-04 起）

目标：12-11 收盘前完成 Phase 1 功能上线；不把完整方案混进本文件。
最终口径仍以 `docs/ticket-lifecycle-plan.md` 的「2026-11-29 最终版」为准。

## 范围

本文件只跟踪 Phase 1 纵向切片：

1. schema：`ticket_decision` 决策合同列、`paper_trade_decision` 回链侧表、
   `stock_position.entry/exit_decision_id`、`decision_outcome`、`context_json` 不可变 trigger。
   `paper_trades` 是 PaperLedgerV1 冻结源目录，不能加 `decision_id` 列。
2. 新决策写 `qty/output_kind/sizing_model_version/context_schema_version/config_hash`。
3. ticket 来源的 paper 成交写 `decision_id`；匹配不上写 NULL + 原因，不按 code+日期猜。
4. `decision_outcome` 写入买入腿；卖出/exit leg 下一周补。
5. 20 条带 `decision_id` 的 paper 尝试 + 12-11 验收报告。
6. 200k 校准第一档启动（目标 12-11 前 5 笔，12-18 完成 20 笔）。

明确不做：完整方案确认、三 sleeve 组合、资金放大、全量 PIT/证据包。

## 已定口径

- 决策→paper 关联：先按 `ticket_decision.proposal_status='triggered'` +
  `code` + `as_of <= 成交日` + `valid_until` 未过期做精确查询；
  唯一匹配才写 `decision_id`，多义/无匹配写 NULL 并记原因。不引入新 OMS。
  这是 Phase 1 的临时口径：比 code+日期猜严格，但不是 source-level identity；
  验收必须统计 unlinked/ambiguous，下一批把 decision_id 从推送生产者透传。
- `output_kind` 提案阶段统一 `reference`；没有成交证据前不写 `executable`。
- `qty` 用 `position_sizing::plan_shares`，总资产来自
  `user_account_summary`/`real_account_snapshot`；拿不到就 NULL + `missing_fields`。
- `config_hash` 先不伪造：没有确定来源时写 NULL + `missing_fields`，
  等配置哈希口径定了再补。

## Gate 与验收命令

| Gate | 内容 | 验收命令/证据 | 状态 |
|---|---|---|---|
| G0 | 备份 + 副本迁移 | 备份文件、`integrity_check`、副本 `PRAGMA table_info` | 生产已迁移（2026-12-04 23:22）；备份 7.2GB，integrity ok |
| G1 | 决策合同列写入 | `cargo test --lib ticket_decision`；12-07 后查生产新行 | 19 项测试通过；12-08 已出现 qty 非空 12 行、context_schema_version=2 13 行，新 writer 生产验证通过 |
| G2 | paper decision link | `sqlite3` 查 `paper_trade_decision.plan_id/decision_id` | 09:37 已有 2 条真实 paper 链接；plan_id 短/全前缀缺陷已修，links/trades JOIN 2/2；未满 20 |
| G3 | decision_outcome | `sqlite3` 查买入/卖出腿行数、字段完整 | 成本列已迁（23 列）；2 条买入腿已回填 observed fill/version；r7 已接卖出腿 `persist_sell_exit_outcome`，22/22 paper_sell 测试通过；**真实 effective lot→decision 的 exit 仍等第一笔 paper 卖出** |
| G4 | 20 条 paper 尝试 | 12-11 报告：coverage/fill/no-fill/outcome | 12-07/08 共 11 笔（7 Filled/4 NotFilled），其中 2 笔链接到 triggered decision；未满 20 |
| G5 | 校准第一档 | `trades.source='calibration'` 计数 + manifest | 未开始 |

## 当前阻塞

- 生产 schema 已于 2026-12-04 23:22 迁移；周六 12-05 不再需要迁移窗口。
- RealtimeQuotes：2026-12-04 09:22 曾 unavailable；r4 在 2026-12-06 周日日志为
  `pending_live_window ... session=Closed`（不是 provider 失败）。paper risk context
  仍报 BR-134，必须等 12-07 09:15 开盘后复核；没有行情就没有 paper 成交，G2/G4 不能验收。
- 发布基线：工作区 16 个 modified（含 grpc_client），方案记录两个 B7 测试失败。
  需要先隔离，保证 release 只带本次 ticket/paper 改动。
- 编译环境：原 protoc 35.0 依赖 abseil 2601，机器上只有 2608，protoc 无法启动；
  已用 `brew install protobuf` 装 36.2 修复。新 protoc 会重新生成 gRPC 代码，
  release 前必须跑 LocalBridgeV1/ExternalV1 合同测试，不能只看 `cargo check`。
- 生产 monitor：r4 是手工进程（PID 40976，2026-12-06 19:26 起），不是 launchd。
  `com.stockanalysis.monitor.plist` 存在且 KeepAlive=true，但 Hermes 网关禁止
  `launchctl bootstrap`；需在网关外的终端执行，或接受手工进程无自动拉起。

## 每日记录

### 2026-12-05（周六，计划）

1. 09:00 生产 DB `.backup` 到 `data/backup/stock_analysis-20261205-pre-phase1.db`。
2. 09:05 `PRAGMA integrity_check` 后台跑；结果写证据文件。
3. 09:30 执行 `scripts/ticket_phase1_20261205.sql`（只加列/表/trigger，不改数据行）；
   老 binary 可继续运行，不需要停 monitor。
4. 09:35 验证：5 新列、`paper_trade_decision` 侧表（原计划的 `paper_trades.decision_id`
   已废弃，见 12-06 修复）、`decision_outcome`、`decision_context_immutable`；行数与迁移前一致。
5. 10:00 副本上跑 `ticket_phase1_20261205_rollback.sql`，确认可回。
6. 10:30 `cargo build --release --bin monitor`；跑 LocalBridgeV1/ExternalV1 合同测试。
7. 12:00 打包 binary + sha256；不启动新 binary（等 12-07 盘后）。

### 2026-12-08

- 09:37 生产验证新 writer：`ticket_decision` qty 非空 12 行、context_schema_version=2 13 行；
  G1 从“未验证”改为通过。
- 12-07/08 paper 尝试共 11 笔（7 Filled / 4 NotFilled），仍只有 2 笔命中 triggered decision。
- 09:29-09:30 `paper risk context unavailable` 仍出现；health `data_mode=Degraded`、
  `account_metrics_complete=true`、`account_mode=ReduceOnly`，说明 metrics 完整也可能被
  ReduceOnly/上下文条件拦住，不能只盯 Quote。
- 下一步 P0：补 lot→decision 身份，接卖出 exit leg；P1：stock_position/calibration 回链、
  config_hash、PIT snapshot_ref、归因。

### 2026-12-07

- 09:15 开盘前 health：`data_mode=Unsafe`、`missing=[Quote, MoneyFlow, OrderBook]`、
  `account_metrics_complete=false`；`paper risk context` 每 30 秒仍报 BR-134。
- 09:35 复测：`data_mode=Full`、`missing=[MoneyFlow]`（Quote 已恢复）；
  `account_metrics_complete=false`、`account_mode=ReduceOnly`，
  `paper risk context` 仍报 BR-134。说明行情恢复不等于账户 metrics 完整；
  paper 买入仍需等账户评估恢复，G4 不能按“行情恢复”提前宣布。
- 代码切片（未部署）：`decision_outcome` 增加 `observed_fill_price` /
  `modeled_slippage` / `cost_model_version`；新增 `record_paper_exit`（exit_leg=2，
  校验 exit_price/no_fill_reason，幂等）；买入腿可写 observed fill/cost version。
  测试：`cargo test --lib decision_outcome` 7 passed；
  `cargo test --lib intraday_monitor` 24 passed；`cargo check --bin monitor` 通过。
- 生产 DDL 未执行（盘中）；收盘后跑
  `scripts/ticket_phase2_20261207_outcome_cost.sql`，回滚脚本对称。
  **部署顺序必须先 DDL 再换 binary**：新 `record_paper_entry_with_costs`
  会写这三列，旧表没有列会导致买入腿写入失败。
- 卖出调用方仍未接：`paper_sell` 的 PaperPosition 没有 lot/decision 身份，
  不能按 code+日期猜；需要先补 lot→decision 的确定性关联，才写真实 exit leg。
- 09:37 真实 paper 链路启动：当日 7 笔 paper 买入（4 Filled / 3 NotFilled）；
  其中 2 笔命中 12-03/12-04 的 triggered decision，`paper_trade_decision` 与
  `decision_outcome` 各 2 行。发现并修复一个真实缺陷：生产者 plan_id 是短 id，
  PaperLedger 落库加了 `paper:<epoch>:` 前缀，导致侧表与 `paper_trades` 无法 JOIN。
  代码改为唯一后缀解析真实全前缀 plan_id；已回填这 2 条侧表和 outcome lot_ref。
- 16:39 盘后备份 `data/backup/stock_analysis-20261207-1625-pre-phase2.db`（7.3GB，34.6s）；
  停机后备份才跑完，`.backup` 在 monitor 写入下超时。
- 16:39 应用 `ticket_phase2_20261207_outcome_cost.sql`：`decision_outcome` 20 → 23 列，
  行数 2 不变；旧 2 行回填 `observed_fill_price` 与 `cost_model_version`。
- 16:40 跑 `ticket_phase1_20261207_repair_link_plan_ids.sql`；links/outcomes JOIN 均 2/2。
- 16:42 部署 r6（sha256 `1047560eac3fcd7e300e9ab6d5d945e3f9621b1bf9314d405eba30ae06bb390c`），
  PID 19122，bound root 正确；`paper ledger integrity failure`=0；quick_check=ok。
- r6 是新构建（含 12-07 最新 auction 提交 + 本 ticket 改动）；旧 runtime binary
  `monitor.pre-r6-20261207-3c8f74ff` 和 `monitor.r4-20261206-a9493f08` 均已保留。
- 注意：今日 08:06 的 45 条 `ticket_decision` 由旧 binary 写，仍是 qty=NULL、
  context_schema_version=1；它们不能证明新 writer。下一次 proposal（非今日 08:06）
  才验证 qty/context_schema=2。
- 16:25 r7 部署（sha256 `da486d67dac284dac42e151debdc9fa5f90e8853e1778479737b23a741bbb01d`），
  PID 6920，bound root 正确；`paper ledger integrity failure`=0；
  `decision_outcome` 23 列/2 行，`paper_trade_decision` 2 行。
- 部署前备份 `data/backup/stock_analysis-20261208-1626-pre-r7.db`（7.4GB，71.6s）；
  旧 r6 保留为 `monitor.r6-20261207-1047560e`。
- `paper_sell` 22/22 测试通过；卖出腿 `persist_sell_exit_outcome` 已接，
  但测试夹具是 seed lot，真实 effective lot → decision 的 exit 仍等第一笔 paper 卖出验收。
- preflight：schema/links/source SQL 全过；health 因收盘后 `data_mode=Unsafe` 报 FAILED（预期）。

### 2026-12-04

- 23:05 生产维护：停旧 monitor（PID 45849，old binary sha 9a92103e…）。
- 23:11 `.backup` 到 `data/backup/stock_analysis-20261204-2305-pre-phase1.db`（7.2GB，31.7s）。
- 23:12–23:22 备份 `PRAGMA integrity_check`：`ok`。
- 23:22 生产迁移：0.079s；ticket_decision 774 / paper_trades 2627 / stock_position 16 行数不变；
  30 列、paper decision_id、decision_outcome、decision_context_immutable 均存在。
- 23:24 重启旧 monitor（PID 2540，old binary），日志 `logs/monitor-manual-20261204e.log`；
  DB init 正常，盘后新闻任务继续。
- 兼容性：旧 23 列 `INSERT INTO ticket_decision` 在事务内 smoke 通过（插入 1 行后 ROLLBACK，
  总数仍 774）；新列由默认值补齐。
- 23:32 旧 binary 实写 16 条新决策（总数 790）：qty NULL=16、output_kind='reference'=16、
  context_schema_version=1=16；证明旧进程在迁移后可持续写入，新列走默认值。
- 部署事故（2026-12-05 00:06）：r2 直接装到运行根启动后，日志显示
  `bound root mode=production path=/Users/zhangzhen/Desktop/Quant/stock_analysis`，
  即 build 时没有设置 `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT`，binary 绑到了仓库根。
  已立即停掉（PID 8714），恢复旧 binary（sha `9a92103e…`，PID 9232），确认旧 binary
  bound root 是运行根。生产运行时 DB 未被新进程写；仓库 `data/stock_analysis.db` 只被打开
  （-shm mtime 更新，-wal 0B，DB mtime 未变）。
  重新构建 r3 时必须带
  `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=/Users/zhangzhen/.local/share/stock-analysis-runtime`。
- r3 部署（2026-12-05 00:21）：
  - build 带 `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=运行根`，13m25s；
  - sha256 `79ae7a8c681a6524cf8dd47607c5fcab14ba2bdebc30f17a0ea56a8d142e4eec`；
  - 启动日志 `bound root mode=production path=…/stock-analysis-runtime`；
  - PID 12347，日志 `logs/monitor-phase1-20261205-r3.log`；
  - DB init / OpeningReadiness 正常；现有告警仍为 `perf_recent:false`、
    paper ledger integrity、RealtimeQuotes/BR-134，不是本次 schema 引入。
- PaperLedger 冻结目录冲突（2026-12-06）：
  - 现象：r3 启动后 `saved paper candidate recovery blocked: paper ledger integrity failure:
    paper book owner or fee namespace ...`；根因是 `paper_snapshot_activation` 的
    `source_objects_on` 精确比较 `paper_trades` 的 `sqlite_master.sql`。
  - `ALTER TABLE paper_trades ADD COLUMN decision_id` 改变了该 SQL，触发 CatalogMismatch。
  - 修复：撤掉 `paper_trades.decision_id` 和索引；建独立 `paper_trade_decision` 侧表；
    迁移/回滚/代码/测试同步改；生产 repair 0.094s。
  - 验证：生产 `paper_trades` 源对象与 12-04 备份 27/27 完全一致；paper_trades 2627 行不变；
    `paper ledger integrity failure` 计数 0。
- r4 部署（2026-12-06 19:26）：
  - sha256 `a9493f081bce751bb8960f5880cfb1491807fecca2f5b3d33d93cf70fbb09ba5`；
  - `bound root` 正确；PID 40976，日志 `logs/monitor-phase1-20261206-r4.log`；
  - paper ledger integrity 告警消失；RealtimeQuotes 为 `pending_live_window`（session=Closed），
    BR-108 仅 1 次，均不是 schema 引入。
- 回滚演练：`phase1_rollback_v2_test.db` 上执行 rollback，5 新列/outcome/trigger/
  paper_trade_decision 全部移除；paper_trades 源 SQL 不变。
- 下一步：r4 已部署（PID 40976）；12-07 15:40 看新 writer，12-07 开盘即可做
  paper 验收（不必等 12-08）；先解决 RealtimeQuotes/BR-134。
- 开盘前自检：`scripts/ticket_phase1_preflight.sh`（只读；检查进程、schema、
  `paper_trades` 冻结源 SQL、paper ledger 告警、health）。周日盘后运行会因
  `data_mode=Unsafe` 报 FAILED，这是收盘后的预期状态；12-07 09:15 后再跑。

- 历史切片（exploratory）已单独记录：`docs/research/ticket-historical-sleeves-20261204.md`。
  371 条 complete 只来自 22 个交易日；news_catalyst +4.80% 但只有 5 天；
  board_rotation train -2.26 / holdout +5.03，符号不稳；不能据此放大。
- 已启动 `cargo build --release --bin monitor`（非生产，nice 10），完成后跑合同测试。
  - 2026-12-04 14:13 release 构建完成：56MB，sha256 前缀 `c607c13f3219eb0db4cfe6fe`，18m17s。
  - `cargo test --lib grpc_contract`：25 passed / 3 failed；失败均在已提交的
    `src/grpc_contract`（工作区无改动），不是 ticket diff：
    - `ExternalMethod::try_from_raw(63)` 已是 TradingCalendar，测试仍断言 Err；
    - `implemented_operations()` 已 42，测试仍断言 41；
    - `BoardMemberships` 已进 implemented，但没有冻结 schema 条目。
  - 结论：release 基线不干净。周六 schema 迁移可独立做；12-07 换 binary 前必须修
    这 3 项或由用户明确接受已知失败，不能静默部署。
  - 2026-12-04 修复：
    - `methods.rs` 外部枚举断言更新到 67；68 才未知。
    - `BoardMemberships` 当前没有 `data_call` 分支、没有冻结 schema；
      `new_memberships` 实际用 `Operation::BoardConstituents + preferred_provider=Eastmoney`
      构图。按“别名而非独立 op”处理，从 `implemented_operations` 移除，计数保持 41；
      没有伪造 `board.memberships` schema。
    - `cargo test --lib grpc_contract`：28 passed / 0 failed。
    - 重新构建 release binary（r2）；BoardMemberships 的真实外部路由仍由
      BoardConstituents 走，未改生产调用路径。
      - r2：2026-12-04 22:17，56MB，13m09s，sha256
        `47496beae72602ce1e89dce4089c44358898d62d814582221041670dfd5cb615`。
      - r1 `c607c13...` 作废，不作为候选。

- 已核对：生产 `ticket_decision` 25 列，无 Phase 1 新列；无 `decision_outcome`；
  无 `decision_context_immutable` trigger；paper_trades 最后成交 11-26。
- 已实现代码切片（未部署）：
  - `DecisionContext` 增加 qty/output_kind/sizing_model_version/context_schema_version/config_hash；
  - `persist_proposal` 写 28 列；新提案 qty 用 `position_sizing::plan_shares`，总资产缺失记 NULL；
  - `resolve_triggered_decision_id` / `link_paper_trade_decision`：paper 成交后按唯一
    triggered decision 回链；多义/无匹配保持 NULL；
  - `decision_outcome` 表 + paper 买入腿 writer；
  - paper 买入数量优先用 decision.qty，无决策保持 100 股。
- 验证：
  - `cargo check --lib` 通过（protobuf 35.0 的 abseil 断链已用 brew 36.2 修复）；
  - `cargo test --lib ticket_decision`：18 passed，含新增回链/valid_until 测试；
  - `cargo test --lib decision_outcome`：5 passed，含幂等/未成交必须给原因；
  - `cargo check --bin monitor` 通过；`cargo test --lib intraday_monitor`：24 passed；
  - `scripts/ticket_phase1_20261205.sql` 在合成库跑通：5 新列、paper decision_id、
    `decision_outcome`、`decision_context_immutable` trigger 均存在，改 context_json 被拒绝。
  - 6.8GB 真实副本（11-28 备份）迁移 0.117s：620 ticket_decision / 2627 paper_trades /
    16 stock_position 行数不变；5 新列、decision_id、outcome 表、trigger 均存在。
    副本 `integrity_check` >5min 超时，未完成；生产备份后需后台跑完。
- 下一步：生产备份 + 副本迁移（收盘后）；release 构建；12-07 盘后部署。
