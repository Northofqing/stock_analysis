# 社保/养老金盘后推送：系统接入设计（op 68 已接通）

- 日期：2026-12-07
- 状态：**op 68 已接通（2026-12-07）**；Phase 1 独立 job 已跑通 live；2026-12-08 已接入 monitor 内置调度并重启（不再使用独立 launchd）。
- 关联验收：`docs/research/sec_holders/grpc-institutional-live-20261207.md`
- 关联研究：`docs/research/sec_holders/account-flow-5y-report.md`

## 1. 现状

- 已有：`scripts/sec_holders/push_report.py`，从 `institutional_holdings` PIT 生成飞书消息，支持 `--send`；2026Q3 实数据已发送。
- 已有：`scripts/sec_holders/grpc_institutional.py`（Python gRPC + mTLS + bearer）与 `after_close_job.py`（双期拉取、幂等、推送）。
- 已有：Windows ExternalV1 op 68 `InstitutionalHoldings`；2026-09-30 实拉 1,074 行，`complete=true`。
- 缺：Tier A 巨潮 PDF 未核对；养老金专属票名称覆盖不全；调度已进 monitor（2026-12-08）。

## 2. 目标数据流

```text
21:50 盘后触发（等当日日线入库后）
  -> gRPC InstitutionalHoldings(report_date, holder_types, cursor)
  -> 完整性校验（complete=true、页数、sha256）
  -> 写 institutional_holdings PIT（revision）
  -> 与上期 diff（new/increase/decrease/exit）
  -> 计算持仓/买入/卖出/收益
  -> 生成飞书简化消息
  -> monitor durable delivery / 或独立 job 审计
  -> 同一 revision 只推一次
```

### Phase 1 备选：bridge-local provider（能立刻接 gRPC，但要破例）

如果不等 Windows 上游，可以在 `stock-analysis-bridge` 内新增本地 `InstitutionalHoldings` provider：

- 新 RPC：`MarketDataService/InstitutionalHoldings`（local bridge proto）。
- 新 gateway：`data_gateway/institutional_holdings.rs`，按 `report_date` 调用东财 `RPT_F10_EH_FREEHOLDERS`，落原始字节 + sha256，1 rps。
- 新 handler：只读、只返回社会保/基本养老/养老金产品行；不接交易/风控。
- Mac 侧 `after_close_job.py` 用 grpcurl 调 bridge（gRPC），写 PIT 后推送。

代价：

- 这是**第二套采集路径**，与“不得新增第二套采集路径”冲突，需要用户明确破例并补 Gate A 登记。
- 需要重编译并重启 `com.northofqing.grpc-market-server`；monitor 不动。
- 证据仍是 Tier B，不替代巨潮 PDF Tier A。
- provider 的限流/分页/错误形状要单独验收。

如果用户接受这个代价，这是当前唯一能立刻做到“项目内盘后从 gRPC 取真实数据”的路径；否则只能等 Windows 上游 op。

## 3. 触发与窗口

- 每天 21:50（CST）由 **monitor 内置 scheduler** 检查；只在该季度披露后的窗口（5/9/11 月 1–10 日）执行，非窗口不跑。
- monitor 每 60s tick；窗口内 `run_after_close.sh` 若返回 `[no-op]`（日线未入库/非交易日）不写 marker，5 分钟后重试；实际成功后才写 `data/social_holdings_pushed/<date>`。
- 21:50 的选择依赖当日日线已入库（当前约 21:33 完成）；否则 `is_trading_day` 会误判为非交易日。
- wrapper 显式传 `--send`；手工 dry-run 直接调用 `after_close_job.py`，不走生产 wrapper。
- 自动窗口：5 月 1–10 日、9 月 1–10 日、11 月 1–10 日的**交易日**；分别对应 3/31、6/30、9/30 报告期。这样避开披露期内只有部分公司出表的半套快照。
- 手工可传 `--date YYYY-MM-DD` 指定报告期；仍会做分页完整性校验，但不保证所有公司已披露。
- 每个报告期只推一次；若来源重述（同一 report_date 的新 revision），推“修订版”，不重复推旧版。
- 报告期未披露：`report_not_published` -> 不推、不写 PIT、记录 no-op。
- 用户要求“每次盘后”可以保留每日探测；但**只有新报告期/新 revision 才推送**，避免每天重复同一份 Q3。

## 4. 数据与 PIT

- 表：`institutional_holdings(report_date, code, holder_name, holder_type, rank, shares, free_float_ratio, update_date, source_at, observed_at, raw_sha256, revision, ...)`。
- 主键：`(report_date, code, holder_name, revision)`；`revision` 由 `raw_sha256 + update_date` 派生。
- 只保留前十大可见持仓；不推断第 11 名以后，不补造未披露数据。
- 社保/基本养老/养老金产品按 `holder_type` 分开；不做模糊合并。
- 金额：`shares × report_date 收盘价`；收盘价来自已有日线，不用来源缺失值补。

## 5. 推送内容

沿用 2026Q3 模板，固定五段：

1. 持仓：社保股票数/市值；养老金新闻口径/覆盖；公积金无 A 股。
2. 买入：股票级新进/增持数；Top 3 社保 + Top 3 养老金（代码/名称/金额/行业/账户）。
3. 卖出：股票级减持/退出数；Top 3 社保 + Top 3 养老金。
4. 收益：本期新买 mark-to-market；本期已了结卖出；五年跟披露基线（No-Go）。
5. 口径：Tier B、top10 可见、披露后跟随、非账户真实收益。

字数目标 < 1,500 中文字符；不推 154 只全表，明细落盘。

## 6. 幂等与审计

