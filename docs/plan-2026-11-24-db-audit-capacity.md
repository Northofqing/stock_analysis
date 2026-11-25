# 数据库/审计承载方案（2026-11-24，待评审）

## 1. 结论先行

**不建议换数据库引擎。** 当前问题是审计同步写放大、单写库竞争、启动全链校验，
不是 SQLite 的吞吐上限。建议按三阶段处理：

1. **P0（0.5 天）**：卡死现场采集 + 审计/成员查询计时，不改变任何行为；
2. **P1（2–3 天）**：L2 成员 TTL 缓存、`board_member` 批量单事务、降写放大；
3. **P2（1.5–2 周）**：审计分段归档，主库只保留热链，启动校验热段 + 段根锚点。

P3（审计独立库/服务）只在 P1/P2 观测后仍不满足 SLO 时立项；全库换 PostgreSQL 不建议。

## 2. 事实与证据（2026-11-24）

- 主库 6.5 GiB，`page_count=1,698,750`、`page_size=4096`、`freelist=0`；
  WAL 约 3.8 MB；磁盘余量 216 GB。
- `data_acquisition_audit` 7,701,691 行，`audit_chain` 同规模；
  审计相关占用约 4.17 GB（审计表 1923 MB、链 1315 MB、链索引 613 MB、
  provider 索引 317 MB），约占全库 60%。
- 近 10 日审计写入 63k–87k 行/天，按行均约 540 B 估算约 40 MB/天；
  磁盘可撑很久，但同步写与锁竞争随行数线性加重。
- monitor 启动 `startup_health_check` 约 207 秒（含全链校验）；
  桥关闭跳过开关时实测 13 分钟。重启本身就是 4–13 分钟的可用性风险。
- 2026-11-23 15:40 前后，monitor pid 24550 卡死约 21 小时、98.5% CPU；
  `sample` 栈停在 `BoardDataGateway::memberships_blocking` →
  `SqliteConnection::transaction_sql`。根因未定，现场已随重启丢失。
- monitor 与桥共库共写；审计是 BR-159 同步 fail-closed：审计写失败，本次采集必须失败。

## 3. 目标与非目标

目标：
- 15:40 观察池、09:25 竞价、盘后复盘不再因 DB 写路径卡死；
- 审计语义不变：同步、可验证、失败关闭、不丢链；
- 重启启动校验回到可接受时间（目标 ≤90 秒）；
- 主库增长可控，保留完整历史可追溯。

非目标：
- 不把审计改成异步队列；
- 不在没有跨库 receipt 的情况下拆审计库；
- 不为“看起来更快”放宽 fail-closed；
- 本轮不做全库 PostgreSQL 迁移。

## 4. 架构不变量（任何阶段都不能破）

1. 数据采集返回前，BR-159 审计必须已提交；审计失败 → 该次采集失败。
2. 审计 hash chain 必须可全量验证；分段后仍能用“段根哈希”串起历史。
3. 同一业务事实不能出现两份互相矛盾的审计。
4. 监控/桥任一方不能因性能优化绕过证据准入。
5. 所有降级必须显式（reason_code/日志），不能静默继续。

## 5. 方案对比

| 方案 | 内容 | 工期 | 风险 | 结论 |
|---|---|---|---|---|
| A. 只调参 | busy_timeout、WAL、索引 | 0.5 天 | 低 | 不够，21 小时卡死不是超时参数能解释 |
| B. 降写放大 | L2 成员缓存、批量写、计时 | 2–3 天 | 低 | 先做，收益最大/风险最低 |
| C. 审计分段 | 热链 + 冷段归档 + 段根锚定 | 1.5–2 周 | 中高 | 建议作为主方案 |
| D. 审计独立库/服务 | 跨库 receipt/outbox | 3–4 周 | 高 | 仅在 B+C 后仍不达标时做 |
| E. 全库 PostgreSQL | 全量迁移 | 4–8 周 | 很高 | 不建议当前阶段做 |

## 6. 推荐实施计划

### P0：先拿到根因证据（0.5 天，不改行为）

- 新脚本 `scripts/capture_hang.sh`：满足任一条件即采集：
  (a) 主循环 10 分钟无新日志；(b) 进程 CPU >80% 且 10 分钟内无新审计行 /
  无 `watch_pool` marker。采集 monitor 与 bridge 的 `sample`、`lsof`、
  DB/WAL 大小、`PRAGMA` 状态、当前 CPU；默认只采集，不自动重启。
