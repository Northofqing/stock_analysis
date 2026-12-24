# 12 月 24 日 Windows gRPC 交接 · 东财请求在 HTTP 状态前中断

**请先按请求 ID 追查 Windows 访问东财的出站链路。** 2026-12-24 上海时间，Mac 用现有 ExternalV1 客户端包经 mTLS 和 Bearer 认证直连 Windows。两轮业务请求中，指定 Eastmoney 的 16 次有 15 次返回 `Unavailable / tls_eof_before_status`，指定 Tencent 的 4 次均有记录。这个错误标识不能确定断开方，也不能证明 15 次都实际发出了上游请求。需要服务端区分真实请求、重试、冷却命中和结果复用。

两轮前后四次 `magic.market.v1.SystemService/GetHealth` 都是 `ready=true`，revision 为 `b1698cc99727be64a6fdf9f305bbe6f528003b3c`，二进制摘要前缀为 `4c6898a84864`，启动时间为 12 月 23 日 19:35:26 +08:00。健康检查和业务可用性需分别验收。抽样窗口很短，不据此计算全天可用率。

## P0 另转 Windows 持仓桥维护人 · HTTP 18090

15:05 时段的自动同步在 15:06:57 记录连接超时 20.008 秒。15:08:51 Mac 不带令牌、绕过代理访问已配置的 `GET /holdings`，连接 4.005 秒超时。15:10:13 同一台 Mac 复查行情 `GetHealth`，仍为同版本、同启动时间、ready=true，随后持仓桥 `GET /health` 连接 5.002 秒超时。两次 HTTP 复查都未收到响应头，虚拟机运行中，IP 与配置一致。需联合排查端口、服务和虚拟网络，尚无鉴权或导出文件错误证据。以上复查另计，不计入盘中 20 次业务采样。

1. Windows 检查持仓导出桥进程、18090 监听地址和服务日志。在虚拟机内部访问 `/health`，分别核对本机与虚拟网卡的可达性。若仅 Mac 不通，核对虚拟网络及仅允许指定客户端的入站规则。保持鉴权，不向公网开放。
2. 连接恢复后，核对通达信运行状态、资金股份文件实际导出时刻、快照年龄与过期标志。只回传去敏时间、状态和条数，勿附令牌、证券持仓或账户余额。
3. Mac 按原有只读客户端复核实际 `snapshot_at`，拒收空仓或过期快照，核对本地确认记录。当前调度另有 16:05 时段，该时段的执行和有效入库仍待核验。买卖明细与费用须用券商交割凭证单独对账。

## Windows 行情 gRPC 待办与验收

| 优先级 | 接口与影响 | 这次证据 | 修复后请提供的结果 |
|---|---|---|---|
| P0 | `FundFlowSeries` 盘中分钟资金 | 沪深两只、两轮共 4 次均失败 | 交易时段两只都能返回当日已发布的 Minute1 点。跨分钟复采，核对证券、时间推进、金额单位、批次和观测时间，无未来数据 |
| P0 | `BoardFlows` 板块资金和 `BoardConstituents` 按板块取成分 | 4 次板块榜及 2 次 BK1512 均失败，扩大 limit 仍失败 | 行业、概念、地域按各自支持范围返回，明确不支持的类别。行业 100 条请求交付来源时间及有效主力净流入。BK1512 分别交付小页与大页、总数或截断依据、板块和证券身份，截断不能标为全量 |
| P1 | `MoneyFlows` 日资金 | 600519 失败，000001 返回一行，来源日为 12 月 23 日 | 解释日线发布时间。盘后数据就绪再核对两只的当日来源日，不能拿上一交易日或日线填分钟 |
| P1 | `MarketRankings` 和 `ProviderTopNRankings` 量比、主力净流入 | 各 2 次均失败。带日期的请求使用 12 月 23 日，仅验证传输 | 交易日 15:35 后用当日日期及同一过滤条件重测，附排序方向、名次、代码去重、实际条数、覆盖范围和批次日期 |
| 待确认 | `SecurityMetadata` 数据能力 | 两行均为 `Unavailable`，complete 缺省为 false，上市日及涨跌幅规则为空 | 明确腾讯只提供身份字段还是有约定的完整来源。部分身份信息只供核对代码、名称等，不能作交易资格或限价依据 |

