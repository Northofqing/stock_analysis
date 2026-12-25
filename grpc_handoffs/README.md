# gRPC 下游数据问题交接

[12 月 25 日 Windows TDX 交接和 Mac 行情来源清单](2026-12-25-windows-tdx-routing.md) 记录板块双向查询、日线超时、F10 原文缺口和待迁移入口。

[12 月 24 日 Windows gRPC 交接与复测清单](2026-12-24-windows-grpc-market-recovery.md) 包含东财失败请求 ID、腾讯对照、复现参数和两端验收分工。

本目录汇总当前项目中已经有运行证据或直接源码证据的 gRPC 下游数据问题，入口是 [2026-09-16 下游数据缺口](2026-09-16-downstream-data-gaps.md)。文档用于分派协议、服务、转换器和消费业务的后续核验，不是新协议批准、生产修复、迁移完成或上线验收。

新增：[公告/大宗交易绑定补充 GD-014～015](2026-09-16-announcements-block-trades-addendum.md)。原独立交接 13 项保持，主控结合最后 14 个 Unit 的静态追链补入两项，当前共 15 项；不会把业务消费者缺接线归咎于行情 gRPC。

新版接口：[client-bundle 2026-09-15.1 兼容审计](2026-09-16-client-bundle-interface-update.md)已完成，[双合同实施计划](2026-09-16-client-bundle-implementation-plan.md)正在执行。S0 Local冻结/External独立生成已验收，旧Local descriptor及生成代码逐字保持；S1a 的profile错误身份、双载体完整性、External attempts与在线/恢复解析已通过102项回归、全部目标编译检查及独立审查。实际External native数据/控制/事件、三个新RPC、健康身份及版本化恢复仍待完成，未部署，也未取得真实服务验收。

后续合同核对：[R-08 FuturesDelivery 月份意图未进入 gRPC 请求](2026-09-25-r08-futures-delivery-request-scope.md)。这是 2026-09-25 的本地源码证据与上游待确认问题；不把它当作 9 月 22 日服务失败的已证实原因。

2026-09-27 执行交接：[R-08 虚拟机服务端合同、部署和本地接收门](2026-09-27-r08-futures-delivery-vm-handoff.md)。按 VM 合同与真实 RPC 逐项回填，不用静态类型定义代替部署验证。

D17 / D20 权威事实交接：[证券交易资格与停复牌权威事实](2026-09-27-d17-d20-authority-trading-facts-vm-handoff.md)。本地生产门已 fail-closed；VM 需交付逐证券日期的生命周期、精确价位/限价及停复牌来源、覆盖和空结果合同，才能接通并验证。

上线前身份对账：[ExternalV1 Health 构建身份资格](2026-09-25-external-build-identity-qualification.md)。仓内客户端已钉住公开部署元数据；当前服务是否仍匹配须由上游提供当次构建身份和真实 Health 证据。

退役调用处理：[生产宏观搜索的 EconomicCalendar 停止调用与新产品边界](2026-09-25-retired-economic-calendar-production-path.md)。旧审计身份保留，生产宏观搜索明确报告 `operation_retired`；两个新经济数据产品仍需分别接线和真实批次验收。

失败归因修正：[gRPC Gateway 默认提供者误记](2026-09-26-gateway-provider-attribution.md)。实时行情和板块成员的断线回归复现旧审计把无提供者证据的失败记为 `Tdx`；本地修正只影响新审计行，不把旧计数解释为物理提供者故障。

