# Paper 账本虚拟买卖执行缺口（2026-11-02）

> 与 `docs/ticket-lifecycle-plan.md` 分开维护。ticket 方案覆盖的是“单票生命周期建议”，
> 不覆盖 paper 账本的买入/卖出执行合同；本文只记录这个独立缺口，不改变 ticket 的范围。

## 结论

当前 V2 paper 账本**没有虚拟买入/卖出流水**。它不是“页面没显示”，而是账本里确实没有
`Executed` 事件：

- `paper_ledger_event` 共 25 条：1 条 `Seeded` + 12 条 `Marked` + 12 条
  `DerivedSnapshot` + **0 条 `Executed`**（截至 2026-11-02 10:56）。
- 当前账户 `paper-actual-20261009-2113-c6124ac14803` 的 5 只持仓是 2026-10-09
  用快照 `Seed` 进来的库存，之后只做每日收盘 `Mark`，没有下单/成交。
- 旧表 `paper_trades` 有 2,589 条，但时间只到 **2026-09-24 05:21:34**；当前 5 只里
  只有 `002131` 有 2 条 8/9 月的旧记录，其余 4 只为 0。V1 的纸面交易写入已停。

## 为什么会这样

1. **V1 → V2 迁移后的职责变化**：V2 `paper_ledger` 是“库存镜像 + 每日估值”，
   买入建仓由 `SeedManifest` 一次性写入，不产生逐笔买入事件。
2. **卖出入口存在但未成交落账**：`paper_sell` 走
   `PaperCommand::Execute(ExecuteIntent)`（`paper_ledger_runtime.rs:523`），
   成功后应写 `paper_ledger_event` 的 `Executed` 并投影到 `paper_trades`
   （`paper_ledger_execution.rs:549`）。当前账本 0 条 `Executed`，说明没有卖出成交落账；
   是“没有触发/没有运行/未接入”，需要单独排查，不能从这段文字推定。
3. **没有运行中的买入生产者**：当前活跃的 V2 链路没有把买入信号写成
   `PaperCommand::Execute`；V1 的 `paper_engine` / `paper_trade` 写入停在 9-24。
4. **Seed 不是买入**：10-09 的 5 只库存是账户期初，不是 5 笔买入；所以
   “看不到买入”是合同设计的结果，不是数据丢失。

## 用户能在哪里看到“真实买卖”

- 真实账户的持仓变化：`user_position_snapshot` / `user_position_snapshot_item`
  的前后数量差；
- 票级事件：`ticket_event` 的 `position_opened` / `position_added` /
  `position_reduced` / `position_closed`（由 `position_change_detect` 写）。
- 这些都不是 paper 成交，不应混在 `paper_trades` 里。

## 影响

- 虚拟账户只能显示 seed 库存和每日 Mark，不能解释“哪一天买了/卖了什么”。
- paper 累计 PnL 是估值结果，不是逐笔成交结果；与券商真实账户的 7 只、现金 367.36
  不一致（当前 paper 是 5 只、现金 7,254.94，见 ticket 方案 12.2.1 的边界）。
- 任何“虚拟盘买卖复盘/胜率”如果读 `paper_trades`，拿到的只会是 9-24 之前的历史，
  不能代表当前账户。

## 可选的修法（需要先定产品口径）

| 方案 | 做法 | 代价 | 适用 |
|---|---|---|---|
| A. 快照差额转虚拟成交 | 每日 `user_position_snapshot` 数量差 → `PaperCommand::Execute`；按当日价/费用生成买入/卖出，写 `paper_trades` 投影 | 要定成交价、费用、T+1、现金口径；快照缺日会漏笔 | 想让虚拟盘镜像真实账户 |
| B. V2 策略执行器 | 策略信号 → 虚拟委托 → `Execute`；完整的买入/卖出/拒单/滑点 | 代码量与测试最大；要定义纸上策略 | 想做真正的 paper trading |
| C. 只读镜像，不造成交 | 页面明确显示“期初库存 + 每日估值”，另列 `ticket_event` 的真实持仓变化 | 成本最低；但用户永远看不到虚拟买卖 | 接受 paper 只是估值镜像 |
| D. 读旧 `paper_trades` | 仅展示 9-24 前历史，标注 legacy | 不能覆盖当前账户 | 只做历史查询 |

建议先确认产品意图：