- 幂等键：`report_date + revision + message_hash`。
- 同一键已发送 -> 跳过；内容变化 -> 新 `message_hash`，推修订版。
- 审计：`report_date`、`revision`、`raw_sha256`、`page_count`、`complete`、`message_hash`、`message_id`、`sent_at`、`outcome`。
- 发送走 `magiclaw` 弱回执；记录 `message_id`。monitor 内接 durable delivery 时，复用现有 `push.delivery.audit`。
- 失败：发送失败不标记已推；重试由 job 的 durable 状态控制，不无限重发。

## 7. fail-closed

以下任一情况：**不推送、不写 PIT、记录原因**：

- gRPC op 不存在 / `upstream_unavailable` / `rate_limited` 超过重试。
- 分页未到 `complete=true`，或页数/行数异常。
- `raw_sha256` 缺失或与原始字节不符。
- `report_not_published`。
- 来源 schema 变化（字段缺失、holder_type 未知）。
- 推送模板生成失败/消息为空。

绝不允许：
- 回退东财直连抓取。
- 用旧季度快照冒充新季度。
- 把 `HolderCounts` 户数当持仓。
- 空结果当“没有变化”推送。

## 8. 接入方式（推荐顺序）

### Phase 0：Gate A（当前）

- 对端实现 `InstitutionalHoldings`；Mac 侧只写契约与 fixture，不接生产。
- 研究侧继续手动 `push_report.py`，明确标注“手动/Tier B”。

### Phase 1：独立盘后 job（shadow）

- 新增 `scripts/sec_holders/after_close_job.py`：21:50 触发，调用 gRPC，写 PIT，生成消息；`--dry-run` 只落盘不发，`--send` 才发送。
- 先用 fixture/历史 2026Q3 回放，确认分页、diff、幂等、模板。
- 不接 monitor，不影响现有推送。

### Phase 2：monitor 集成

- 在 monitor 盘后调度中加一个独立 job（非交易/非风控路径），复用 `feishu_cli` 与 durable delivery。
- 只读 gRPC/PIT，不碰交易、风控、持仓。
- 独立开关 `SOCIAL_HOLDINGS_PUSH_ENABLED`；默认关闭，配置后才跑。
- 先在 shadow 模式跑一个披露窗口，人工核对消息；再开启 live。

### Phase 3：Tier A

- 20 只票巨潮 PDF 逐字段核对；`AnnouncementDocument` Gate A 另走。
- Tier A 通过后，才把“社保/养老金持仓”标为已核对；推送仍标 Tier B/A。

## 9. 验收

- [x] gRPC 分页完整，`complete=true` 才写 PIT（2026-09-30 live 500/500/74）
- [x] 2026Q3 live 1,074 行与 PIT 行数一致；尚未做 20 个 holder-stock 与东财原始逐字段抽查
- [x] 同一 revision 重跑不重复推送；内容变化推修订版（state `2026-09-30:1074:...`）
- [ ] 未披露/空/部分失败均不推送，日志有 reason_code（`report_not_published` 已实测；部分披露仅靠截止后窗口规避）
- [x] 消息 < 1,500 字（954 字），Top 买卖/持仓/收益齐全
- [x] 不新增东财直连；不把 `HolderCounts` 当持仓
- [x] 盘后 21:50 由 monitor scheduler 触发；wrapper 传 `--send`；非窗口 no-op
- [ ] monitor release 重启后实际跨窗口运行一次（当前只做了编译/启动验证）

## 10. 当前实现状态（2026-12-07）

- 已写：`scripts/sec_holders/grpc_institutional.py`（Python gRPC、mTLS、bearer、分页、PIT 校验）、`after_close_job.py`（双期拉取、截止后窗口、幂等、推送）、`push_report.py --source institutional`。
- **monitor 内置调度**：`src/bin/monitor/main.rs` 新增 `social_holdings_push_scheduler`，每 60s tick，交易日 21:50 后调用 `scripts/sec_holders/run_after_close.sh`；wrapper 显式 `--send`。不再依赖 launchd。
- **构建约束**：release 必须带 `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=/Users/zhangzhen/.local/share/stock-analysis-runtime` 构建；该值是编译期生产根，漏掉会绑定到仓库 `data/stock_analysis.db`（已实测：错误 binary 日志显示仓库路径，不能上线）。启动后以 `bound root mode=production path=<运行根>` 为准。
- 已用 **live op 68** 回放 2026Q3：1,074 行（social 746 / basic 190 / product 138），`complete=true`；PIT 写入 1,074 行；消息 954 字。
- 已发送：`message_id=52fbcc11-2ebf-4f52-a1de-88447d5f8615`；state revision `2026-09-30:1074:ac00976c9d07d991`。
- 2026-12-08 重新编译 release 并重启 monitor 后，调度由 monitor 自己持有，进程重启会重新启动 scheduler；同一天 marker `data/social_holdings_pushed/<date>` 防重复。
- 生产进程已由 `com.stockanalysis.monitor` LaunchAgent 托管（2026-12-08 17:53 加载，PID 62611）；独立社保 launchd plist 已删除，避免重复调度。
- 端点：默认 `127.0.0.1:50052`；mTLS/bearer 默认读运行根 `client-bundle/`。
- 验收细节：`docs/research/sec_holders/grpc-institutional-live-20261207.md`。

## 11. 剩余决策 / 未做

1. 是否把 `contracts/external_v1_current/` 替换为 `2026-12-07.2/public/` 并重生成 Rust stub（当前 Python 用新 bundle，Rust 契约仍旧）。
2. 是否接受“披露截止后 10 天内推送”的延迟；若要披露期内推送，需要上游提供“全市场已披露计数”才能避免半套快照。
3. 是否补养老金专属票名称（当前 1,074 行中 75 行 `name=code`）。
4. Tier A 巨潮 PDF 20 只逐字段核对，仍未做。