- P0 必须回答的问题：卡死是 **CPU 自旋**（98.5% CPU 更像自旋/病态循环）
  还是 **锁等待**（应接近 0% CPU）；若是自旋，具体在审计写、批量写还是
  SQLite checkpoint。
- 代码计时（随下一次构建）：
  - `record_data_acquisition`：连接等待、BEGIN、audit insert、chain insert、COMMIT；
  - `memberships_blocking`：每个 code 的开始/结束/耗时；
  - `build_from_ranking`：每板块 records/写入耗时；
  - 超过 1 秒打 WARN，带 capability/code。
- 验收：一次真实 15:40 观察池跑完后，能回答“哪一段最慢、是否等锁”。

### P1：降写放大（2–3 天，范围以 P0 证据为条件）

- **P1a（可独立先做，已知低效）**：
  - `board_member` 写入改为单事务批量（当前逐行 autocommit）；
  - L2 概念索引成员查询加 TTL 缓存（建议 1 小时，可配置）：
    - 缓存键 code；缓存值必须保存**原 Admitted 批次 + 原 audit id**；
    - 命中时返回同一批次/同一 audit id，让下游证据门仍看到有效准入，
      不能变成“命中无证据”；
    - 过期后重新采集并更新；跨日强制失效；不跨进程共享。
  - 日志轮转/截断：monitor stderr 4.3 GB、桥 916 MB，同轮处理；
    新日志带日期前缀或按日文件，避免跨天 grep 陷阱。
- **P1b（只在 P0 证明与写竞争/批量写相关后做）**：
  - 调整批量大小、写事务边界、checkpoint 策略；
  - 若 P0 指向病态自旋而非锁竞争，P1b 不以“降写放大”名义继续。
- 批量单事务上限不能拍脑袋：以桥写延迟 p99 为约束，单批 rows/持锁时间
  双阈值，超限拆分。
- 验收：
  - 15:40 观察池在 15:50 前完成；
  - 审计写入 p99 < 1 秒（新增计时）；
  - 无 `database is locked` 新增尖峰；
  - 审计行数/天下降（目标 ≥50%）。

### P2：审计分段归档（1.5–2 周）

- 热链窗口（按启动 SLO 反推）：
  - 现表 7.7M 行、启动全链约 207s，近似线性；
  - 90 天 ≈ 6.3–6.8M 行（现表 82–88%），只能降到 ~170–180s，达不到 ≤90s；
  - **热校验窗改为 30 天**（≈1.9–2.6M 行，预期 ~60–75s），
    90/180 天只作为归档保留期；
  - 若坚持 90 天热窗，P2 必须同时实现“段根锚点增量校验”，否则 SLO 无效。
- 旧段迁移到归档库/文件，记录段起止 id、段根 hash、行数、校验和；
- 主库保留“段锚点表”，启动校验 = 热段全链 + 每个冷段根 hash；
- **边界不变量**：热链第一条 `previous_hash` 必须等于最新冷段段根 hash；
  增加“模拟归档后跨热冷全链校验”测试，防止边界断裂。
- 归档过程可重入、可中断，失败不删除源数据。
- 迁移：先在主库副本上跑全量归档 + 双读校验，再安排停机窗口切换；
  切换前备份，保留回滚路径。
- 验收：
  - 冷段逐段校验和与原链一致；
  - 启动 `startup_health_check` ≤90 秒；
  - 审计查询可按 id/时间跨热冷拼接；
  - 归档后主库体积下降 ≥50%。

### P3（可选）：审计独立库/服务

触发条件：P1+P2 后仍出现 15:40 卡死，或审计写入 p99 持续 >2 秒。
- 设计跨库 receipt：业务事务提交前写入审计库并拿到 receipt；
  失败则业务回滚；不允许“先业务后异步审计”。
- 工期 3–4 周，需单独 Gate A。

## 7. SLO 与验收口径