- 若 paper 只是“真实账户的估值镜像”→ 选 C，不要伪造买卖；
- 若要“虚拟盘能复盘买卖”→ 选 A（镜像）或 B（策略）；
- 无论 A/B，都必须让 `paper_ledger_event` 出现 `Executed`、`paper_trades` 有对应行，
  且现金/持仓投影与 replay 一致，才算完成。

## 未来验收（如果立项）

- 买入/卖出各产生一条 `Executed`，`paper_trades` 有对应 `buy`/`sell` 行；
- 现金、持仓数量、成本、已实现/未实现 PnL 在投影与 `paper_trades` 之间可对账；
- T+1 锁定、费用、滑点、拒单原因有明确记录；
- 页面/推送读的是 `paper_ledger_event` 的 `Executed`，不是只读 legacy `paper_trades`；
- 重放/幂等：同一 `command_id` 不重复成交。

## 2026-11-02 期初 rebind 已执行

用户明确要求先做 baseline，旧 epoch 保留归档，不删除、不改写：

- 旧活动账本（`paper-actual-20261009-2113-c6124ac14803`，version 25，25 条事件）
  已整体改名归档为 `paper_archive_v1_*`；
- 新账本：
  - account_id=`paper-actual-20261102-154611-687e69a6`
  - epoch_id=`paper-epoch-20261102-154611-687e69a6`
  - 来源：snapshot 59（2026-11-02 15:46:11）
  - 6 只持仓：001216 100 / 002131 1000 / 002421 2000 / 600396 1000 /
    600667 600 / 600703 500
  - 可交易现金：2,007.82
  - 券商资产：42,324.92
  - 明确排除、不可交易残差：7,205.10
  - seed equity：35,119.82
  - 新账本 head version 2（Seed + opening closing mark）
- 为支持这次 rebind：
  - activation 现在允许 `excluded_residual` 非零，但必须严格满足
    `original_total - (cash + marks) == excluded_residual`；
  - 新增 `paper_rebind_apply`，先 preview 再 apply，并支持重复 apply 的 already_applied 校验；
  - 运行根 `.env` 的 `PAPER_LEDGER_ACCOUNT_BINDING` 已改到新 account/epoch，
    备份为 `.env.bak-paper-rebind-20261102`。
- monitor 为迁移已停止；当前 gateway 禁止在本会话调用 `launchctl bootstrap/kickstart`，
  需要运维者在独立终端执行：

```bash
launchctl bootstrap gui/501 /Users/zhangzhen/Library/LaunchAgents/com.stockanalysis.monitor.plist
```

启动后按既有标准等 `数据库初始化完成` / `startup_health_check status=ok` /
`观测订阅已建立`，再确认 paper 读的是新 binding。

## 明确不做

- 不把 seed 库存伪造成买入流水；
- 不直接改 `paper_ledger` 的 projection 或 `paper_trades` 来“补”买卖；
- 不在 ticket 生命周期方案里把 paper 执行当作 ticket 的一部分——两者是独立合同。

## 2026-12-01 后续：虚拟下单只记录数据

> 只写 paper 账本，不接券商、不写真实账户、不下真实委托。
> 这是数据采集口径，不是生产策略切换；实现前需单独批准。

### 结论

可以走虚拟下单，只记录数据。但要区分两种“只记录”：

- **A. 只记信号/结果**：写 `ticket_decision`、`pushed_stocks`、`ticket_outcome_eval`，不产生模拟成交。
  能评估选股、入场时点和前向收益；不能评估仓位、滑点、费用、止损执行。
- **B. 虚拟成交**：走 `paper_ledger`，写 `paper_trades`、`paper_ledger_event`、`order_audit`、账户/持仓快照。
  能评估成交价、数量、费用、T+1、止损卖出。

要回答“仓位/止损是否有效”，必须走 **B**；只做 A 得不到执行层数据。

### 当前实况（只读核对）

- `paper_trades`：`buy Filled 1449` 笔，全部 `quantity=100`；`sell Filled 896` 笔；
  最近买入 `2026-11-25 09:31`，最近卖出 `2026-11-26 09:52`。
- `paper_ledger_event`：当前账本 `paper-actual-20261102-154611-687e69a6`，
  120 条事件（82 条非 terminal，38 条 terminal）；最近 terminal 是 11-26 的
  `paper-sell-605222-2026-11-26`。
