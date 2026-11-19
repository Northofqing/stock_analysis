# 2026-11-19 外部审查落账（3 红 / 若干黄）

> 来源：外部审查（同日）对本会话证据链的复核。本文只做**落账与状态标注**：
> 每条注明「已修 / 待拍板 / 待验证 / 接受为边界」，并附代码、提交、日志锚点。
> 时间均为 CST。代码改动均已部署，部署时点见各条。

## 一、审查的三条红旗

### 🔴1 多周期评估（7.4）结构性恒死 —— 已修并实测

- 事实：`assess_entry` 要求 `h1.len() >= 30`（`src/strategy/multi_timeframe.rs:100`）；
  `MINUTE_HISTORY_TRADING_DAYS=5` 在 A 股只有 20~24 根 60min → `present=false` 恒成立，
  10:30/14:00 两槽永不产出。
- 5 天限制的来源是 Sina/Tencent 1min 保留期降级；11-17 历史分钟改走 TDX（任意日期 240 条/日）
  后前提已消失。
- 修复：`c5ad757f1` 恢复 8 天（32 根 + 当日已完成 ≥1），新增算术回归测试
  `minute_history_days_cover_the_60min_entry_minimum`。
- 实测（`multi_timeframe_probe 600703`，12:14）：
  `present=true hit=0/5 ready=false risks=[60min MACD 未金叉, 15min RSI6=56.3…]`；
  同一路径在 5 天口径下必然 `present=false`。
- 附带：`dcf4a7d0c` 槽位只推 `hit_count>0`，零命中记数（`零命中=N`），避免每天 10 条
  “命中0/5”刷屏。
- 部署：12:31 覆盖 pid 779（55,567,576，含 `c5ad757f1` + `dcf4a7d0c`），12:33:37 startup ok。
- 待验证：14:00 槽为 8 天口径首次真实运行，结果以日志
  `[多周期] slot=14:00 评估完成 evaluated/failed/零命中/有信号` 为准。

### 🔴2 胜率/归因统计零成本、收盘近似入场 —— 部分落（标签），口径待拍板

- 事实：`advice_outcome_backfill.rs:196` 入场基准=信号日收盘（`base_close`），
  T+1/T+3 收盘对收盘；统计层不扣费用。执行层（`paper_ledger_execution.rs:412-453`）
  有佣金/印花税/滑点拒单，两层口径脱节。
- 已落（`5372c64a7`）：`ticket_volume_ratio_audit.py`、`ticket_pre3_gain_audit.py`
  输出头显式标注「零成本毛值（未扣佣金/印花税/滑点，不可直接当实盘收益）」。
  `ticket_expert_eval.py` / `ticket_signal_execution.py` 本就是净口径，无改动。
- 未落（需拍板）：
  1) 入场基准是否改触发价——`ticket_decision` 有触发位，但“触发时成交价”只有 paper 账本有，
     两者口径不同，需选定；
  2) 统计层是否按执行层费率扣成本（佣金万3/5元底、印花税 0.05%、滑点上限拒单是否计入）。

### 🔴3 买入策略未度量 + 成交不可见 —— 一半已闭，度量待拍板

- 成交可见：2026-11-19 用户决定「逐个提醒」；`1cd4512f2` 已落：成交即入队、主循环逐笔走
  counted 通道（`PushKind::PaperTrade` / T-10 token，5 min/票，幂等键
  `paper-buy:{date}:{code}`），文案 `[虚拟盘买入] …`。11:30:51 部署 pid 88784。
  未新造 PushKind，避免动 BR-196 钉死的 61 描述符 / 59 活跃清单。
- 未落（需拍板）：VolumeSurge 买入路径纳入预注册度量——需定起始交易日、样本量、T+N 口径。
  该路径今日 09:42 成交 6 笔（`paper_trades` 2598–2604），不在批 9 观察窗内。

## 二、审查的黄色项

| 项 | 状态 | 证据/说明 |
|---|---|---|
| evening_review 仍困 15:30 死窗 | 已修 `c5ad757f1` | 改为 ≥15:35 轮询，依赖 `EVENING_LAST_RUN` 当日防重入；未就绪只 debug。随 12:31 部署 |
| op67 兜底是否弱化独立价权 | 已核对，硬拒仍在 | `ExecutionPriceQualification::require` 仍校验 code/日期一致 + signal/quote 双价格过 band（超限/离 0.01 网格即 Err）；仅 `trading_fact_contract_not_delivered` 时降级，authority 可用优先 |
| 上游单点级联 | 接受为边界 | VM 重启不自愈（9-24 实证）、OrderBook 腾讯连续 4 日 internal、报价 5s 全持仓门一断全断；代码侧已做批量报价与坏票隔离，剩余属对端 |
| B1 新闻权益候选断供 | 待定位（已深入一层） | 今日 312 条 `news_items` 全有 code；09:32 起 `equity=16→44`，但评估全走 `assessment retained for governed delivery recovery`；`news_ai_assessment` 主键 id 停在 1467 / 10-14。代码路径显示 `CreateAssessmentOnly` 先 append 再 retained，故只剩两种可能：assessment_id 与旧行 dedupe（`inserted=false`），或写事务失败被上层当 deferred。下一步加 `assessment_id/inserted/候选 key` 探针，随收盘后批次部署 |
| 日志/启动性能 | 接受为已知债 | monitor stderr 4.3GB、bridge 916MB 无日期前缀（跨天 grep 陷阱）；审计链启动校验数分钟，桥侧已用 SKIP 全量校验，monitor 仍全量 |
| 周预算轮动全额计 | 待拍板 | 卖旧买新等量轮动计全额买入，净额口径需产品决定 |
| 深亏雷标票仍给加仓参考 | 待拍板 | 002131 -75% 等雷标与建议同卡，可考虑雷标降权/屏蔽加仓参考 |
| Frozen 闩锁 | 知情接受 | 10-15 决策 `frozen_mode_respect=false`；今日 6 笔卖出在 Frozen 下放行，符合该决策 |

## 三、对审查前提的两处校准（保留原文结论的更正）

1. 「买入侧无生产者」已被推翻：V2 `intraday_monitor` 的 `pushed-stock-buy-v1` 生产者一直在，
   此前被执行价权缺口挡住；op67 兜底（`d492dd90a`）后今日 09:42 成交 6 笔。
2. 「买入成交无推送」在审查时成立，现已按用户决定落地上线（`1cd4512f2`，逐笔，不是日终汇总）。

## 四、本轮之后仍未验证 / 未覆盖

- 14:00 多周期槽真实运行（时点未到）。
- 买入提醒端到端（部署后尚无新买入；counted 失败会打 `[paper_buy][BR-196] counted 准备失败`）。
- B1 根因（需上述探针）。
- 统计口径改造未动（等拍板）。
- 全量测试未跑；本次只跑受影响目标：`pipeline::multi_timeframe` 8/8、
  `paper_buy_render` 1/1、`paper_buy_notices_drain_once_per_notice` 1/1、BR-196 组 23/23。