- 15:40 观察池：15:50 前完成并落 marker；连续 5 个交易日。
- 09:25 P-02：09:30 前有终态（Delivered 或明确失败）。
- 审计写入 p99 <1 秒；`database is locked` 每小时 <1 次。
- monitor 启动 ≤90 秒；桥启动 ≤3 分钟（保留 SKIP 全量校验开关）。
- 主库增长分两项：审计相关 <50 MB/天；全库（含日线/新闻）单独设阈值，
  不能混为一个数字；归档后热库目标 <3 GB。
- 任何卡死：10 分钟内被 capture 脚本记录，不丢现场。

## 8. 风险与回滚

- 缓存导致成员数据过期：TTL 可配，命中时记录 evidence 时间；跨日强制失效。
- 批量写事务变大：限制单批条数/板块数，失败整批回滚并保留错误。
- 分段迁移错链：只允许“复制→校验→切换”，禁止原地删除；保留原库备份。
- 拆库跨事务失败：必须 receipt + 补偿/回滚，不能吞错。
- 回滚：P1 关缓存/回退单行写；P2 切回原库并保留归档只读。

## 9. 需要你拍板

1. 是否批准 P0+P1 立即做（2–3 天，低风险）？
2. 热链校验窗改为 30 天是否同意（归档保留期可 90/180 天）？
   若要 90 天热窗，需同时批准 P2 的增量校验。
3. P2 是否按“先副本演练、再停机切换”推进？可接受多长停机窗口？
4. P3 是否只作为触发式备选，不预先立项？

## 10. 已批准的快速路径（2026-11-24）

用户批准先做 4–6 小时版本，目标是在不改变 BR-159 审计语义的前提下，
尽快降低 15:40 观察池的写放大与锁竞争。

### 范围（P1a）

1. L2 概念索引成员查询加 1 小时 TTL 缓存：
   - 缓存值保存原 Admitted 批次 + 原 audit id；
   - 命中返回同一证据，不产生“无证据命中”；
   - 跨日强制失效，不跨进程共享。
2. `board_member` 写入改为单事务批量：
   - 单批 rows/持锁时间设上限，超限拆分；
   - 以桥写延迟 p99 为约束，不拍脑袋。
3. 审计/成员查询计时日志：
   - `record_data_acquisition` 各阶段耗时；
   - `memberships_blocking` 每 code 开始/结束；
   - 超过 1 秒 WARN，带 capability/code。
4. `scripts/capture_hang.sh`：10 分钟无日志或高 CPU + 无新审计时采集
   monitor/bridge sample、lsof、WAL、PRAGMA、CPU；默认不自动重启。

### 明确不做

- 不改审计为异步；
- 不拆库、不迁移表；
- 不放开启动全链校验；
- 不把 P1a 宣称为“已根治 21 小时卡死”。

### 部署与验收

- 开发 4–6 小时；收盘后构建部署（不在盘中重启）。
- 验收：
  - 次日 15:40 观察池 15:50 前完成并落 marker；
  - 审计写入 p99 <1s（新增计时）；
  - `database is locked` 无新增尖峰；
  - 审计行数/天下降（目标 ≥50%）；
  - capture 脚本在人为制造 10 分钟静默时能产出完整现场。
- 回滚：缓存可关（TTL=0），批量写可回退单行提交；均不涉及数据迁移。

### 后续

- 若次日仍卡死：用 capture 现场判断自旋 vs 锁等待，再决定 P1b/P2；
- 同库热/冷分表（30 天热窗）作为下一步，仍需副本演练后再切。

## 11. 根因更正（2026-11-24 10:54 capture）

此前把卡死归因于 `memberships_blocking`/SQLite 写锁，是**基于过滤后的浅栈误判**。
完整 sample（`data/hang_captures/20261124-105412/monitor.sample.txt`）显示：

- 最热线程是 `tokio-rt-worker`（3324/3324 samples）：
  `append_audited_global_critical_news` → `has_base` →
  `validate_news_ai_assessment_chain` / `critical_strength::validate_scores` /
  `load_rows` → 对每行 `load_frozen_recovery_fact` + `news_base()` 解析。
- `append` 内还再次 `rows()` + `validate_rows()` 全表回读。
- 表内约 6.5 万行，单条 global critical 新闻 append 变成 O(n) 全表校验，
  98% CPU 自旋；与 SQLite 锁/board membership 无关。