- `pushed_stocks`：2,774 行，1,392 行未消费，最后推送 `2026-11-27 09:25:45`。
- 当前日志持续报：
  - `paper ledger integrity failure: paper book owner requires CatalogV4/V5 or an unchanged legacy V1 catalog`
  - `paper risk context unavailable: BR-134 complete account metrics are unavailable`
- 结论：虚拟成交链存在，但当前被账本完整性检查挡住，今天没有新的 paper 买入/卖出。
  这不是“没有代码”，而是“执行入口当前不可用”。

### 现有代码位置

- 买入消费：`src/decision/intraday_monitor.rs`
  - 扫 `pushed_stocks`（`consumed_at IS NULL`，1 小时窗口）
  - `PaperSignal { quantity: 100, .. }`：`intraday_monitor.rs:301`
  - `paper_ledger_runtime::execute`：`intraday_monitor.rs:209`
- 虚拟账本：`src/trading/paper_ledger_runtime.rs`
  - `require_active_v1_owner`：`:486`
  - `execute_checked_on`：`:468`
- 虚拟卖出：`src/trading/paper_sell.rs`
  - 盘中扫描：`:619`
  - 卖出规则：`src/pipeline/position_tracker.rs:211-248`
- 仓位建议：`src/monitor/position_sizing.rs`
  - 单笔风险 2%、单票上限 30%、止损距离 3%~10%：`:45-51`
  - 当前消费方只有展示/排序：`buy_zone_dispatch.rs:698`、`ticket_priority.rs:222`
- 旧执行链：`paper_engine` 已在生产循环中 disabled（`src/bin/monitor/main.rs:10665-10677`）。

### 目标数据合同

每笔虚拟交易至少记录：

| 字段 | 来源/要求 |
|---|---|
| `decision_id` / `ticket_id` | 当前缺失；必须能从成交回溯到选股与入场提案 |
| `code` / `name` | 已有 |
| `direction` | buy / sell |
| `requested_price` | 触发时报价 |
| `fill_price` / `not_fill_reason` | 成交或拒单原因 |
| `quantity` | 由建议仓位算出，不再固定 100 |
| `suggested_pct` / `max_pct` | 记录当时的仓位建议，便于对照 |
| `abandon` | 买点放弃价，作为初始止损参考 |
| `exit_rule` / `exit_kind` | ATR / 三级止损 / MA5 / 时间 / 布林+MACD |
| `account_mode` / `data_mode` | 已有 |
| `quote_observed_at` | 报价时点，防未来函数 |
| `fees` / `slippage` | 账本费用模型；必须可对账 |

账本侧要求：

- `paper_ledger_event` 有对应 `Executed`，并能投影到 `paper_trades`；
- `order_audit` 记录通过/拒绝原因；
- 现金、持仓、成本、已实现/未实现 PnL 可 replay 对账；
- `command_id` / `plan_id` 幂等，重复执行不重复成交。

### 必须补的五个缺口

1. **账本完整性**
   - 先修复 `CatalogV4/V5 or unchanged legacy V1 catalog` 失败；
   - 在 `paper_ledger_event` 与 `paper_trades` 对账通过前，不开始采集。

2. **仓位进入数量**
   - 现在 `IntradayMonitor` 固定 `quantity: 100`；
   - 改为：`suggested_pct × total_assets / price`，向下取整到 100 股，最低 100 股；
   - 同时记录“建议仓位”和“实际下单数量”，否则无法判断仓位规则是否有效。

3. **ticket 与 paper 的关联**
   - ticket 侧 `entry_triggered` 只写事件/决策；
   - paper 侧消费的是 `pushed_stocks`；
   - 必须在成交上挂 `decision_id`，否则选股来源、入场模式、触发质量无法归因。

4. **买入与卖出的止损口径统一**
   - 买点 `abandon` 是“不买/失效”；
   - 持仓 `cost*0.92` 是推送核查线；
   - `paper_sell` 的 ATR/三级止损才是执行规则；
   - 三者不能混写成一个“止损”，报告中要分列。

5. **卖出时段**
   - 盘中 30s 扫描已有；
   - 盘后卖出默认关闭（需 `PAPER_POST_CLOSE_SELL=1`）；
   - 若只采集盘中，报告必须写“未覆盖盘后”；若要完整，需补收盘价执行合同。

### 验收标准

一笔完整的 paper shadow 记录必须满足：

