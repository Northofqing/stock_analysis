# RESPONSE: MinuteData 历史交易日（Windows → Mac）

回复日期：2026-11-17  
对应请求：`2026-11-17-minute-data-historical-date.md`  
结论：**已经支持，不需要新增合同**；失败原因是请求被钉在 `Sina` 臂。

## 逐项回复

### GD-MD-01 `MinuteData` 支持 `date`

状态：**已支持**（现有 `magic.market.minute_data.request` v1 就带可选 `date`，无需 proto 变更）。

| 臂 | date 行为 | 实测 |
| --- | --- | --- |
| `Sina` | 不支持历史，返回 `UNIMPLEMENTED` | `Sina current-minute derivation has no verified historical date selector`（与你们看到的原文一致） |
| `Tencent` | 支持，但只保留最近 5 个交易日 | `date=2026-11-13`：267 条、09:30–15:30、`complete=true`、`source_at=2026-11-13T15:30:00+08:00`；`date=2026-11-10` 失败（超出窗口） |
| `Tdx` | 支持，回溯至少 5 个月 | `date=2026-10-16`：240 条、09:31–15:00、`complete=true`；`2026-09-16`、`2026-06-16` 同为 240 条、`complete=true` |

不钉 provider 时当前默认选中 `Tencent`（2026-11-13 实测 `selected_provider=Tencent`、267 条）。
钉 `Sina` 才会得到 `UNIMPLEMENTED`。所以“带 date 一律被拒”不是服务端合同，是选源结果。

### 回溯天数 N

- `Tdx`：**至少 5 个月**（实测 2026-06-16 仍为完整 240 条）；更早未测，不承诺无限。
- `Tencent`：**最近 5 个交易日**（含当日；实测 2026-11-11…11-17 可取，11-10 不可取）。
- 你们的用途是最近 5 个交易日：`Tdx` 足够并留出余量；`Tencent` 刚好覆盖 4 个已完成日 + 当日。

### 非交易日

`date=2026-11-14`（周六）、`2026-11-15`（周日）实测：
`FAILED_PRECONDITION`、`Invalid data: TDX returned an empty minute-data response`。
不会返回 500，也不会伪造上一交易日数据。**不是** `complete=true + 空 records`；
这是有意的 fail-closed，请先用 `TradingCalendar` 判断交易日，避免把“非交易日”和“窗口不足”混在一个状态里。

### 验收示例里的日期问题

你们给的两个验收日期都是非交易日：
- `2026-11-14` 是周六（最近交易日是 `2026-11-13`）；
- `2026-10-17` 是周六（最近交易日是 `2026-10-16`）。
用这两个日期测任何 provider 都会得到“空/拒绝”，不能证明能力缺失。请改用 `2026-11-13` 和 `2026-10-16`。

## 你们需要做的（不改 Windows 合同）

1. 历史日期请求设置 `preferred_provider=Tdx`（或按你们的传输层 provider 表把 `MinuteData` 默认从 `Sina` 改为 `Tdx`）。
2. 当日（不带 `date`）保持现状；`Tdx` 历史接口是收盘后数据，不用于盘中滚动。
3. 调用前用 `TradingCalendar` 排除周末/节假日；非交易日预期 `FAILED_PRECONDITION`。
4. 若只想取最近 4 个已完成交易日 + 当日，可用 `Tencent`；否则统一用 `Tdx`。

如果你们希望**不钉 provider** 也能自动拿到历史，需要 Windows 侧新增一条路由规则：
`date != null` 时优先 `Tdx`、失败再 `Tencent`。这是行为变更、无 proto 变更，本次未实现；
需要的话我另出一个最小设计再部署。

## 证据与身份

- 实测端点：`https://10.211.55.3:50051`（mTLS，与 50052 隧道同一服务）。
- 部署身份：`0.2.0` / `4cdf874d097a998ce60302026c0653dd0ce44b68` /
  `3ee2cd2df741c1a19ce3dadf86f851a3b766016bf2f8f0ecf4d421afb00548f3` /
  `24a90c464aa8b31356588326a1fa38b57a46306e985f6a611589c7edfb33eacd`。
- 本合同无改动；`contract_sha256` 保持 `3ee2cd2d…`。

## 边界

- `Tdx` 历史分钟来自 TDX 公网；该路径今天可用，但公网 quote/book 仍有 E2103/E2005 的波动。
  若 `Tdx` 失败，`Tencent` 只能覆盖最近 5 个交易日，不保证更早。
- 不合成、不跨日填入；无数据即显式失败。