因此：
- 4–6 小时 P1（L2 缓存 + board_member 批量）**不解决这个卡死**；
- 审计分库/分段也不是当前首因；
- 需要先修 `has_base`/`append` 的全表验证路径：
  side table `(source_provider, source_item_id, text_revision_hash, assessment_id)`
  + 唯一索引；append 同事务维护；`has_base` 按键查询；迁移回填 65k 行；
  保留单行精确回读，去掉全表 `rows()+validate_rows()`；加单次 append 预算。

## 12. global critical 卡死的完全修复方案

### 12.1 目标

把单条 `append_audited_global_critical_news` 从 O(n) 全表校验改为
O(log n) 索引查询 + O(1) 尾部校验；保留现有证据语义：

- 同一 source（provider + item_id）不得重复写入；
- 同一文本 revision 跨 purpose 也不得重复；
- 审计/证据链仍可全量验证；
- 写入后仍做精确单行回读；
- 任一步失败 → 本次 append fail-closed。

### 12.2 数据模型

新增 side table（名字可定）：

```sql
CREATE TABLE news_ai_base_index (
    purpose TEXT NOT NULL,              -- equity / global_critical
    source_provider TEXT NOT NULL,
    source_item_id TEXT NOT NULL,
    text_revision_hash TEXT NOT NULL,   -- NewsBaseIdentity 的文本 revision 哈希
    assessment_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (...),
    UNIQUE(purpose, source_provider, source_item_id),
    UNIQUE(text_revision_hash, assessment_id)
);
CREATE INDEX idx_news_ai_base_text ON news_ai_base_index(text_revision_hash);
```

- `has_base` 改为两条索引查询：
  1. `SELECT 1 FROM news_ai_base_index WHERE purpose=? AND source_provider=? AND source_item_id=?`
  2. `SELECT 1 FROM news_ai_base_index WHERE text_revision_hash=?`
- 不再 `load_rows`、不再逐行 `load_frozen_recovery_fact`、不再逐行 `news_base()`。

### 12.3 append 事务

在现有 `immediate_transaction` 内：

1. 校验 fact/identity；
2. 索引查重（上面两条）；
3. 取尾行（`ORDER BY seq DESC LIMIT 1`）校验 `previous_hash`/尾 hash；
4. 插入 `news_ai_global_critical_v1`；
5. 同事务插入 `news_ai_base_index`（唯一约束兜底并发）；
6. 按 `seq` 回读刚插入行，逐字段精确比较；
7. COMMIT 后才 mint token。

去掉每次 append 的 `validate_news_ai_assessment_chain`、`critical_strength::validate_scores`、
`rows()`/`validate_rows()` 全表调用；全链校验只在启动和显式审计任务执行。

### 12.4 迁移与回填

- schema migration 创建侧表 + 唯一索引；
- 一次性回填 6.5 万行 global + 现有 equity assessment：
  - 分批 1000 行，解析 evidence/recovery fact，写入侧表；
  - 每批校验计数/哈希，失败可重入；
  - 回填完成后记录 `migration_version`；
- 回填期间写路径 dual-write（旧表 + 侧表），读路径先用旧逻辑；
- 回填完成并双读比对后，切换 `has_base` 到索引路径；
- 回滚：保留旧表，关闭索引读开关即可回旧逻辑；侧表可重建。

### 12.5 启动校验

- 启动时仍做 global critical 全链校验（6.5 万行，秒级到分钟级）；
- 侧表一致性校验：行数、唯一键、抽样 1000 条与 evidence 对账；
- 不一致 → fail-closed，不进入服务。

### 12.6 测试与验收

单元/回归：
- 同 source 重复 append → 拒绝；
- 同文本不同 item / 跨 purpose → 拒绝；
- 文本 revision 变化 → 允许但索引更新；
- 并发 append → 唯一约束只允许一条；
- 尾 hash 被篡改 → 拒绝；
- 迁移回填幂等，重复跑不重复插；
- 旧路径与新路径对同一批 fixture 的判定完全一致。

性能：
- 10 万行 fixture 下 append p99 <100ms；
- `has_base` 不出现全表扫描（EXPLAIN QUERY PLAN 断言走索引）；
- 1000 次连续 append 无 CPU 尖峰。

生产验收：
- 观察 3 个交易日，global critical append 无 >1s；
- monitor CPU 不再因 news 写入长时间 >80%；
- 审计链全量校验仍通过。

### 12.7 与数据库容量方案的关系