- 选股 → 入场提案 → 触发 → 虚拟委托 → 成交/拒单 → 卖出 → 日终估值，
  每一步都能用 `decision_id` / `plan_id` 串起来；
- `paper_trades` 有对应行，`paper_ledger_event` 有 terminal `Executed`；
- 数量来自 `suggested_pct`，实际数量与建议仓位同时可查；
- 卖出原因能落到具体规则（ATR/三级/MA5/时间/布林+MACD）；
- 重放不重复成交，现金/持仓可对账；
- 全程没有真实券商委托。

### 明确不做

- 不接券商下单接口；
- 不写真实账户；
- 不把 seed 库存伪造成买入流水；
- 不把虚拟成交收益当真实收益；
- 不在未修复账本完整性前打开采集；
- 不把“固定 100 股”的记录当作仓位策略数据。

### 实施顺序

1. 修复 paper ledger 完整性，确认 `paper_ledger_event` / `paper_trades` 对账；
2. 给 `PaperSignal` 增加 `decision_id`、`suggested_pct`、`abandon`、`exit_rule` 元数据；
3. 用 `position_sizing` 计算数量，替换固定 100；
4. 统一买入、持仓、paper 卖出的止损字段与报告口径；
5. 先跑 5 个交易日 shadow，只观察数据完整性，不评价收益；
6. 再按规则预注册评估仓位/止损/退出臂。

### 买入手数如何确定

#### 当前状态

- `IntradayMonitor` 直接写 `quantity: 100`（`src/decision/intraday_monitor.rs:301`）。
- `position_sizing::advise` 算出 `suggested_pct`，但只用于展示和排序
  （`buy_zone_dispatch.rs:698`、`ticket_priority.rs:222`），没有进入买入数量。
- `paper_trades` 历史买入全部是 100 股，不能用于评估仓位规则。

#### 目标公式

```text
单笔风险预算 = 虚拟账户总资产 × 2%

止损距离 = (买点 - 放弃价) / 买点
有效止损距离 = clamp(止损距离, 3%, 10%)
若原始止损距离 > 10% → 不建议建仓

建议仓位 = 单笔风险预算 / 有效止损距离
建议仓位 = min(建议仓位, 30%)       # 单票上限

预算金额 = 虚拟账户总资产 × 建议仓位
股数 = floor(预算金额 / 买入价 / 100) × 100
```

其中：

- 实现入口：`position_sizing::plan_shares(equity, price, suggested_pct, cap_pct)`；
  当前只落纯函数，尚未被 `IntradayMonitor` 调用。
- `2%`：`RISK_PER_TRADE`，连错 10 次仍保留约 80% 本金；
- `3%`：止损距离下限，低于 3% 视为假止损，按 3% 计算仓位；
- `10%`：止损距离上限，超过说明买点与放弃价脱节，直接不建议建仓；
- `30%`：单票上限；
- `100`：A 股一手。

#### 计算时点

1. **提案时**
   - 买点取 `entry_low` / `entry_high` 的中点；
   - 记录 `suggested_pct`、`planned_shares`、`abandon`、`sizing_version`；
   - 只作为计划，不承诺最终数量。

2. **执行时**
   - 用实际报价重新计算；
   - 用 paper 账本当前总资产（现金 + 持仓市值）重算预算；
   - 取：
     ```text
     actual_shares = min(planned_shares, 可买股数, 单票上限对应股数)
     actual_shares = floor(actual_shares / 100) × 100
     ```
   - 同时校验手续费、现金底线、涨跌停、停牌；
   - 不足 100 股 → 拒单，记录 `not_fill_reason`。

#### 示例

```text
虚拟账户总资产 = 39,600
买点 = 10.00
放弃价 = 9.50
止损距离 = (10.00 - 9.50) / 10.00 = 5%
风险预算 = 2%
理论仓位 = 2% / 5% = 40%
单票上限 = 30%
预算金额 = 39,600 × 30% = 11,880
股数 = floor(11,880 / 10.00 / 100) × 100 = 1,100
```

```text
止损距离 = 1.5% → 按 3% 计算
理论仓位 = 2% / 3% = 66.7% → 受 30% 上限约束
最终仍按 30% 预算算股数
```

```text
止损距离 = 12% → 超过 10% 上限
不建议建仓，股数 = 0
```

#### 必须记录的字段