请对比同一窗口的一次成功和一次失败。按请求 ID 返回服务版本、节点、上游主机、路由或代理、解析结果、是否复用连接、各阶段耗时、是否收到 HTTP 状态、底层异常、重试次数和冷却键的范围。若怀疑共享网络或代理，请提供 Windows 本机与同一出口的对照，Mac 一起排查。保留证书校验和频率限制，日志中去除令牌、Cookie、私钥及账户信息。

## 复现方法

使用与部署匹配的客户端包单次顺序调用 `magic.market.v1.MarketDataService/<RPC>`。请求使用新的 UUID 作为 `context.requestId`，`context.protocolVersion=1`，`preferredProvider` 按下表指定。payload 使用 `magic.market.<方法蛇形名>.request`、版本 1 和 `application/json; charset=utf-8`。将下面的参数对象编码成 UTF-8 后做 Base64 作为 data。不要复用旧 ID。探针超时为 18 秒。

| RPC | 方法蛇形名 | 参数变化 |
|---|---|---|
| MoneyFlows | money_flows | instruments 每次只取一个证券 |
| FundFlowSeries | fund_flow_series | scope.Instrument 分别使用沪深两个证券，Minute1，limit 2 |
| BoardFlows | board_flows | category 分别为 Industry、Concept、Region，interval 为 Day1，limit 5。第二轮 Industry 用 100 |
| BoardConstituents | board_constituents | board_code 为 BK1512，limit 分别为 5、4000 |
| MarketRankings | market_rankings | kind 分别为 VolumeRatio、MainNetInflow，limit 5 |
| ProviderTopNRankings | provider_top_n_rankings | 同上，另加下面原始交易日和过滤条件 |
| RealtimeQuotes、OrderBooks、SecurityMetadata | realtime_quotes、order_books、security_metadata | instruments 同时传沪深两只。第二轮报价用下列 20 只 |

原始参数示例，每行一个 JSON 对象，依次为两只证券、单票分钟资金、带日期排名。

```jsonl
{"instruments":[{"exchange":"Shanghai","code":"600519","asset_class":"Equity"},{"exchange":"Shenzhen","code":"000001","asset_class":"Equity"}]}
{"scope":{"Instrument":{"exchange":"Shanghai","code":"600519","asset_class":"Equity"}},"interval":"Minute1","limit":2}
{"kind":"VolumeRatio","limit":5,"trading_date":"2026-12-23","filter_identity":"m:0+t:6+f:!2,m:0+t:13+f:!2,m:0+t:80+f:!2,m:1+t:2+f:!2,m:1+t:23+f:!2,m:0+t:81+s:262144+f:!2"}
```

20 只报价对照使用 `600519,000001,600036,601318,000858,600000,601398,000333,002594,600900,600030,000651,600276,002475,600887,601288,601988,601328,000725,600028`，6 开头为 Shanghai，其余为 Shenzhen，均为 Equity。

## 原始请求索引

下表的 EOF 均指 `Unavailable / tls_eof_before_status`。时间是客户端发起时刻，精确到秒，均为北京时间。最后两轮报价与首轮五档都核对过逐行证券身份和批次。20 只报价全部返回，观测时刻比来源时刻晚 2.273 至 4.273 秒。这个时间差未计入客户端接收延迟。