2026-10-17 **已评估**：[Windows 侧数据缺口清单与盘中异动监控需求](2026-10-17-windows-data-gaps-and-intraday-alert-request.md) → [对端评估回执](2026-10-17-windows-data-gaps-and-intraday-alert-evaluation.md)。来单按 P0/P1 汇总 Mac 侧实测缺口并提出「盘中异动监控」需求；回执逐条核对后给出**三处纠正**（Operation 66 实为 `TradingCalendar`；P0-2 `complete=false` 属覆盖 v2 设计内行为；P0-3 系来单方解析器把 4 个比率字段声明为标量、非契约不符）与两份清单（做不了 7 项，含「字面 map→f64 不应做」），并判定**路线 A 不可行 / 路线 B 基础已存在**（`MarketEventService` + 盘中监控循环已运行）。**待 Mac 侧动作 5 项**：①解析器改吃 `{value,unit}`（**已完成**，见 `current_auction_observations.rs::ratio_f64`）②接线 BlockTrades / GlobalIndices / ForeignExchange ③合同重钉核对（pin 四字段与 op 视图）④T0Evidence 盘中复现并附 request_id ⑤确认条件模型与 block_trade 预期。**待 operator 拍板 2 项**：P0-1 权威源路径、P0-2 提额或按 v2 前缀消费。回执附注：push2 族（含 R-09）根因在 Mac 侧网络/代理层（VM 内 DNS 解析为 `198.18.x.x` fake-IP），对端出证据链另件面交。

2026-10-17 **P0-1 实施完成（未部署）**：`2026-10-17-p01-provider-sourced-trading-facts-spec.md` → `2026-10-17-p01-provider-sourced-trading-facts-evaluation.md`（2/3 子集）→ `2026-10-17-p01-spec-confirmation.md` → op 67 `QualifiedTradingFacts` 已合入 main 并部署（`e6bd4d6`，2026-10-17；bundle `2026-10-17.1` 已校验交付）。新增 [Mac 侧准备清单](2026-10-17-qualified-trading-facts-mac-side-checklist.md)：三问答案（枚举值定稿 `tencent-market-statistics`、`UNIMPLEMENTED`/`capability_unadmitted` 形状、`listing_state` 派生）、部署前 5 项、部署后 3 项与 SYNTHETIC 夹具。

2026-10-18 **关联公司需求已评估**：[关联公司数据需求](2026-10-18-related-company-data-request.md) → [评估回执](2026-10-18-related-company-data-evaluation.md)。结论：第 2 层（产业链上下游）9 份年报 0 条，公开披露无密度；第 3 层（股权）9 只样本 16 条枚举内关系（2 持股 + 14 同控），另附 7 条枚举外边；建议先走静态 pilot（`2026-10-18-related-company-pilot.json`，as_of=2025-12-31），不建议现在开 `RelatedCompanies` op。字段语义：`controller_stake_pct` 是控制方→对象，不是主体→对象。

## 范围

- 运行事实只覆盖 2026-09-16 00:47–00:49（Asia/Shanghai）的本机 `127.0.0.1:18082`：两次运行 GetHealth 检查命令都在 dial 阶段超时，没有 HealthResponse、Capabilities，也没有已发送业务 RPC 的证据。
- 静态事实绑定详细文档末尾列出的原项目 `R` 与隔离开发树 `W=.worktrees/push-reliability-20260905` 文件 SHA；不把当前源码等同于当时运行制品。
- 只整理数据可用性、wire/投影/消费差异、来源身份、时间与单位、账户依赖和可执行验收。推送冷却、通用通知迁移和生产操作不在本交接中改动。

## 分类

| 分类 | 含义 |
| --- | --- |
| 运行证据缺失 | 端口或接口存在不等于 RPC、能力或真实业务批次可用 |
| 上游/协议合同待确认 | 客户端需要的字段或请求意图没有被实际 wire 明确表达，不能据此断言服务端不存在数据 |
| 客户端投影丢失 | wire/批次进入本项目后，转换器或兼容模型主动丢字段、批次身份或失败分类 |
| 消费口径不一致 | 数字存在，但期间、单位、issuer、集合或时点不足以支持业务比较 |
| 普通未配置/账户依赖 | 行情 gRPC 不能替代账户来源、搜索提供方配置或用户确认快照 |
| 已有保护、待运行验收 | 静态代码已有精确门或显式降级，尚未取得真实批次证明；不得当作待删除限制 |