- 本修复解决“卡死”，不解决审计表 7.7M 行的启动/磁盘问题；
- 两者独立推进：先修 global critical（1–2 天），再做审计热/冷分段（P2）。

### 12.8 评审检查点落地（2026-11-24）

1. **尾部链接校验必须保留**
   - append 事务内仍执行：取链尾 `ORDER BY seq DESC LIMIT 1`，
     校验 `previous_hash == 链尾.record_hash`，并重算链尾 hash；
   - 只去掉全表 `validate_rows`；全量校验移到启动/周期审计任务；
   - 若链尾缺失或 hash 不符 → fail-closed，不插入。

2. **枚举并维护所有写路径**
   - 写 `news_ai_global_critical_v1` 的路径：`append`、recovery 写入、
     supersede、frozen_recovery_fact 回填；
   - 每条路径在同一事务内维护 `news_ai_base_index`；
   - 新增对账 job：`side table distinct keys == 主表解析出的 distinct keys`，
     每日/启动后跑一次，差异即报错，不静默修复。

3. **唯一约束冲突 fail-closed**
   - 冲突按“重复（duplicate）”显式返回，禁止 `INSERT OR IGNORE`；
   - 并发下唯一索引是最后防线，冲突不能吞掉；
   - 错误要带 purpose/provider/item_id，便于审计。

4. **迁移双读门**
   - 回填 65k 行后、切换读路径前，必须跑：
     “索引 `has_base` vs 旧全表 `has_base`”逐条一致；
   - 回填可重入、分批、失败可续；
   - 双读不一致 → 不切换，保留旧路径。

### 12.9 回归 guard（防第三次复发）

- 新增测试 `append_sql_count_is_independent_of_table_size`：
  在 1k 行与 100k 行 fixture 上执行同一条 append，
  统计 SQL 语句数/查询次数，必须恒定（不随表增长）；
- 新增 `EXPLAIN QUERY PLAN` 断言：`has_base` 两条查询必须走索引，
  不允许 `SCAN news_ai_global_critical_v1`；
- 代码审查规则：任何 append/lookup 路径出现
  `rows()`/`load_rows()`/`validate_rows()` 全表调用，必须说明为何不随表增长，
  否则拒绝。

### 12.10 系统性教训

10-28 的 `validate_rows` 全表重扫（2.7 万行）与 11-24 的
`has_base`/`append` 全表校验是同一类 bug：缓存只盖住一条读路径，
写路径/前置校验绕过缓存。以后新增缓存必须同时覆盖：
读路径、写前 barrier、写后回读；并用 12.9 的 SQL 计数测试兜底。

### 12.11 残余风险清单

| 风险 | 级别 | 说明 | 缓解 |
|---|---|---|---|
| 语义不等价 | 高 | 旧 `has_base` 不只查 key：还校验 legacy snapshot、完整 identity、`same_text_revision`，并对“同 source 但 snapshot Unknown”报错；侧表若只存 key 会漏判/误判 | 用同一 `NewsBaseIdentity::from_fact`/`same_text_revision` 生成键；对 65k 行做集合级双读；保留 legacy Unknown 分支 |
| 写路径漏维护 | 高 | recovery/supersede/frozen_recovery_fact/测试直写主表时未写侧表，索引漂移 | 枚举所有写路径并同事务写；对账 job；代码审查禁止直写主表 |
| 回填脏数据 | 高 | 老行 evidence 缺字段/无法解析 snapshot，回填时丢弃会改变判定 | 回填失败行隔离并 fail-closed，不静默跳过；记录 row id |
| 去掉全表校验后的运行期损坏 | 中高 | 尾部校验只保链尾；中间行被篡改/磁盘损坏要等下次启动才发现 | 每日/启动全链校验；immutable trigger；校验失败拒绝服务 |
| 迁移双读成本 | 中 | 65k 行逐条调用旧全表 `has_base` 可能是 O(n²) | 先一次性构建旧判定集合，再与索引集合比对，不做逐条全表 |
| 唯一冲突处理 | 中 | `INSERT OR IGNORE` 会静默吞重复 | 显式 duplicate 错误；测试并发写入 |
| 缓存失效 | 中 | `VALIDATED_GLOBAL_CACHE` 与侧表双写不同步 | append/迁移后按 seq+hash 失效；测试 stale cache |
| 性能不达标 | 中 | SQLite TEXT 索引在 100k 行下未必 p99<100ms | 1k/100k 压测；必要时存 hash 二进制/缩短键 |
| 部署前再次卡死 | 高 | 当前运行版本仍会 O(n)，下一条 global critical 可能再卡 | 先上扫描预算/禁用开关止血；收盘后部署正式修复 |
| 审计表容量 | 中 | 7.7M 行启动 207s、磁盘增长，独立于本修复 | 按 P2 热/冷分段推进，不在本次混做 |

