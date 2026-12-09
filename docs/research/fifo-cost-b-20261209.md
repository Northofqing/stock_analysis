# FIFO 批次成本（方案 B）数据门槛

日期：2026-12-09  
分支：`feat/fifo-cost-b`  
基线：master `4bcca8607`

## 已实现

- `src/portfolio/fifo_cost.rs`
  - 真实成交按时间 FIFO 回放
  - 买入手续费进入 lot 成本
  - 卖出手续费进入已实现盈亏
  - 卖出超过台账剩余 → `SellExceedsPosition` fail-closed
  - 剩余 lot 加权平均成本、已实现盈亏
- `src/bin/fifo_cost_report.rs`
  - 只读 SQLite（不初始化 DatabaseManager、不跑迁移、不写库）
  - 读取最新 `user_position_snapshot`
  - 每个代码输出 FIFO 数量、平均成本、已实现盈亏、闭合状态

## 生产只读结果（2026-12-09）

```text
001216  OK   fifo=100  snapshot=100  avg_cost=16.5047  realized=-5138.48
600396  OK   fifo=500  snapshot=500  avg_cost=9.0551   realized=-12413.90
600667  OK   fifo=100  snapshot=100  avg_cost=12.0101  realized=-5051.47
600703  OK   fifo=100  snapshot=100  avg_cost=8.3322   realized=-6230.09
002131  MISMATCH  fifo 数量不足，历史卖出超过买入
002421  MISMATCH  fifo 数量不足，历史卖出超过买入
```

002131/002421 不是代码缺陷，是历史成交不完整：

```text
002131 快照 1100，台账净额 -900 → 期初应有 2000 股
002421 快照 3100，台账净额 4100 → 台账多卖出/少买入 1000 股
```

期初批次的买入价、公司行动和缺失成交没有数据，不能从当前摊薄成本反推。

## 进入 B 接线所需数据

至少需要以下之一：

1. 券商完整历史交割单（覆盖期初持仓及窗口内全部买卖）
2. 期初持仓清单（数量 + 批次/成本或期初估值） + 完整成交流水 + 除权/送转记录
3. 券商 API 导出的逐笔成交与公司行动

数据补齐后：

- 用 `fifo_cost_report` 让所有代码 `OK`
- 再把 FIFO `lots` 接入：
  - `stock_position` 成本展示
  - `ticket_card` 的持仓成本
  - `buy_zone_dispatch` 的移动止盈
  - `HoldingPlan`
  - `decision_outcome` 的 lot/exit leg

在闭合前不得用 FIFO 结果替代真实成本，也不得用摊薄成本继续生成止损/目标。
