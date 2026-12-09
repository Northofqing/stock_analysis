# 2026-12-08 三轮自主优化记录

起点：`8926d1912`；工作区已有 57 个未提交改动，先保留，不回滚、不覆盖。
范围：以可独立验证的社保/养老金生产链路为主，同时做全仓静态审计；Rust 全量测试仅作为基线，不在未定位的失败上强行改代码。

## 基线（Round 1）

| 项目 | 数值 |
| --- | --- |
| Rust 源文件 | 1,043 |
| Rust LOC | 877,698 |
| 集成测试文件 | 49 |
| `#[cfg(test)]` 文件 | 603 / 180,483 LOC |
| TODO/FIXME/legacy | 2,543 处 |
| `allow(dead_code/unused)` | 175 处 |
| 精确重复 Rust 文件 | 0 |
| `scripts/sec_holders` | 31 个脚本 / 5,182 LOC |
| `push_report.py` 基线 | 9.91s / 963 字消息 |
| `push_report.py` cProfile 主耗时 | `prefetch_closes` 9.80s（原 `close` 逐票查询） |

`cargo test --lib` 基线：11m24s 编译；执行期出现 9 个既存 FAILED（`data_gateway` / `attribution_reports` / `daily_change_review` 等），不是本轮 Python 改动引入；记录为既存失败，不伪称全绿。

## 审计结论

- **50% 删除不可执行**：1,043 个 Rust 文件不是重复文件；`archived_external_*` 是兼容解码器，`push_templates/p05_*` 被父模块引用，数据库 schema 版本是迁移面；删一半会破坏生产功能，违反验收原则。
- 可证明无用的只有生成物：`scripts/**/__pycache__` 70 个 `.pyc`（约 1.1MB）与 `.DS_Store`；已清理。
- 一个无引用的构建依赖：`[build-dependencies] toml` 被 cargo 明确报告 `unused dependency`，已删除；运行时 `toml` 仍保留（`src/config.rs` 使用）。
- `src/bin/monitor/metrics.rs` / `recovery.rs` 未被 `main.rs` 声明，是 INACTIVE prototype；因架构文档/证据 manifest 仍引用它们，本轮只标记为候选删除，不单方面删除证据。
- `data` 2.9G、`docs` 27M、`target` 24G 属于运行/构建/证据资产，不作为“冗余代码”删除。

## Round 1 实际改动

1. 删除 70 个 `__pycache__` 文件（可再生成，无行为变化）。
2. 删除 `Cargo.toml` 的未使用 build-dependency `toml`（cargo 警告为依据）。
3. 清除 `scripts/sec_holders` 中已废弃的 grpcurl 路径（上一轮已完成的 Python gRPC 迁移的一部分），保留 `--fixture` 回放。

## Round 2 实际改动

### 性能
`push_report.py` 原来对每只股票、每个动作单独查 `stock_daily.close`；2026Q3 约 1,074 次查询，cProfile 中 `prefetch_closes` 9.8s。改为：

- 按报告日一次性批量取收盘价（500 个代码一批，`date=?` 精确日；停牌/非交易日落回逐票查询）
- 批量预取买入股票的 `pct_chg` 序列
- 结果：墙钟 9.91s -> 3.42s（首次优化后；热缓存最终复测 1.32s，同一数据、同一消息；cProfile 12.91s -> 1.58s）

### 逻辑
- `after_close_job.revision` 从 `count + sum(shares) + max(notice_date)` 改为对全部 `(code,rank,holder_name,holder_type,shares,ratio,notice_date,revision)` 排序后 sha256；总股数不变但持有人/排名变化也会触发修订版，不再静默漏推。
- 买卖动作的持有人标签改为按方向取当期/上期持有人，避免“新进”显示已退出账户。
- `institutional_holdings` 增加 `(report_date,holder_type,code)` 索引；1,074 行改用 `executemany` 单事务写入。

### 验证
- Python 回归：13/13 OK（新增 2 条 job 逻辑测试：自动窗口、revision 组成变化敏感性）
- `grpc_institutional.py --fixture` 写临时 panel 副本：1,074 行、600031 shares/rule 列映射正确、索引存在
- `push_report` 改动前后消息体 diff 为空（数值/文案未变）
- `cargo test --lib` 基线 9 个既存 FAILED，见上；本轮未改 Rust 业务代码，不宣称修复
- `cargo check --lib` / build-dep 删除验证：待补

## 未做 / 边界

- 巨潮 PDF Tier A 未做。
- Q4/2027 年报 rollover 未用真实数据回放。
- `metrics.rs` / `recovery.rs` 候选删除未执行（保留文档和证据链）。
- Rust 全量测试未全绿；本轮不把既存失败包装成通过。

## Round 3 独立审查后的修复

- **严重**：`after_close_job` 原先在 `--send` 缺失时也写 `push_state.json`，一次 `--force` dry-run 会让后续真正发送被 `revision unchanged` 静默跳过。已改为只有发送确认 `[send] exit=0` 才写 state；`--init` 仍显式写 state。
- `meta` 的 report_date 写入从 fetch 前移到成功 fetch + prev 非空校验之后，失败不留下脏日期。
- `prev` 现在固定用 `prev_quarter(date)`，不再从可能含手工日期的 `meta` 邻接项推断；prev 为空直接 fail-closed。
- `grpc_institutional.validate([])` 现在返回 `empty holdings result`，空页不再写 PIT。
- `extract_proto_page` 兼容页对象（`records` 嵌套）而不是抛 `TypeError`。
- `ensure_panel` 写新报告期时修正 `stock_period.hould_num` 语义：存 `count(distinct holder_name)`，股数写 `total_shares`，不再把持股数塞进户数字段。
- `write_pit` 在删除/覆盖前做行数异常检查：当前快照 `< 上一期/上一 revision 的 80%` 或 `<100` 行直接 fail-closed，防止截断快照把“全部退出”推给用户。
- `revision` hash 纳入 `name`、`holder_type_rule_version`、`provider`，名称修正也会触发修订版。
- 养老金 Top 名称/行业从本地 `news_pension_2026Q3.csv` 回填，002475/300475/300857 不再显示纯代码；该 CSV 是研究产物，不是新增采集路径。
- 验证：13/13 Python tests OK；`push_report` 消息体在数值上保持不变（仅新增名称/行业），最终热缓存 1.32s。
- 生产调度修复：`run_after_close.sh` 现在显式传 `--send`；触发从 16:30 改到 **21:50**，因为当日日线约 21:33 才入库，16:30 的 `is_trading_day` 必然误判 no-op。**2026-12-08 已改为 monitor 内置 `social_holdings_push_scheduler`，独立 launchd plist 已删除**；release 必须带 `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=<运行根>` 构建（漏掉会读主仓 DB，已实测拦截）。
- 部署验证：release 17:44 构建；运行根 binary sha256 `6ecfb8b6...`；launchd `com.stockanalysis.monitor` 已加载，PID 62611 启动日志 `bound root mode=production path=/Users/zhangzhen/.local/share/stock-analysis-runtime`，17:57:06 出现 `[社保推送] 调度启动`；当前未到 21:50，尚未跨窗口实跑。