### 12.12 实施硬门：parity 零差异

在读路径从旧全表 `has_base` 切到侧表索引之前，必须通过以下门；任一不通过不得切换。

**Gate P1：判定语义 parity**

- 冻结当前 `has_base` 逻辑为测试基准（不改旧函数，测试内复制）；
- 用现有 65,040 条 global 行构造 fixture，逐条生成 fact/identity；
- 对每条 fact 同时跑旧逻辑与新索引查询，记录：
  - duplicate（同 source）
  - duplicate（同 text revision，跨 item）
  - legacy snapshot Unknown 错误
  - absent
- **零差异**才算通过；任何一条不一致都阻断，不允许“只差几条”。
- 额外固定用例：同 source 不同 revision、同文本不同 item、跨 purpose、
  snapshot 缺失、evidence 字段缺失、malformed JSON。

**Gate P2：写路径 parity**

- 四条写路径逐一验证：`append`、recovery、supersede、
  `frozen_recovery_fact` 回填；
- 每条路径写入后，主表与侧表键集必须一致；
- 对账 job 输出 `main_keys == index_keys`，差异为 0；
- 并发 append 测试：唯一约束只允许一条，另一条显式 duplicate。

**Gate P3：回填一致性**

- 回填可重入；重复跑不产生重复键；
- 回填行数 = 主表行数；
- 隔离的脏行有清单和 row id，未处理完不得切换；
- 双读采用集合级比对，不逐条调用旧全表函数（避免 O(n²)）。

**Gate P4：运行期证据**

- 切换后 shadow 观察至少 1 个交易日：
  新索引判定与旧逻辑抽样一致；
- append p99 <100ms、无全表扫描、无 CPU 长时 >80%；
- 出现任一差异立即切回旧路径并保留现场。

**回滚门**

- 旧表不删、旧函数保留；
- 配置开关可一键回旧读路径；
- 侧表可丢弃重建，不影响主表证据链。

### 12.13 评审五点落账（2026-11-24）

1. **今日 15:40 前止血已落到代码**
   - `has_base` 入口增加行数上限：`NEWS_AI_GLOBAL_BASE_SCAN_CAP`，默认 10,000；
   - 当前表 65,040 行 > 上限，append 直接 fail-closed，不再进入 O(n) 全表校验；
   - 这是“立即拒绝”而非 5s 超时：比超时更强，代价是 global critical 新闻暂停；
   - 正式 side table 修复上线后删除该上限。

2. **O(n) guard 推广**
   - 审计链 append 已核实是 O(1)：`insert_acquisition_audit_query` 只调
     `validate_data_acquisition_audit_tail`；全链 `validate_data_acquisition_audit_chain`
     只在 `create_schema` 启动时执行；
   - `ticket_event::append_event` 是单行 INSERT，O(1)；
   - `replace_event_by_occurrence` 是 UPDATE，需要确认
     `(event_kind, occurrence_identity)` 索引，后续补 EXPLAIN；
   - paper_ledger event 需单独核对 head/seq 是否 O(1)，列入下一轮；
   - SQL 计数 guard 从 global_critical 推广到上述 append 路径。

3. **immutable trigger 与 supersede**
   - `news_ai_global_critical_v1` 只有 append：schema 自带
     no_update/no_delete trigger；生产代码无 UPDATE；supersede 不作用于该表；
   - 因此 immutable trigger 与现有语义不冲突；
   - 若未来需要 supersede，只能追加新行并用状态字段引用，不允许 UPDATE 旧行。

4. **迁移后退役旧缓存**
   - Gate P4 通过后删除 `VALIDATED_GLOBAL_CACHE`，不保留双真相源；
   - 在退役前先让索引路径接管全部读，缓存只作为回滚期的只读旁路。

