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

## 生产只读结果（2026-12-10）

先尝试完整 FIFO；不闭合时用 **12/7 已确认快照作为 opening anchor**：

```text
001216  OK  basis=FIFO    shares=100  avg_cost=16.5047  realized=-5138.48
002131  OK  basis=ANCHOR  shares=1100 avg_cost=4.8564   realized=-6803.26
002421  OK  basis=ANCHOR  shares=3100 avg_cost=4.7552   realized=-0.00
600396  OK  basis=FIFO    shares=500  avg_cost=9.0551   realized=-12413.90
600667  OK  basis=FIFO    shares=100  avg_cost=12.0101  realized=-5051.47
600703  OK  basis=FIFO    shares=100  avg_cost=8.3322   realized=-6230.09
```

6/6 闭合：4 个完整 FIFO，2 个 ANCHOR。

- `002131` anchor 是 `12/7 6800@5.370`，12/8 卖出 6700 后 remaining 100 股 +
  12/9 买入 1000 股；`4.8564` 不是券商摊薄成本，但起点仍是摊薄平均，
  不能用于成本型止损。
- `002421` anchor 是 `12/7 100@65.161` + `12/9 3000@2.740`，结果 `4.7552`；
  该票窗口内无卖出，批次构成可由这两笔确定。

`position_cost_basis` 只把 `basis_kind='FIFO' AND confidence='exact'` 的 4 行
供给 `HoldingPlan`；002131/002421 继续按“成本待校准”跳过成本型建议。

## 接线状态

master `37bc8dd02` 已合入：

- `fifo_cost_report` 支持完整 FIFO + snapshot-anchored 回退；
- `position_cost_basis` 表保留 `FIFO/ANCHOR` 来源；
- `HoldingPlan` 读取 exact FIFO 成本，恢复 001216/600396/600667/600703；
- 002131/002421 仍不生成成本型止损/减仓/浮盈亏。

## 历史数据边界

完整 FIFO 在 002131/002421 不闭合：

```text
002131 快照 1100，台账净额 -900 → 期初应有 2000 股
002421 快照 3100，台账净额 4100 → 台账多卖出/少买入 1000 股
```

ANCHOR 只解决“当前持仓从 12/7 起的闭合”，不解决开户以来的真实已实现盈亏。
若要精确 FIFO，仍需完整历史交割单或期初批次组成。
