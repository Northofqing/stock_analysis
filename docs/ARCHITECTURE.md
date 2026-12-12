# Stock Analysis 当前架构

> 更新日期：2026-08-31  
> 基线：当前源码与 Cargo 依赖图；历史迁移文档不作为运行说明。

## 1. 总览

`stock_analysis` 是单 Cargo package 的模块化应用。生产市场数据来自仓库外的 provider-host；
本仓库只拥有客户端合同、传输、证据准入、业务分析、决策、审计和投递。

```mermaid
flowchart LR
    providers["外部金融/新闻 provider"] --> host["external provider-host"]
    host -->|"versioned gRPC\nmTLS + Bearer 可选"| client["grpc_client / grpc_contract"]
    client --> gateways["data_gateway"]
    gateways --> admission["identity / completeness / freshness / batch admission"]
    admission --> monitor["monitor / selection / review / decision"]
    monitor --> durable["durable delivery"]
    durable --> stores["SQLite / JSONL hash chain"]
    durable --> sinks["Feishu / webhook / other sinks"]
```

生产不包含第二条市场数据路径。gRPC 服务不可达、合同不匹配或证据不合格时，调用显式失败。

## 2. 进程和部署

本仓库的主要生产进程是 `monitor`。默认 `stock_analysis` CLI 复用相同 library，执行单次或
调度分析。provider-host 独立构建、发布和运行，不是本 Cargo package 的 target。

```mermaid
flowchart TB
    host["external provider-host"]
    bundle["client bundle\nCA / cert / key / token / connection"]
    probe["grpc_bundle_probe"]
    monitor["monitor"]
    db[("business SQLite")]
    delivery[("isolated durable-delivery SQLite")]

    bundle --> probe
    host --> probe
    bundle --> monitor
    host --> monitor
    monitor --> db
    monitor --> delivery
```

配置入口：

| 变量 | 含义 |
| --- | --- |
| `GRPC_MARKET_ADDR` | provider-host 地址，开发默认值为 `http://127.0.0.1:18082` |
| `GRPC_MARKET_CLIENT_BUNDLE` | 可选的 mTLS 与 Bearer 连接目录 |
| `DATABASE_PATH` | 主业务数据库 |
| `MONITOR_ENABLED` | 常驻 monitor 开关 |
| `STOCK_LIST` | 自选证券代码 |

不存在运行时 library/provider 选择开关。地址、认证或能力检查失败不能启用本地采集。

## 3. gRPC 数据通道

```mermaid
sequenceDiagram
    participant M as monitor/consumer
    participant G as data_gateway
    participant C as grpc_client
    participant H as external provider-host

    M->>G: typed capability request
    G->>C: operation + canonical parameters
    C->>H: authenticated gRPC query
    H-->>C: envelope + records or typed failure
    C-->>G: decoded provider-neutral DTO
    G->>G: identity, cardinality, time, freshness, evidence checks
    alt admitted
        G-->>M: GatewayBatch / domain value
    else rejected
        G-->>M: typed fail-closed error
    end
```

职责分配：

| 模块 | 职责 |
| --- | --- |
| `grpc_contract` | operation 目录、请求参数、schema 与版本约束 |
| `grpc_client` | channel、bundle 认证、deadline/retry、envelope 和错误解码 |
| `data_gateway::grpc_source` | 远程 operation wrapper 与 wire-to-domain 转换 |
| `data_gateway` 各领域模块 | canonical identity、批次一致性、新鲜度和业务准入 |
| `market_domain` | 本仓拥有的 provider-neutral 市场领域类型 |

provider 名称、source 与 batch ID 会沿 wire 和审计链保留。它们是数据身份，不是本地依赖。

## 4. 数据与决策边界

- 原始远程响应不能直接进入 selection、decision、risk 或 push。
- 缺失 provider/source/batch/time 不得由本地时间、数据库时间或默认值补齐。
- 实时 quote、order book 和 T0 在消费点重新执行新鲜度检查。
- complete empty 与 unavailable/partial/conflict 分开表达。
- 交易、决策和推送只消费已经准入的领域对象。
- ResearchOnly 搜索上下文不能提升为金融事实权威。

## 5. 持久化与投递

主业务 SQLite 保存市场准入、selection、portfolio、review 和业务审计。durable delivery 使用
物理隔离的 SQLite 和权威哈希链，负责 claim、lease、dedup、投递结果与恢复。JSONL 事件是
观察/回放投影，不替代权威数据库或投递审计。

投递链大致为：

```text
source-backed event
  → admitted domain fact
  → decision / render
  → durable claim
  → external sink attempt
  → receipt + audit completion
```

任何 append、sync、reconcile 或审计失败必须保持显式，不允许 logging-only 成功。

## 6. 主要模块

| 分组 | 模块 | 说明 |
| --- | --- | --- |
| 应用 | `app`, `cli`, `src/bin/monitor` | 模式选择、调度和生产编排 |
| 数据 | `data_gateway`, `data_provider`, `market_domain` | 远程数据准入、兼容 facade、领域类型 |
| 合同 | `grpc_client`, `grpc_contract` | 外部 provider-host 接缝 |
| 分析 | `pipeline`, `analyzer`, `strategy`, `indicators` | 规则与分析编排 |
| 选择 | `selection`, `opportunity`, `signal` | 候选、schema-v2、信号和审计 |
| 决策 | `decision`, `risk`, `trading`, `broker` | 决策支持、限制和 paper execution |
| 复盘 | `review`, `performance` | 日/周/策略复盘和归因 |
| 存储 | `database`, `portfolio`, `schema` | SQLite 与账户/持仓快照 |
| 投递 | `durable_delivery`, `notification`, `event` | 去重、租约、sink 与审计 |

## 7. 测试架构

生产 provider 实现不在本仓库测试图中。gRPC 集成测试通过生成的 server trait 启动一个
test-local tonic fixture：

```text
tests/support/grpc_fixture
  ├── provider-neutral canned payloads
  ├── fixture-only MarketDataService
  └── deterministic MarketEventService / EventHub
```

fixture 只在 integration-test crate 中编译，标的使用 `TEST_CODE` namespace。它不读取生产凭据、
不初始化生产 provider、不进入 library 或生产 binary。

关键验证命令：

```bash
bash scripts/check-no-magic-dependencies.sh all
cargo check --locked --offline --lib
cargo check --locked --offline --bins
cargo test --locked --offline --lib
cargo test --locked --offline --test grpc_channel_e2e
cargo test --locked --offline --test grpc_bridge_e2e
cargo test --locked --offline --test unified_data_architecture
```

## 8. 历史兼容

数据库 schema、wire payload、审计记录和历史设计文档中可能出现旧 provider identity 或旧模块名。
为保证既有数据可解码和审计可重放，这些持久化标识不会因实现迁出而批量改名。当前构建事实以
`Cargo.toml`、`Cargo.lock`、`src/lib.rs` 和静态依赖门为准。