| 字段 | 含义 |
|---|---|
| `decision_id` | 关联 ticket 决策 |
| `suggested_pct` | 建议仓位（占总资产） |
| `planned_shares` | 提案时计划股数 |
| `actual_shares` | 实际下单股数 |
| `sizing_price` | 计算使用的价格 |
| `equity_snapshot` | 计算时使用的虚拟账户总资产 |
| `abandon` | 买点放弃价 |
| `sizing_version` | 仓位公式版本 |
| `not_fill_reason` | 不足一手/现金不足/超上限等 |

#### 边界

- 虚拟账户总资产取 paper 账本，不取真实账户资产；
- 真实账户和虚拟账户分别计算，不混用；
- 当前系统统一按 100 股整数倍；科创板最低 200 股的差异尚未单独建模，接入前需确认；
- 建议仓位为 0、买点缺失、放弃价缺失、价格异常 → 不下单；
- 不允许为了凑满一手而突破现金底线或单票上限；
- 所有取整向下，不向上取整，避免实际风险超过预算。

#### 验收

- 同一 `decision_id` 能查到提案、计划股数、实际股数和拒单原因；
- 所有虚拟买入数量是 100 的整数倍；
- 单票金额不超过虚拟账户总资产的 30%；
- 现金、手续费、持仓市值在成交后仍可对账；
- 重放不重复下单；
- 固定 100 股的旧路径不再作为默认行为。

### 虚拟下单落地的代码改动清单

> 这部分才需要改生产代码；指标验证阶段不包含这些改动。

| 文件 | 需要的改动 | 风险 |
|---|---|---|
| `src/monitor/position_sizing.rs` | 增加 `shares_for(equity, price, stop, existing, policy)`；输出 `suggested_pct`、`planned_shares`、`actual_shares`；30% 改成参数 | 中 |
| `src/decision/intraday_monitor.rs:301` | 去掉 `quantity: 100`，改调用 sizing；读取 paper 账本权益 | 中 |
| `src/trading/paper_trade.rs` | `PaperSignal` 增加 `decision_id`、`suggested_pct`、`abandon`、`exit_rule`、`sizing_version`；建议用可选嵌套结构减少构造点改动 | 高 |
| `src/monitor/ticket_entry_trigger.rs` | `entry_triggered` 时生成 paper order intent，带 `decision_id`，不要只写事件 | 中 |
| `src/bin/monitor/push_templates.rs` / `pushed_stocks` | 保留旧通道，但要让 `decision_id` 能带过去；可用 `metric_json` 或 side table | 中 |
| `src/monitor/buy_zone_dispatch.rs:755` | `suggested_pct / 100.0 * total_assets` 改为 `suggested_pct * total_assets` | 高 |
| `src/monitor/weekly_budget.rs` | 不要只用 `user_account_summary` / `real_account_snapshot`；增加 paper 账本来源 | 中 |
| `src/trading/paper_ledger_execution.rs` | 已有限制：10% 集中度、15% 现金底线、2% 滑点；sizing 必须读取同一 policy | 高 |
| `src/trading/paper_sell.rs` | 买入时存 `decision_id` / `initial_stop=abandon`；卖出记录 `exit_rule`；部分减仓另定 | 中 |
| `src/database/*` | 新增 side table 存 decision/initial_stop/sizing；不要改冻结的 `paper_ledger` projection | 高 |
| `src/trading/paper_ledger_runtime.rs` | 增加只读权益/可买上限查询，供 sizing 使用；不改账本事实 | 中 |

明确不做：

- 不在 `paper_ledger_event` 里直接塞新字段，避免破坏冻结投影和 replay；
- 不让 sizing 自己写一套 30% 上限；账本当前是 10%，要么统一到 10%，要么新 epoch 改 policy；
- 不用真实 `user_account_summary` 的资产做 paper sizing；
- 不重新启用 legacy `paper_engine`；
- 不在账本完整性修复前打开虚拟成交。

实施顺序：

1. 修 paper ledger 完整性；
2. 修 `buy_zone_dispatch` 的 100 倍单位 bug；
3. 给 `PaperSignal` 增加 sizing/decision 元数据；
4. 用 `position_sizing` 替换固定 100；
5. 接 ticket → paper intent；
6. 接卖出 `initial_stop` / `exit_rule`；
7. 补集成测试和 5 日 shadow。