## 问题索引

| ID | 优先级 | 时段 | 摘要 |
| --- | --- | --- | --- |
| GD-001 | P0 | 全时段 | 本机监听但 GetHealth 两次 dial deadline，运行能力未认证 |
| GD-002 | P0 | 集合竞价 | 涨停池 `TopStock.volume_ratio=None`，P-02 要求有限正量比后无合格行 |
| GD-003 | P0 | 盘中 | 涨停池 `main_net_yi=None`，连板和持仓旧分支直接排除；另一资金流 overlay 不能冒充所有路径已补齐 |
| GD-004 | P0 | 盘后 | Consensus 转换固定丢最近报告、日期和目标价，评级循环静态为空 |
| GD-005 | P0 | 盘后 | EPS 仅按同年比较，没有同报告期、预测年度、累计/单季口径和 issuer 绑定 |
| GD-006 | P0 | 盘后 | R03 新消息入口被账户依赖门无条件置为 `AccountMetricsIncomplete` |
| GD-007 | P1 | 盘后 | ProviderTopN 实际 wire 只有日期，本地 limit/filter 不是远端已接收字段；全市场排行仍是独立不可用合同 |
| GD-008 | P1 | 盘中 | T0 已有精确请求集合门和显式超龄标注；本轮未调用 T0 业务批次，不得误写成严格五秒硬拒或擅自收紧 |
| GD-009 | P1 | 盘后 | Economic 计划记录 limit/country，实际请求为 `{}`，意图与 wire 证据没有同层表达 |
| GD-010 | P1 | 盘后 | 搜索聚合吞 provider 超时/失败/空结果，外层只能得到空 Vec/Unknown，丢原始失败和调用身份 |
| GD-011 | P1 | 尾盘 | CloseCall 重读最新持仓快照，24h 判断截断且允许未来快照，最终 canonical 丢快照与行情批次 lineage |
| GD-012 | P1 | 盘中 | SectorTop 的板块 Gateway 返回 records-only，通知 canonical 只留展示数字和本机当前时间 |
| GD-013 | P1 | 盘中 | SectorAnomaly 合并两份板块榜与新闻文本，但最终 canonical 未保存两榜批次、原因字段或新闻归因输入 |
| GD-014 | P1 | 盘后 | Announcements 本地意图含 date/limit，实际 wire 为 `{}`，返回集合未绑定请求日/条数；详见补充 |
| GD-015 | P1 | 盘后 | BlockTrades wire 已带 codes/date，本地审计 hash 缺 date，成交行/单位/时点与固定投影未闭合；详见补充 |

## 使用边界

修复顺序应先恢复可验证的运行入口，再确认真实合同可提供什么，随后修客户端投影和业务口径，最后做逐业务真实批次验收。缺失值不能用 `0`、旧缓存或本机当前时间补造；不能覆盖 `source_at`、取消身份/新鲜度校验或把 `VerifiedEmpty`、Unavailable、普通未配置混成同一状态。

旧 8 月运营记录只作历史导航；未经当前运行证据核验，不写成今天仍故障。EMFILE 运行现象与已诊断的 SQLite 合法 FD 复用误拒绝是两个问题，根因尚未合并。

## 独立证据复核注记

2026-09-16 的独立复核逐项抽核了 GD-001～015 的关键 claim。复核期间并行开发已经使 `chain-macro-full-implementation-2026-09-15.md`、`news-virtual-side-routes-call-chain-2026-09-16.md` 以及 W 中 `grpc_source.rs`、`chain_post_close_macro_codec.rs`、`search_service/service.rs`、`pipeline/chain_analysis/preparation.rs` 的当前整文件摘要不同于交接记录的冻结 SHA；其他主交接所列快照仍匹配。原冻结 SHA 和运行时间窗保持不改，当前同名符号只用于交叉佐证，不能反向冒充原读取字节或当时运行制品。本次复核没有启动服务、调用 RPC、网络、数据库、Cargo 或监控。
