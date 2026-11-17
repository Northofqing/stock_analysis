# MinuteData 需要支持历史交易日（Mac → Windows ExternalV1）

日期：2026-11-17
来源项目：`stock_analysis`（Mac）
目标：ExternalV1（Windows，`magic.market.v1.MarketDataService.MinuteData`）
用途：单票生命周期方案 7.4「盘中多周期复核」需要最近 5 个交易日的 1 分钟序列。
原则：只提最小合同增量；现有“不带 date = 当日分钟”的行为不动；客户端不会自算或补造历史分钟。

## 摘要

| 编号 | 优先级 | operation | 现状 | 请求 |
| --- | --- | --- | --- | --- |
| GD-MD-01 | P0 | `MinuteData` | 不带 `date` 返回当日 09:31–11:30 的 120 条、`complete=true`；带 `date` 一律 `Unimplemented` | 支持 `date`（ISO `YYYY-MM-DD`）返回该交易日完整 1min 序列 |

## GD-MD-01 P0：`MinuteData` 支持 `date`

### 现状（2026-11-17 实测，Mac 侧直连 127.0.0.1:50052）

请求合同不变（`magic.market.minute_data.request` v1）：

```json
{"instrument": {"exchange": "Shanghai", "code": "600703", "asset_class": "Equity"}}
```

结果：`complete=true`、`selectedProvider=Sina`、`sourceAt=2026-11-17T11:30:00+08:00`、
120 条，首条 `minute_at=2026-11-17 09:31`、末条 `2026-11-17 11:30`。字段：
`instrument / minute_at / price / cumulative_quantity / cumulative_amount / status / source_at`。

同一请求加一天日期：

```json
{"instrument": {"exchange": "Shanghai", "code": "600703", "asset_class": "Equity"},
 "date": "2026-11-14"}
```

返回（gRPC 状态，不是业务响应体）：

```
Code: Unimplemented
Message: Sina current-minute derivation has no verified historical date selector
```

`date` 传今天（`2026-11-17`）也是同一条 `Unimplemented`——即该分支只要出现 `date` 就被拒，
不是“只能查今天”。

### 影响（客户端实测）

- `src/pipeline/multi_timeframe.rs` 按最近 5 个交易日逐日调用 `minute_data(code, Some(date))`；
  今日 10:30 槽 10 只票 × 5 日全部失败，monitor 侧统一落成
  `external_query_rejected / ExternalV1 MinuteData 查询失败`，两槽 0 投递。
- 该路径是只读复核卡（10:30 / 14:00 各一次、最多 10 只），失败不挡交易，但功能等于不存在。

### 请求（最小合同增量）

1. `date` 为可选字段，`YYYY-MM-DD`（交易所本地日期），语义 = “该交易日的完整 1 分钟序列”。
2. 返回要求：
   - `complete=true` 时，覆盖 09:30–11:30 与 13:00–15:00，允许缺 09:30 集合竞价首点
     （现有当日行为即从 09:31 开始），但必须连续、无跨日混入；
   - 每条 `minute_at` 带日期（现有格式 `YYYY-MM-DD HH:MM` 即可），`source_at` 为该日收盘后；
   - `selectedProvider` 如实标注（Sina / Tencent / Tdx 任一均可，客户端不锁 provider）。
3. 回溯深度：至少 **10 个交易日**（客户端只用最近 5 个，留一倍余量）。
4. 若上游 Sina 确实没有历史分钟：请换有历史能力的 provider（TDX/Tencent），或明确回一个
   可区分的原因码（例如 `historical_minute_unsupported`，`retryable=false`），
   **不要用 `Unimplemented`**——客户端只能把它当“合同未实现”，无法区分“永久不支持”与“暂时没有”。
5. 不带 `date` 的行为保持不变（当日分钟、盘中持续滚动）。

### 验收（可直接复制，Windows 侧自测或我这边复测）

前提：使用各自的 client bundle（`ca.pem` / `client.pem` / `client-key.pem` / `bearer-token.txt`），
endpoint `127.0.0.1:50052`，`authority magic-market.local`。

1. 当日（回归，不应变化）：不带 `date` → `complete=true`、`records>0`、`sourceAt` 当天。
2. 昨日（新能力）：`date=2026-11-14`（或最近一个交易日）→ `complete=true`、
   `records` 约 240、首条 `09:31`、末条 `15:00`、`sourceAt` 为该日 15:00 之后。
3. 深回溯：`date=2026-10-17` → 同上；若只能回溯 N 天，请在响应或文档里给出 N。
4. 非交易日：`date=2026-11-15`（周六）→ 建议 `complete=true` + 空 records + 明确原因码，
   不要 500 / 不要伪造上一交易日数据。

### 我方消费点与边界

- 消费：`multi_timeframe` 只在交易日 10:30–10:35、14:00–14:05 各跑一次，最多 10 只活跃票；
  数据缺失时该槽不写 marker、下一分钟重试，不会重推旧数据。
- 边界：客户端不会用日线合成分钟、不会把上一交易日的分钟冒充当日；缺数据即显式失败。
- 该 op 与 OrderBook/T0Evidence 相互独立；本次不要求改动它们。

## 需要 Windows 侧回复

1. 能否支持 `date`；若可以，ETA 与回溯天数 N。
2. 若不能，给出可用的替代 provider 或明确“不支持”，我这边据此把 7.4 降级为
   “当日分钟 + 日线”（只读复核，不给跨日多周期结论）。