5. **对账 job 放读快照事务**
   - `main_keys == index_keys` 在单个读事务/快照内比较；
   - 若允许并发 append，容忍“在途一行”差异并记录，不误报；
   - 差异持续超过一个事务周期才告警，且不自动修复。

### 12.14 部署教训：构建根必须指向运行根

- `production_root()` 使用编译期 `CARGO_MANIFEST_DIR`（可被
  `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT` 覆盖），不是进程 cwd；
- 在仓库目录直接构建的 monitor 会把生产根写成 `~/Desktop/Quant/stock_analysis`；
  launchd 进程读取 `~/Desktop/.../config/selection/selection_activation.v1.json`
  时被 macOS TCC 挡住（`open` 长时间不返回，CPU 0%），表现为启动卡死；
- 正确做法：构建时设置
  `STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=/Users/zhangzhen/.local/share/stock-analysis-runtime`，
  或在运行根内构建；
- 部署前用 `strings target/release/monitor | grep selection_activation` 确认路径；
- 本次 11:52 首次部署即因该问题卡在 `activation_gate::evaluate...`，已重建修正。

### 12.15 止血部署结果（2026-11-24 12:15）

- 构建：`STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=<运行根> cargo build --release --bin monitor`
  → 56,157,632 bytes；备份旧运行二进制 `monitor.bak-20261124-115201`；
- 部署：pid 13731，startup 约 129 秒完成，startup_health=degraded（数据源侧）；
- 生效证据：
  `global base scan cap exceeded (BR-244 fail-closed): rows=65108 cap=10000;
  side-table index required`，候选逐条失败但主循环继续，CPU 回落到 0%；
- 代价：global critical 新闻暂停入库，直到 side table 修复上线；
- 首次 11:52 部署曾因构建根写成仓库路径、launchd 读 Desktop 被 TCC 卡住，
  已按 12.14 重建修正。

### 12.16 正式修复实现（2026-11-24 下午）

已落代码（提交 `c2eb94bb6`）：

- 新增 `news_ai_global_critical_base_v1`：
  `assessment_id` 主键，`(provider,item_id,text_revision)` 唯一，
  `text_revision` 索引；启动时从 `evidence_json.identity.news_base` 回填。
- `has_base`：
  - equity legacy 分支保留（约 1.6k 行）；
  - global 分支改为精确键索引查询，不再遍历 65k 行；
  - 全链校验仍通过 `validated_rows` 缓存，链头变化才重验。
- `has_equity_base` 改为 `text_revision` 索引查询，保持“同文本跨来源阻断”。
- `append`：
  - 只取链尾行做 O(1) 链接/hash 校验；
  - 插入 global 行 + 同事务插入 base 索引；
  - 按 seq 精确回读刚插入行；
  - 去掉 `before/after` 全表 `rows()+validate_rows()`。
- 启动新增 `validate_global_chain_on_startup`：全链校验一次 + 索引行数对账。

结构性 parity 证据（生产只读核对）：

- global 行 65,108；`(provider,item,text_revision)` distinct 65,108，
  唯一约束可安全回填；
- 临时库回填 65,108/65,108 成功；
- `EXPLAIN QUERY PLAN` 显示 text_revision 走 covering index，
  精确键走 autoindex；
- 单测 `database::news_ai::global_critical` 通过。

仍待：
- 全量旧/新函数逐条 replay（Gate P1）尚未跑；
- 切换后 shadow 观察、append p99、启动耗时需生产验证。

### 12.17 正式修复部署结果（2026-11-24 15:01）

- 二进制 55,957,280 bytes；备份 `monitor.bak-20261124-150144`；
- 新进程 pid 37258，startup 完成 144 秒（core_database_bind 137 秒，
  比止血版多约 8 秒，来自 global 全链启动校验）；
- 启动后 `news_ai_global_critical_base_v1` 与主表均为 65,113 行，
  `MAX(seq)=65,113`；15:01 后新增 5 条 global 行，
  证明 side table + append 已恢复写入，且无 cap 错误；
- 15:01 后日志不再出现 `global base scan cap exceeded`；
- 仍需：15:40 观察池/15:55 看护验证、append p99、全量 parity replay。

### 12.18 收盘后验证与用户持仓同步（2026-11-24 15:46）

