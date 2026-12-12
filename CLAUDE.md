# 项目上下文

A 股行情消费、新闻分析、持仓监控、机会识别、受控推送与盘后复盘。协作规则见 [AGENTS.md](AGENTS.md)；
构建/测试/工具命令见 [README.md](README.md)，monitor 参数以 `cargo run --bin monitor -- --help` 为准。

## 架构（目录即边界）

| 区域 | 路径 | 非显然事实 |
| --- | --- | --- |
| 推送 | `src/push_foundation/` `src/durable_delivery/` | counted kind 走 `push_counted_with_binding`；generic governor 对 counted 拒绝（fail-closed） |
| 数据库 | `src/database/` `src/selection/` | diesel + rusqlite 双栈；selection_v2 规模最大 |
| monitor | `src/bin/monitor/` | 数据模式、新闻、竞价、复盘、counted 接线的宿主 |
| 交易 | `src/trading/` | 虚拟盘 paper：FIFO 批次账本、T+1、最小手数；无真实券商接入 |
| 行情准入 | `src/data_gateway/` `src/market_analyzer/` | fail-closed：Admitted\* + BatchEvidence |
| 研究链 | `src/signal/` `src/opportunity/` `src/review/` `src/decision/` `src/risk/` `src/indicators/` `src/news/` | indicators 已实现但未接入下单 |
| gRPC | `src/grpc_client/` `src/grpc_contract/` `contracts/` | LocalBridgeV1 / ExternalV1；上游 provider 在本仓之外 |

## 运行事实

- 生产 monitor 是 `scripts/deploy_monitor_manual.sh` 用 double-fork + `setsid()` 拉起的独立会话进程，pid 写在运行根 `monitor.pid`；LaunchAgent 已于 2026-12-09 按用户决定停用（plist 改名 `*.disabled-20261209-manual`）。仓库源码不会自动进入运行根。
- 部署只走 `scripts/deploy_monitor_manual.sh`：构建 → 校验 build root → 停旧进程 → 安装 → 独立会话启动。shell 直启由 `tools/compliance/lib/check_no_nohup_monitor.sh` 拦截（会话退出会带走进程组，nohup 挡不住）。
- 改 `src/` 或 `config/` 会让 selection activation 失效，monitor 启动时 hash 不匹配即 fail-closed；重签用 `selection_activation_prepare print-activation`，`effective_from` 必须是未来时刻。
- 账户口径：paper ledger 是独立 epoch；真实快照只提供现金与数量，市值按 `stock_daily` 收盘重算。
- 接线类改动先穷举受影响的 dispatch 家族再实现，交付前跑 `monitor --test --push-dry-run`。
- durable 层 `Uncertain` 决策要人工用 `resolve_stale_uncertain` 裁定；冷却头 `Uncertain` 会永久阻塞新决策。
- T-14/T-15 依赖真实券商回报的 feed 缺失，保持禁用。
- 上游数据问题与跨端交接记录在 `grpc_handoffs/`；已知缺陷清单见 `docs/audits/2026-09-21-系统评估.md`（B 档需产品决策）。