| 时间 | 指定来源 | RPC | 样本 | 结果 | request_id |
|---|---|---|---|---|---|
| 13:50:33 | Eastmoney | MoneyFlows | 600519 | EOF | `5554865d-f457-497f-a300-7e5e8501555a` |
| 13:50:36 | Eastmoney | MoneyFlows | 000001 | 1 行，12-23 | `2dfc39da-e0d2-42dc-9830-bd9aecb88756` |
| 13:50:37 | Eastmoney | BoardFlows | Industry | EOF | `ae3fa5b1-aa39-406b-9265-06223b1b4a13` |
| 13:50:39 | Eastmoney | BoardFlows | Concept | EOF | `cd59e5ce-13af-4876-9a95-31979428fe4a` |
| 13:50:41 | Eastmoney | BoardFlows | Region | EOF | `a2fe0598-7ac2-46bc-9597-83274540c476` |
| 13:50:43 | Eastmoney | BoardConstituents | BK1512 | EOF | `3914defe-2e3a-460b-a5ba-3d68c30bb417` |
| 13:50:46 | Eastmoney | ProviderTopNRankings | VolumeRatio 2026-12-23 | EOF | `50c73bec-a73c-4c41-90d3-a4f6bd0b3b06` |
| 13:50:48 | Eastmoney | MarketRankings | VolumeRatio | EOF | `57ddbfaa-5d25-4f69-9893-2dc594c054c7` |
| 13:50:50 | Eastmoney | ProviderTopNRankings | MainNetInflow 2026-12-23 | EOF | `dd9dfc43-f288-491e-aa17-0c6e7c38c60d` |
| 13:50:52 | Eastmoney | MarketRankings | MainNetInflow | EOF | `3bd0c963-d473-4bba-9e8c-9214888169b6` |
| 13:50:54 | Eastmoney | FundFlowSeries | 600519 | EOF | `e9c05580-ece5-438a-a066-a4967ffae961` |
| 13:50:55 | Eastmoney | FundFlowSeries | 000001 | EOF | `a15c741b-3a0d-406c-af58-b37e6a982bbe` |
| 13:50:57 | Tencent | RealtimeQuotes | 沪深两只 | 2 行 | `c5b065f4-6f9b-404f-8198-4cbc05b5b926` |
| 13:50:58 | Tencent | SecurityMetadata | 沪深两只 | 2 行，均不可用 | `b8925df0-0004-4932-a99d-fb1ec7d5f5b6` |
| 13:50:59 | Tencent | OrderBooks | 沪深两只 | 2 行，各五档 | `fcb60e8c-d3f0-48b2-b5fa-aec6ac0ec639` |
| 14:03:38 | Eastmoney | BoardFlows | Industry100 | EOF | `8f475660-a22d-417f-922f-6ad4a2c794ae` |
| 14:03:39 | Eastmoney | BoardConstituents | BK1512-4000 | EOF | `552ebb15-fa2b-41ff-9409-8f3c8aae9a50` |
| 14:03:41 | Eastmoney | FundFlowSeries | 600519 | EOF | `19fb8596-6d89-4700-aa20-8292a403b1d7` |
| 14:03:43 | Eastmoney | FundFlowSeries | 000001 | EOF | `374629f9-685d-4ba4-a6f5-803ea46dd6ac` |
| 14:03:44 | Tencent | RealtimeQuotes | twenty | 20 行 | `071806b0-30f1-4eaf-9494-574e137f7f4d` |

## 需要配合，但当前证据不足以定为 Windows 故障

- 下一交易日 09:25 至 09:30 前联合核对 `CurrentAuctionObservations`。保留客户端发出及收到时刻、服务端观测时刻、源时刻、批次、分片覆盖和两机时钟偏差。Mac 已做有限等待，是否恢复要看新一轮冻结记录。错过的冻结不追补。
- R-08 需要按月份和合约返回有来源的中金所确认交割日。请说明能否提供确认事实和发布依据。现有计划日不能充当确认，Mac 仍需单独接入。参见[月份合同核对](2026-09-25-r08-futures-delivery-request-scope.md)。

## Mac 负责的部分

- LocalBridgeV1 的报价拆页、按单票查归属、持仓链和新闻超时由 Mac 排查。单票查归属与 Windows 按 BK 编号查成分是两个查询方向。新浪概念与东财板块也不能按相似名称拼接。
- Mac 负责校验来源和新鲜度、保留缺失原因，更新本地 f62 资金榜前核对本轮采集时刻及成分完整性。旧榜留存不代表本轮刷新成功。详见[前次跨端复查](2026-12-22-mac-market-data.md)。
- 本地交易日历、审计检查点、绩效调度、模拟账户和实盘交割凭证不由 Windows 行情服务生成。

请按每项回填修复版本、是否已部署、复测窗口、新请求 ID、有效行数、来源时刻、完整性、失败原因及待办。Mac 再用同样参数直连，随后走 monitor 验收实际采用的批次、榜单更新时间、成分覆盖和竞价冻结。只有第一步通过时仍保留业务待验收状态。