- 15:41 观察池正常执行并结束：`total=116 opened=6 appended=43`，
  无卡死；B2 仍 `mf_health=unavailable`，原因是 f62 榜最新 2026-11-20，
  与 global critical 修复无关。
- global 表与 base 索引均 65,208 行，部署后新增约 100 条，无 cap 错误。
- 用户 002131 券商卖出 400@3.99 已同步：
  - 新 `user_position_snapshot` 15:33，002131=100；
  - `stock_position` 002131=100；
  - `trades` 新增 manual sell 400@3.99（09:46:07）。
  - 账户现金汇总未改（用户只给了成交行，没有账户快照）；
    如需同步可用现金，需提供账户汇总或确认按费率扣减。

### 12.19 Gate P1 数据 parity 通过（2026-11-24 16:3x）

- 新增 `scripts/global_base_parity.py`；
- 生产只读比对：`PASS parity rows=65298 exact_keys=65298 text_revisions=64467`；
- 旧的 global 精确 identity 集合、`has_equity_base` 的 text_revision 集合
  与 side table 完全一致；无 missing/extra；
- 这覆盖“新 fact 会得到与旧全表扫描相同的 has_base 结果”的数据面，
  但尚未调用旧 Rust 函数逐条 replay（旧函数 O(n²)，不实用）。

### 12.20 写路径/其他 append 审计（2026-11-24 16:40）

- global 主表生产写入点只有 `append`（`global_critical.rs:328`）；
  recovery/supersede 不写该表；base 索引在同一 `immediate_transaction` 内插入；
- `scripts/global_base_parity.py` 已作为可重复 Gate P1 数据检查；
- `ticket_event::append_event` 是单行 INSERT，O(1)；
- `data_acquisition_audit` append 是尾部校验 + 单行 INSERT，O(1)；
- `paper_ledger::append` 本身是 INSERT+UPDATE，但前置 `load_inner` 会
  replay 整条事件链；当前 98 条事件，量级可接受，但不是严格 O(1)，
  事件数增长后需加 checkpoint/缓存。

### 12.21 审计启动 checkpoint 迁移与实测（2026-11-24 17:50）

用户要求“直接迁移”，先做不删数据的验证 checkpoint：

- 迁移前备份：`data/backups/stock_analysis-pre-audit-segment-20261124-172301.db`（6.5G）；
- 新增 `data_acquisition_audit_validation_checkpoint`（单行）：

  `audit_id / record_hash / audit_count`，启动时只校验 checkpoint 之后的新行；
  首启无 checkpoint 时仍全链校验并写入。
- 强制全链：`STOCK_ANALYSIS_FULL_AUDIT_VALIDATION=1`。
- 部署实测：
  - 首次启动 pid 70740：audit phase 78.4s，总启动 163.3s（完成全链 + 写 checkpoint）；
  - 第二次启动 pid 71175：audit phase **617ms**，总启动 **82.9s**，达到 ≤90s；
  - checkpoint `audit_id=7,732,769`，当前表 7,733,208（之后新增 439 行，
    下次启动只校验这 439 行）。
- 未删除任何审计行；磁盘占用不变。冷归档/分段仍未做。
- 新增风险：checkpoint 之前的链只在首次全链/强制全量时校验；
  定期全量校验或 `STOCK_ANALYSIS_FULL_AUDIT_VALIDATION=1` 仍必须保留。

### 12.22 P2 冷归档的状态：设计保留、当前不执行

- 设计目的：为审计表继续增长后的查询/启动/磁盘做预留，不是当前卡死的必要条件。
- 当前不执行的原因：
  1. 启动已由 checkpoint 解决（82.9s）；
  2. 审计增长约 40 MB/天、1.2 GB/月，磁盘余量 213 GB，短期无压力；
  3. 最早审计行 2024-09-05，五年留存到 2029-09；现在搬出/删除主库
     仍必须保留冷副本，不能减少留存义务。
- 触发条件（满足任一再做）：
  - 主库 >10 GB 或磁盘余量 <50 GB；
  - 启动/全量校验再次超过 90s 且 checkpoint 不够；
  - 需要按年份做审计查询/导出；
  - 到达五年留存边界，需要把 2029 年前的数据转入冷库。
- 在此之前，P2 不应被列为“未完成的阻塞项”。

