# Ticket 历史 sleeve 切片（2026-12-04，exploratory）

数据：research `ticket_outcome_eval` + main `ticket_decision`，complete=1 且 net_pct 非空。
样本：371 条，22 个 as_of 交易日（2026-10-28~11-26）。这是回溯口径，不是 paper/real 成交。

## 按 source

| source | n | as_of 天数 | mean net% | win% | median | min | max | day-block 95% CI |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| news_catalyst | 142 | 5 | +4.80 | 71.8 | +2.32 | -12.68 | +47.80 | [2.68, 6.76] |
| board_rotation | 106 | 16 | -0.41 | 50.0 | +0.03 | -22.70 | +32.00 | [-3.24, 2.57] |
| board_rotation_pm | 104 | 17 | +1.02 | 52.9 | +0.33 | -13.61 | +54.00 | [-0.50, 3.13] |
| p01_preopen | 19 | 14 | +1.24 | 63.2 | +1.54 | -10.21 | +11.96 | [-2.02, 3.82] |

## 按 entry_mode

| mode | n | mean net% | win% |
|---|---:|---:|---:|
| breakout | 319 | +2.22 | 61.8 |
| pullback | 33 | +1.08 | 39.4 |
| auction_reference | 19 | +1.24 | 63.2 |

## 按 exit_kind

| exit | n | mean net% | win% |
|---|---:|---:|---:|
| trail | 248 | +3.43 | 70.2 |
| time | 84 | +2.98 | 57.1 |
| stop | 39 | -8.52 | 0.0 |

## 结论与边界

- 正贡献主要在 news_catalyst；但它只有 5 个交易日，day-block CI 虽为正，不能当跨 regime 结论。
- board_rotation 16 天、均值约 -0.41%，CI 跨 0，属于“不够正”而不是“已证明负”；先 shadow/paper。
- 亏损尾部集中在 stop（39 笔，均值 -8.52%）；改善尾部比继续加突破型更重要。
- 371 条来自 22 天，按 day-block 算独立样本只有 22 个；同一天横截面高度相关，不能把 371 当 371 个独立证据。
- 这是 research 回放，不含 paper 成交/滑点/未成交机会成本；不能替代 forward paper/real 校准。
- 规则和窗口已经在这段数据上开发过，属于 in-sample；要确认必须用未触碰 holdout 或 forward。

下一步：用同一共享引擎跑未触碰 holdout（按日期切分，只看一次），并对照 3 个 sleeve 的 day-block 分布；不因为 news_catalyst 的 +4.8% 就直接放大。

## 预注册日期切分（2026-12-04，一次）

切分：前 14 个交易日 train（10-28~11-16），后 8 个交易日 holdout（11-17~11-26）。

| sleeve | train n/days/mean | holdout n/days/mean |
|---|---:|---:|
| news_catalyst | 0 / 0 / — | 142 / 5 / +4.80 |
| board_rotation | 79 / 10 / -2.26 | 27 / 6 / +5.03 |
| board_rotation_pm | 59 / 9 / +0.54 | 45 / 8 / +1.65 |
| p01_preopen | 10 / 8 / +0.22 | 9 / 6 / +2.38 |

结论：这个切分不能证明 news_catalyst（train 为 0），board_rotation 从 -2.26 翻到 +5.03，
说明 5 周内符号不稳定；不能拿 holdout 正数直接放大。下一步要么扩到更早历史（需重建
decision context，证据等级低），要么用 forward paper/real 重新积累。
